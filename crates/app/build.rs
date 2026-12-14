//! Link settings for the two executables.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // The DLLs the executables import load from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32), never
        // from the folder they sit in, such as Downloads, where anything can drop a DLL. These load
        // before `main`, so only the image can say so; `main` covers later loads (`restrict_dll_search`).
        // Only the binaries: build scripts, tests and xtask are not shipped.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
}
