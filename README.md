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
| Browser video sent as HDR (HDR video, or SDR video expanded by NVIDIA RTX Video HDR) | off |
| Browser page drawn in HDR (HDR video or images in the page, wide-gamut photos) | off (tray toggle) |
| Can't tell | on |

Brave draws its New Tab page in HDR for its wide-gamut background photo. Tick "Correct browser HDR" to
keep correcting it, at the cost of HDR video that plays inside a page.

Any app can be overridden from the tray menu ("Always correct" / "Never correct").

## How it works

- **Detection** uses Event Tracing for Windows: DXGI swapchain creation, `SetColorSpace1`, buffer
  formats and presents, plus DWM's view of each window's surface. This is the same out-of-process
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
2. Run it. It appears in the notification area.
3. Choose **Set up background service…** in its menu and approve the administrator prompt. This copies
   the `autogamma.exe` you ran, and nothing else from its folder, to `C:\Program Files\autogamma`,
   registers the `autogamma` service and starts it with Windows. `autogamma-cli.exe` is installed beside
   it by the next update, which checks every file it installs; until then, run it from where you
   downloaded it.

**Updates:** once a day autogamma checks this repository's releases. When a newer one is out, the menu
offers **Update to autogamma X.Y.Z…**; nothing is downloaded or installed until you choose it and
approve the administrator prompt. Every release carries a manifest signed with the project's
[minisign](https://jedisct1.github.io/minisign/) key, and the installed copy verifies that signature
and each file's SHA-256 before replacing anything. Turn the daily check off under **Updates** in the
menu, or with `check_for_updates = false` in the settings file.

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
  app (every swapchain and the verdict), live. No administrator rights needed. `--record` also saves
  the service's whole stream after the greeting to `FILE` (overwriting it), for replaying a session
  later. `--exe` only filters what is printed, so a recording holds every app's swapchains, windows
  and process ids: don't post one publicly.
- `probe [--apply]`: the whole pipeline in one elevated console, without the service.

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
