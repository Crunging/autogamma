# AGENTS.md

autogamma applies an SDR gamma-2.2 correction on HDR displays, only while an SDR app is in front.
A LocalSystem service watches ETW and tells the tray (over `\\.\pipe\autogamma`) which apps present
HDR; the tray writes GDI gamma ramps. Windows 11 only.

Crates: `core` (ETW decoding, state, stabilizer, policy, protocol), `display` (ramps and their guard),
`etw` (session and consumer), `release` (signed manifest), `app` (tray, service, installer, updater,
CLI), `xtask` (signing, replay fixtures).

## Rules

- Detection stays out-of-process ETW, keyed by the PID and name in event headers. No DLL injection,
  hooking, path queries or reading other processes' memory: it must be safe beside kernel anti-cheat.
- Don't run `autogamma.exe`, install, uninstall, write gamma ramps or start ETW sessions on a
  developer's machine; install testing belongs in CI (`.github/test-installation.ps1`).
  `autogamma-cli displays` and `inspect` are read-only.
- Never commit recordings or traces: they hold every app's windows and PIDs.
- Bump `PROTOCOL_VERSION` on any wire change.
- Keep it lean: the smallest clean fix, no speculative machinery, comments that say why.

## Checks

```
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
```

Every fix needs a test that fails without it. ETW state changes keep the every-order tests and the
replay fixtures passing.

## Git

Conventional commit and PR titles, squash merges, no attribution trailers. The repository uses
SHA-256 object IDs.
