# Sets autogamma up on a CI runner and checks the result. Runners are elevated, so the setup helper
# runs directly, as the tray runs it once UAC says yes. No tray runs there, and no display is HDR.
#
#   -Build <dir>    installs the build in <dir>, repairs and uninstalls it, then installs it by hand
#                   over the release downloaded to -Previous
#   -Update <dir>   installs the release in -Previous, then has it update itself to the signed release
#                   in <dir>, as its tray would
param([string] $Build, [string] $Update, [Parameter(Mandatory)] [string] $Previous)

$ErrorActionPreference = 'Stop'
$dir = "$env:ProgramFiles\autogamma"
$logs = "$env:ProgramData\autogamma\logs"
$entry = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\autogamma'
$shortcut = "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\autogamma.lnk"

trap {
    if (Test-Path $logs) { Get-ChildItem "$logs\*.log" | ForEach-Object { "--- $_"; Get-Content $_ -Tail 40 } }
    break
}

function Version($exe) { (Get-Item $exe).VersionInfo.ProductVersion }

function Check($ok, $what) { if (-not $ok) { throw "expected $what" } }

function WaitFor([scriptblock] $ok, $what) {
    $deadline = (Get-Date).AddSeconds(30)
    while (-not (& $ok)) {
        if ((Get-Date) -gt $deadline) { throw "timed out waiting for $what" }
        Start-Sleep -Milliseconds 250
    }
}

# Whether the service logged that it started its ETW session after the last setup began. Lines start
# with the time in UTC, so a later one sorts after. (Not a count of such lines: a newer version may
# replace the log folder an older one made.)
function Started {
    $since = $script:since.ToString('o')
    (Test-Path $logs) -and (Select-String 'ETW pump running' "$logs\service.*.log" |
        Where-Object { [string]::CompareOrdinal($_.Line, $since) -gt 0 })
}

# Runs the setup helper and waits for it, which PowerShell does not do for a GUI program by itself.
function Setup($exe) {
    Write-Host "$exe $args"
    $script:since = [DateTime]::UtcNow
    $helper = Start-Process $exe $args -Wait -PassThru
    Check ($helper.ExitCode -eq 0) "the setup helper to succeed, not exit with $($helper.ExitCode)"
}

# Installed from `files` (and nothing else), running since the last setup, and listed. The service
# lists itself and adds the shortcut once it runs, so those may come a moment after setup returns.
function Assert-Installed([string[]] $files) {
    $installed = @(Get-ChildItem "$dir\*.exe")
    Check (-not (Compare-Object ($files | Split-Path -Leaf) $installed.Name)) "$files installed, not $installed"
    foreach ($file in $files) {
        $hash = (Get-FileHash "$dir\$(Split-Path $file -Leaf)").Hash
        Check ($hash -eq (Get-FileHash $file).Hash) "$file installed as it is"
    }
    $version = Version "$dir\autogamma.exe"
    $service = Get-CimInstance Win32_Service -Filter "Name = 'autogamma'"
    Check ($service.State -eq 'Running') "the service running, not $($service.State)"
    Check ($service.PathName -eq "`"$dir\autogamma.exe`" service") "the service run from $dir, not $($service.PathName)"
    Check ((@(sc.exe qfailure autogamma) -match 'RESTART').Count -eq 3) 'three restarts on failure'
    Check (@(sc.exe qfailureflag autogamma) -match 'TRUE') 'restarts on non-crash failures too'
    WaitFor { Started } 'the service log to show its ETW session started'
    WaitFor { (Get-ItemProperty $entry -ErrorAction Ignore).DisplayVersion -eq $version } "Installed apps to list $version"
    WaitFor { Test-Path $shortcut } 'the Start menu shortcut'
    $target = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath
    Check ($target -eq "$dir\autogamma.exe") "the shortcut to start the installed copy, not $target"
}

# All gone, but for what the helper could not delete while it ran from the install folder: its own
# executable, renamed aside, and the folder, both deleted at the next reboot.
function Assert-Removed {
    Check (-not (Get-Service autogamma -ErrorAction Ignore)) 'no service'
    Check (-not (Test-Path $entry)) 'no Installed apps entry'
    Check (-not (Test-Path $shortcut)) 'no Start menu shortcut'
    if (Test-Path $dir) {
        $atReboot = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager').PendingFileRenameOperations
        foreach ($left in @(Get-Item $dir) + @(Get-ChildItem $dir)) {
            $renamed = $left.Name -eq 'autogamma' -or $left.Name -like 'autogamma.exe.removed-*'
            $pending = $atReboot | Where-Object { $_.EndsWith("\??\$($left.FullName)") }
            Check ($renamed -and $pending) "nothing left but at reboot: $left"
        }
    }
}

if ($Build) {
    $exe = "$Build\autogamma.exe"
    Setup $exe install
    Assert-Installed $exe
    # Made by this build's helper. Not checked after an update: the previous release's helper takes none.
    $lock = (Get-Acl "$logs\setup.lock").GetSecurityDescriptorSddlForm('Owner, Access')
    Check ($lock -eq 'O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)') "setup.lock for Administrators and SYSTEM alone, not $lock"
    # As the installed copy's menu repairs.
    Setup "$dir\autogamma.exe" install
    Assert-Installed $exe
    # As the Uninstall button in Installed apps has the installed copy do it.
    Setup "$dir\autogamma.exe" uninstall '--elevated'
    Assert-Removed

    # Upgrading by hand: running a newer download over the release people have.
    if ([version](Version $exe) -le [version](Version "$Previous\autogamma.exe")) {
        Write-Host "::notice::Not upgrading by hand: this build is not newer than $Previous."
        exit
    }
    Setup "$Previous\autogamma.exe" install
    Setup $exe install
    Assert-Installed $exe
    # The previous release's tray, still running, reconnects: the new service turns it away at the
    # greeting, and carries on serving clients that speak its protocol.
    $refused = & "$Previous\autogamma-cli.exe" inspect --seconds 1 2>&1
    Check ($LASTEXITCODE -ne 0 -and "$refused" -match 'protocol') "the previous release turned away, not: $refused"
    & "$Build\autogamma-cli.exe" inspect --seconds 1
    Check ($LASTEXITCODE -eq 0 -and (Get-Service autogamma).Status -eq 'Running') 'the service to carry on'
} else {
    Setup "$Previous\autogamma.exe" install
    # Staged where its tray downloads an update to, and installed by its own helper, which checks the
    # signature against the key compiled into it.
    $staged = New-Item -ItemType Directory "$env:LOCALAPPDATA\autogamma\updates\$(Version "$Update\autogamma.exe")"
    Copy-Item "$Update\*" $staged
    Setup "$dir\autogamma.exe" update "`"$staged`""
    Assert-Installed (Get-ChildItem "$Update\*.exe").FullName
}
