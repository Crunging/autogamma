//! Link settings and Windows resources for the two executables.

use std::env;
use std::fs;
use std::path::PathBuf;

/// The tray's icon drawing, compiled in here too: the application icon is its correcting glyph, drawn
/// by the same code, so Explorer, Task Manager and the notification area show the same picture.
#[path = "src/tray/icon.rs"]
#[expect(dead_code, reason = "only the correcting glyph becomes the application icon")]
mod icon;

/// The executables, by target name.
const BINARIES: [&str; 2] = ["autogamma", "autogamma-cli"];

/// The application manifest both executables embed.
const MANIFEST: &str = "app.manifest";

/// The sizes Windows asks an application icon for most: 16 and 32 px at 100 % to 200 % scaling, 96 px
/// (Explorer's large icons, and 48 px at 200 %) and 256 px (extra-large icons). It scales the closest
/// image to any other size.
const ICON_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 96, 256];

/// Resource types (`winuser.h`).
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;

/// The manifest resource ID the loader applies to an executable's process.
const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;

/// US English (0x0409) strings in UTF-16 (code page 1200), as the string table's key spells it.
const LANGUAGE: u16 = 0x0409;
const CODE_PAGE: u16 = 1200;
const STRING_TABLE: &str = "040904B0";

/// A version whose crate version has a pre-release part (`0.3.0-beta.1`).
const VS_FF_PRERELEASE: u32 = 0x2;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/tray/icon.rs");
    println!("cargo:rerun-if-changed={MANIFEST}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    // The DLLs the executables import load from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32), never
    // from the folder they sit in, such as Downloads, where anything can drop a DLL. These load
    // before `main`, so only the image can say so; `main` covers later loads (`restrict_dll_search`).
    // Only the binaries: build scripts, tests and xtask are not shipped.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");

    // What Explorer, Task Manager, the UAC prompt and the Startup list show for an executable, and the
    // manifest the loader applies to it. The linker takes compiled resources (a .res file) as an input
    // like any other, so they are written here directly, one file per executable.
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let manifest = fs::read(MANIFEST).expect("reading the application manifest");
    let images = ICON_SIZES.map(|size| (size, icon_image(size)));
    for bin in BINARIES {
        let mut res = ResFile::new();
        for (id, (_, image)) in (1..).zip(&images) {
            res.add(RT_ICON, id, image);
        }
        res.add(RT_GROUP_ICON, 1, &icon_group(&images));
        res.add(RT_VERSION, 1, &version_info(bin));
        res.add(RT_MANIFEST, CREATEPROCESS_MANIFEST_RESOURCE_ID, &manifest);
        let path = out_dir.join(format!("{bin}.res"));
        fs::write(&path, res.0).expect("writing the resource file");
        println!("cargo:rustc-link-arg-bin={bin}={}", path.display());
    }
}

/// One image of the application icon. The 256 px one is a PNG, as in Windows' own icons, which keeps
/// it a few kilobytes instead of a quarter megabyte; the rest are 32-bit DIBs, which every icon reader
/// understands.
fn icon_image(size: u32) -> Vec<u8> {
    let pixels = icon::render(icon::IconSpec { glyph: icon::Glyph::Correcting, alert: false }, size);
    if size < 256 { icon_dib(size, &pixels) } else { png(size, &pixels) }
}

/// An icon image as a DIB: a `BITMAPINFOHEADER` of twice the height, the BGRA rows bottom-up, then the
/// AND mask (a bit set where the image is fully transparent) with its rows padded to 32 bits.
fn icon_dib(size: u32, pixels: &[u32]) -> Vec<u8> {
    let rows = || pixels.chunks_exact(size as usize).rev();
    let mask_row = (size as usize).div_ceil(32) * 4;
    let image_size = u32::try_from(pixels.len() * 4 + mask_row * size as usize).expect("icon fits");
    let header = [40, size, 2 * size].into_iter().flat_map(u32::to_le_bytes);
    // biPlanes 1, biBitCount 32, then biCompression BI_RGB.
    let format = [1u16, 32].into_iter().flat_map(u16::to_le_bytes).chain(0u32.to_le_bytes());
    // biSizeImage, then no resolution and no palette.
    let rest = image_size.to_le_bytes().into_iter().chain([0; 16]);
    let mut dib: Vec<u8> = header.chain(format).chain(rest).collect();
    for row in rows() {
        dib.extend(row.iter().flat_map(|pixel| pixel.to_le_bytes()));
    }
    for row in rows() {
        let mut mask = vec![0u8; mask_row];
        for (x, _) in row.iter().enumerate().filter(|(_, pixel)| **pixel >> 24 == 0) {
            mask[x / 8] |= 0x80 >> (x % 8);
        }
        dib.extend(mask);
    }
    dib
}

/// An icon image as a PNG file.
fn png(size: u32, pixels: &[u32]) -> Vec<u8> {
    let rgba: Vec<u8> = pixels
        .iter()
        .flat_map(|pixel| {
            let [b, g, r, a] = pixel.to_le_bytes();
            [r, g, b, a]
        })
        .collect();
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::High);
    let mut writer = encoder.write_header().expect("encoding the icon");
    writer.write_image_data(&rgba).expect("encoding the icon");
    writer.finish().expect("encoding the icon");
    file
}

