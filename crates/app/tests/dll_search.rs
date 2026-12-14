//! Both executables load the DLLs they import from System32 only, so a DLL planted beside them (in a
//! Downloads folder, say) is never loaded, not even before `main`. `build.rs` links them with
//! `/DEPENDENTLOADFLAG:0x800`; this reads the flag back out of the built files.

use std::process::Command;

/// `LOAD_LIBRARY_SEARCH_SYSTEM32`.
const SYSTEM32_ONLY: u16 = 0x800;

#[test]
fn both_executables_load_their_imports_from_system32_only() {
    for exe in [env!("CARGO_BIN_EXE_autogamma"), env!("CARGO_BIN_EXE_autogamma-cli")] {
        let image = std::fs::read(exe).unwrap();
        assert_eq!(dependent_load_flags(&image), Some(SYSTEM32_ONLY), "{exe}");
    }
}

/// Every import resolves from System32: otherwise the loader refuses to start the process.
#[test]
fn the_cli_still_starts() {
    let output = Command::new(env!("CARGO_BIN_EXE_autogamma-cli")).arg("--version").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("autogamma-cli "), "{output:?}");
}

/// The `DependentLoadFlags` of a PE32+ image's load configuration, if it has one that reaches them.
fn dependent_load_flags(image: &[u8]) -> Option<u16> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(image.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(image.get(at..at + 4)?.try_into().ok()?));
    let at = |value: u32| usize::try_from(value).ok();

    // IMAGE_DOS_HEADER.e_lfanew, then the signature and IMAGE_FILE_HEADER.
    let pe = at(u32_at(0x3c)?)?;
    if image.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = usize::from(u16_at(pe + 6)?);
    let optional = pe + 24;
    let section_table = optional + usize::from(u16_at(pe + 20)?);
    // IMAGE_OPTIONAL_HEADER64: magic 0x20b, data directories from 112, the load configuration 10th.
    if u16_at(optional)? != 0x20b {
        return None;
    }
    let config_rva = u32_at(optional + 112 + 10 * 8)?;
    // The section holding it (IMAGE_SECTION_HEADER: VirtualAddress at 12, SizeOfRawData at 16,
    // PointerToRawData at 20).
    let config = (0..sections).find_map(|i| {
        let header = section_table + i * 40;
        let (address, size, raw) = (u32_at(header + 12)?, u32_at(header + 16)?, u32_at(header + 20)?);
        let offset = config_rva.checked_sub(address).filter(|&offset| offset < size)?;
        at(raw + offset)
    })?;
    // IMAGE_LOAD_CONFIG_DIRECTORY64: its own Size first, DependentLoadFlags at 0x4e.
    if at(u32_at(config)?)? < 0x50 {
        return None;
    }
    u16_at(config + 0x4e)
}
