# autogamma

In HDR mode, Windows 11 decodes SDR content with the piecewise sRGB curve, while most SDR games and
apps are made for a plain 2.2 gamma. Shadows come out raised and washed out. A gamma-ramp fix like
[Gloam](https://github.com/halideworks/gloam) corrects that, but the same ramp also darkens the
shadows of real HDR content.

autogamma watches what each HDR display is actually showing and applies the correction only where it
helps: on for SDR, off for native HDR, switching as you move between apps.

## What gets corrected

| On screen | Correction |
|---|---|
| SDR app or game | on |
| Windows Auto HDR game (SDR content, upgraded by Windows) | on (tray toggle) |
| Native HDR game or player (HDR10, scRGB, HLG) | off |
| Browser video sent as HDR (HDR video, or SDR video expanded by NVIDIA RTX Video HDR) covering a quarter of the window or more | off |
| Browser page drawn in HDR while the browser decodes HDR video (playing or paused) | off |
| Browser page drawn in HDR for wide-gamut color (a phone or Mac photo, Brave's New Tab page) | on |
| Can't tell | on |

Chromium-based browsers and apps draw a whole page in HDR both for HDR video and for wide-gamut SDR
color. autogamma tells them apart by whether the browser is decoding video that may be HDR: a
wide-gamut photo stays corrected, while HDR video in a page, playing or paused, does not (and neither,
while it lasts, do the browser's other pages drawn in HDR). If your PC decodes HDR video in software,
autogamma cannot see it: add `wide_color = "off"` under `[policy]` in the settings file to leave every
page drawn in HDR uncorrected, as earlier versions did.

A smaller video, such as a hover preview, a small embed or a store trailer in Steam, leaves the page
around it in charge, so the screen does not change for it.

Any app can be overridden from the tray menu ("Always correct" / "Never correct"). "Always correct" on
a browser keeps it corrected even while it shows HDR video.

## How it works

- **Detection** uses Event Tracing for Windows: DXGI swapchain creation, `SetColorSpace1`, buffer
  formats and presents, DWM's view of each window's surface, and Direct3D 11 video decoders' output
  formats and decoded frames (HDR video decodes to 10 bits or more). This is the same out-of-process
  tracing PresentMon, CapFrameX and FrameView use. autogamma never injects into, hooks, opens or
  reads the memory of another process, so it is safe alongside kernel anti-cheat.
- **Correction** is Gloam's SDR-to-2.2 lookup table, ported to Rust and tested bit-exact against
  Gloam's own code, written as a per-display GDI gamma ramp.
- **Architecture:** a small background service (LocalSystem, stripped down to two privileges) owns the
  ETW session and streams what it sees over a read-only local pipe. The tray app resolves which app
  owns each display, debounces, and applies the decision. If the service is gone for more than 30
  seconds, the tray hands the displays back to Windows' default gamma until it returns.

## Install

Requires Windows 11 with HDR turned on for at least one display.

1. Download `autogamma.exe` from the [latest release](https://github.com/Crunging/autogamma/releases/latest),
   or build it (see below).
2. Run it and approve the administrator prompt. This copies the `autogamma.exe` you ran, and nothing
   else from its folder, to `C:\Program Files\autogamma`, registers the `autogamma` service and starts
   autogamma with Windows. The service adds autogamma to the Start menu and lists it under
   **Settings > Apps > Installed apps**. autogamma then runs from the notification area.
   `autogamma-cli.exe` is installed beside it by the next update, which checks every file it installs;
   until then, run it from where you downloaded it.

If you decline the prompt, autogamma offers it once more; after that, **Set up background service…** in
its menu does it.

**Uninstall** from **Settings > Apps > Installed apps**, or with **Uninstall autogamma…** in its menu.
Either way the service, the installed files, the Start menu shortcut, the Installed apps entry and
Start with Windows go, gamma returns to normal and autogamma closes. Windows deletes `autogamma.exe` at
the next restart if it was still running. Your settings file and the logs are kept.

**Updates:** once a day autogamma checks this repository's releases. When a newer one is out, the menu
offers **Update to autogamma X.Y.Z…**; nothing is downloaded or installed until you choose it and
approve the administrator prompt. Every release carries a manifest signed with the project's
[minisign](https://jedisct1.github.io/minisign/) key, and the installed copy verifies that signature
and each file's SHA-256 before replacing anything. Turn the daily check off under **Updates** in the
menu, or with `check_for_updates = false` in the settings file. It also pauses while the settings file
has an error.

**Upgrading by hand:** running a newer `autogamma.exe` that you downloaded yourself replaces an older
installed copy. Approve the administrator prompt, and the installed version closes and the new one
takes over from `C:\Program Files\autogamma`. This installs the file you ran without checking it against
the signed manifest, as a first install does, and removes an installed `autogamma-cli.exe` until the next
update brings the matching one. Running a download of the same or an older version starts the installed
copy instead, and an older version is never installed over a newer one: to go back, uninstall first.

Settings live in `%APPDATA%\autogamma\config.toml` (also reachable from the menu). If an edit leaves
an error in it, the menu says on which line and nothing overwrites the file; the fix applies within
seconds of being saved. Logs are in
`%LOCALAPPDATA%\autogamma\logs` (tray) and `%ProgramData%\autogamma\logs` (service and setup, which only
SYSTEM and administrators can change).

**GPU support:** Windows leaves gamma ramps undefined in HDR, so the driver decides where they apply.
NVIDIA and AMD both apply them to the final PQ signal, which is what Gloam's correction assumes
(measured on each with a flicker-matching test). Intel is not yet verified.

## Command line

`autogamma-cli` (console):

- `displays`: each display's HDR state, SDR white level and current gamma ramp.
- `inspect [--exe brave.exe] [--seconds N] [--record FILE]`: what the running service sees for an
  app (every swapchain, the possibly-HDR video its processes decode, and the verdict), live. No administrator
  rights needed. `--record` also saves
  the service's whole stream after the greeting to `FILE` (overwriting it), for replaying a session
  later. A recording opens only in builds that speak the protocol it was made with: one made by
  0.3.0 or earlier does not open in later builds. `--exe` only filters what is printed, so a recording
  holds every app's swapchains, windows and process ids: don't post one publicly.

## Building

```
cargo build --release
cargo test --workspace
```

The toolchain is pinned in `rust-toolchain.toml` (MSVC). The VC runtime is linked statically, so no
redistributable is needed (`.cargo/config.toml`). The Gloam parity tests compare against golden data generated from Gloam's
unmodified sources; see `crates/display/tests/golden-gen`.

Releases are built by GitHub Actions when a `vX.Y.Z` tag matching the workspace version is pushed.
The workflow signs them with `cargo xtask sign-release`, using the release key from the
`AUTOGAMMA_RELEASE_KEY` secret.

## Credits

The correction LUT, transfer functions and ramp construction are ported from
[Gloam](https://github.com/halideworks/gloam) (MIT). See `THIRD_PARTY_NOTICES.txt`.