/// The icon directory: which `RT_ICON` holds each size.
fn icon_group(images: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = u16::try_from(images.len()).expect("a few icon sizes");
    // Reserved, type 1 (icon), count.
    let mut group: Vec<u8> = [0, 1, count].into_iter().flat_map(u16::to_le_bytes).collect();
    for (id, (size, image)) in (1u16..).zip(images) {
        let edge = u8::try_from(*size).unwrap_or(0); // 0 means 256
        // Width, height, no palette, reserved; one plane of 32 bits per pixel.
        group.extend([edge, edge, 0, 0]);
        group.extend([1u16, 32].into_iter().flat_map(u16::to_le_bytes));
        group.extend(u32::try_from(image.len()).expect("icon fits").to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    group
}

/// The version information: the crate version, and `autogamma` as product name and as file
/// description, which Task Manager shows as the process name. No company or copyright holder: the
/// project has none to name.
fn version_info(bin: &str) -> Vec<u8> {
    let version = env::var("CARGO_PKG_VERSION").expect("Cargo sets the version");
    let part = |name: &str| {
        let part = env::var(name).expect("Cargo sets the version");
        u32::from(part.parse::<u16>().expect("version numbers fit in 16 bits"))
    };
    let high = part("CARGO_PKG_VERSION_MAJOR") << 16 | part("CARGO_PKG_VERSION_MINOR");
    let low = part("CARGO_PKG_VERSION_PATCH") << 16;
    let prerelease = env::var("CARGO_PKG_VERSION_PRE").is_ok_and(|pre| !pre.is_empty());
    let flags = if prerelease { VS_FF_PRERELEASE } else { 0 };
    // VS_FIXEDFILEINFO: signature, structure version 1.0, file and product version, which flags are
    // valid and which are set, VOS_NT_WINDOWS32, VFT_APP, no subtype and no date.
    let fixed: Vec<u8> =
        [0xFEEF_04BD, 0x0001_0000, high, low, high, low, 0x3F, flags, 0x0004_0004, 1, 0, 0, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
    let file_name = format!("{bin}.exe");
    let strings = [
        ("FileDescription", "autogamma"),
        ("FileVersion", &version),
        ("InternalName", bin),
        ("OriginalFilename", &file_name),
        ("ProductName", "autogamma"),
        ("ProductVersion", &version),
    ]
    .map(|(key, value)| version_node(key, Value::Text(value), &[]));
    let translation: Vec<u8> = [LANGUAGE, CODE_PAGE].into_iter().flat_map(u16::to_le_bytes).collect();
    version_node(
        "VS_VERSION_INFO",
        Value::Binary(&fixed),
        &[
            version_node("StringFileInfo", Value::None, &[version_node(STRING_TABLE, Value::None, &strings)]),
            version_node(
                "VarFileInfo",
                Value::None,
                &[version_node("Translation", Value::Binary(&translation), &[])],
            ),
        ],
    )
}

/// The value of a node of the version information.
#[derive(Clone, Copy)]
enum Value<'a> {
    None,
    Text(&'a str),
    Binary(&'a [u8]),
}

/// A node of the version information: its length, its value's length, whether that value is text,
/// and its key, then the value and the child nodes, each starting on a 32-bit boundary.
fn version_node(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let (text, value_length, value) = match value {
        Value::None => (true, 0, Vec::new()),
        // Counted in UTF-16 units, the terminating NUL included.
        Value::Text(text) => {
            let value = utf16z(text);
            (true, value.len() / 2, value)
        }
        Value::Binary(bytes) => (false, bytes.len(), bytes.to_vec()),
    };
    let mut node = vec![0; 6];
    node.extend(utf16z(key));
    align(&mut node);
    node.extend(value);
    for child in children {
        align(&mut node);
        node.extend(child);
    }
    let header = [node.len(), value_length, usize::from(text)]
        .map(|field| u16::try_from(field).expect("version information fits"));
    node[..6].copy_from_slice(&header.map(u16::to_le_bytes).concat());
    node
}

/// A compiled resource (`.res`) file, as `rc.exe` writes it and the linker reads it.
struct ResFile(Vec<u8>);

impl ResFile {
    fn new() -> Self {
        let mut file = Self(Vec::new());
        // An empty first entry marks a 32-bit resource file.
        file.add(0, 0, &[]);
        file
    }

    /// Adds resource `id` of type `kind`, language neutral.
    fn add(&mut self, kind: u16, id: u16, data: &[u8]) {
        let size = u32::try_from(data.len()).expect("resource fits");
        // Data and header size (32 bytes, as both names are ordinals), then type and name as ordinals.
        self.0.extend([size, 32].into_iter().flat_map(u32::to_le_bytes));
        self.0.extend([0xFFFF, kind, 0xFFFF, id].into_iter().flat_map(u16::to_le_bytes));
        // Data version, memory flags (meaningless since 16-bit Windows), language (neutral), version and
        // characteristics: all zero.
        self.0.extend([0; 16]);
        self.0.extend(data);
        align(&mut self.0);
    }
}

/// `s` in UTF-16LE with a terminating NUL.
fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// Pads `bytes` to a 32-bit boundary.
fn align(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}
