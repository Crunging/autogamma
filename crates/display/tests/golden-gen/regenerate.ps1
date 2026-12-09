<#
.SYNOPSIS
    Regenerates crates/display/tests/fixtures/gloam_luts.txt from a Gloam checkout.

.EXAMPLE
    ./regenerate.ps1 -GloamSrc C:\src\gloam
    ./regenerate.ps1 -GloamSrc C:\src\gloam -Dotnet C:\tools\dotnet\dotnet.exe
#>
[CmdletBinding()]
param(
    # Root of a Gloam (https://github.com/halideworks/gloam) checkout. It is only read.
    [Parameter(Mandatory)] [string] $GloamSrc,
    # A .NET 8 SDK `dotnet` executable.
    [string] $Dotnet = 'dotnet'
)

$ErrorActionPreference = 'Stop'
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_NOLOGO = '1'

$project = $PSScriptRoot
$workspace = (Resolve-Path (Join-Path $project '..\..\..\..')).Path
$artifacts = Join-Path $workspace 'target\golden-gen'
$fixture = Join-Path $workspace 'crates\display\tests\fixtures\gloam_luts.txt'
$commit = (git -C $GloamSrc rev-parse HEAD).Trim()

& $Dotnet build $project -c Release --artifacts-path $artifacts "-p:GloamSrc=$GloamSrc" -v quiet -nologo
if ($LASTEXITCODE) { throw "dotnet build failed ($LASTEXITCODE)" }

& $Dotnet (Join-Path $artifacts 'bin\GloamGolden\release\GloamGolden.dll') $fixture $commit
if ($LASTEXITCODE) { throw "generator failed ($LASTEXITCODE)" }
