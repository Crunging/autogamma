# Gloam golden-fixture generator

Compiles Gloam's own `Gloam.Core` and `Gloam.Interop` sources, linked unmodified from a Gloam
checkout, into a small console app. The app writes `../fixtures/gloam_luts.txt`, which the
`gloam_parity` integration test replays bit for bit. The record format is described at the top
of `Program.cs`.

Regenerate with a .NET 8 SDK. Build output goes to `target/golden-gen`, and the Gloam checkout
is only read:

```powershell
./regenerate.ps1 -GloamSrc C:\path\to\gloam [-Dotnet C:\path\to\dotnet.exe]
```

The fixture header records the Gloam commit it came from. Then run
`cargo test -p autogamma-display --test gloam_parity`.
