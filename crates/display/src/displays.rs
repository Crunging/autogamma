//! Enumerating the active displays: identity, desktop placement, HDR state, SDR white level and
//! the GPU driving each one.
//!
//! The source of truth is the display configuration (`QueryDisplayConfig` +
//! `DisplayConfigGetDeviceInfo`), which knows every active path's GDI source, monitor identity
//! and advanced-color state. `EnumDisplayMonitors` then adds the `HMONITOR` and desktop
//! rectangle that window-to-display mapping needs.

use std::fmt;
use std::io;
use std::ptr;

use tracing::{debug, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LPARAM, LUID, RECT, TRUE, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_COLOR_ENCODING, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW,
};
use windows::core::BOOL;

use crate::lut::{DEFAULT_SDR_WHITE_NITS, sanitize_sdr_white};
use crate::win::{from_wide_buf, size_of_u32};

/// A display's stable identity: its monitor device interface path
/// (`\\?\DISPLAY#DEL41A8#...#{e6f07b5f-...}`).
///
/// It survives reboots, reconnects and GDI renumbering, which makes it the right key for
/// per-display state and settings. Monitors that report no device path fall back to the GDI
/// source name, which is only stable for the current topology.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayId(pub String);

impl DisplayId {
    /// The identity as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DisplayId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A rectangle in virtual-desktop coordinates (physical pixels). `right` and `bottom` are
/// exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl Rect {
    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

impl From<RECT> for Rect {
    fn from(rect: RECT) -> Self {
        Self { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom }
    }
}

/// The maker of the GPU whose display engine drives a display, and so applies its gamma ramp.
///
/// Read from the adapter's PCI vendor ID. On a hybrid laptop this is the GPU the panel is wired
/// to, which is not necessarily the one rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuVendor {
    /// NVIDIA (PCI vendor `10DE`).
    Nvidia,
    /// AMD (PCI vendor `1002`, or `1022` on some APUs).
    Amd,
    /// Intel (PCI vendor `8086`).
    Intel,
    /// Microsoft's software adapters (Basic Display, Remote Desktop), PCI vendor `1414`.
    Microsoft,
    /// Another PCI vendor.
    Other(u16),
    /// The adapter has no PCI vendor ID (virtual and indirect displays), or it could not be read.
    Unknown,
}

impl GpuVendor {
    /// The vendor with PCI vendor ID `id`.
    #[must_use]
    pub const fn from_pci_id(id: u16) -> Self {
        match id {
            0x10DE => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x8086 => Self::Intel,
            0x1414 => Self::Microsoft,
            other => Self::Other(other),
        }
    }

    /// The vendor named by the `VEN_xxxx` part of an adapter device path such as
    /// `\\?\PCI#VEN_10DE&DEV_2C02&...`, or [`GpuVendor::Unknown`] if it has none.
    #[must_use]
    pub fn from_device_path(path: &str) -> Self {
        let upper = path.to_ascii_uppercase();
        upper
            .match_indices("VEN_")
            .find_map(|(at, _)| {
                let digits = upper.get(at + 4..at + 8)?;
                if digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    u16::from_str_radix(digits, 16).ok()
                } else {
                    None
                }
            })
            .map_or(Self::Unknown, Self::from_pci_id)
    }
}

impl fmt::Display for GpuVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nvidia => f.write_str("NVIDIA"),
            Self::Amd => f.write_str("AMD"),
            Self::Intel => f.write_str("Intel"),
            Self::Microsoft => f.write_str("Microsoft"),
            Self::Other(id) => write!(f, "PCI vendor {id:04X}"),
            Self::Unknown => f.write_str("unknown GPU"),
        }
    }
}

/// An active display, as found by [`active_displays`].
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// Stable identity (see [`DisplayId`]).
    pub id: DisplayId,
    /// GDI source name (`\\.\DISPLAYn`): what gamma ramps are read and written through. It can
    /// change whenever the topology does.
    pub gdi_name: String,
    /// The monitor's EDID name (e.g. `AW3425DW`), or the GDI name when the monitor reports none
    /// (common for internal panels).
    pub friendly_name: String,
    /// The desktop monitor handle (`HMONITOR`) showing this display, as an integer to compare
    /// with `MonitorFromWindow` results. `0` if no desktop monitor matched, which can happen
    /// briefly while the topology changes.
    pub hmonitor: isize,
    /// The monitor's rectangle on the virtual desktop. Zero-sized if `hmonitor` is `0`.
    pub rect: Rect,
    /// Whether Windows is driving the display in HDR (PQ output), which is where the
    /// correction applies. `false` for SDR and for SDR with Auto Color Management (WCG).
    pub hdr: bool,
    /// The SDR content brightness in nits (Windows' "SDR content brightness" slider),
    /// [sanitized](sanitize_sdr_white). [`DEFAULT_SDR_WHITE_NITS`] if Windows does not report it.
    pub sdr_white_nits: f64,
    /// The maker of the GPU driving the display, which decides where its gamma ramp applies.
    pub gpu: GpuVendor,
}

/// Why the displays could not be enumerated.
#[derive(Debug, thiserror::Error)]
pub enum EnumerateError {
    /// `GetDisplayConfigBufferSizes` or `QueryDisplayConfig` failed.
    #[error("could not query the display configuration")]
    QueryDisplayConfig(#[source] io::Error),
    /// The topology changed between sizing and filling the path buffers every time we tried.
    #[error("the display topology kept changing while it was being queried")]
    TopologyUnstable,
    /// `EnumDisplayMonitors` failed.
    #[error("could not enumerate desktop monitors")]
    EnumMonitors(#[source] io::Error),
}

/// Enumerates the active displays, in display-configuration path order.
///
/// A display cloned to several monitors appears once per monitor, and the entries share
/// `gdi_name` and `hmonitor`. A path whose GDI source cannot be resolved is skipped with a
/// warning: without a GDI name there is nothing to read or write.
pub fn active_displays() -> Result<Vec<Display>, EnumerateError> {
    let paths = query_active_paths()?;
    let monitors = desktop_monitors()?;
    Ok(paths.iter().filter_map(|path| describe(path, &monitors)).collect())
}

/// The first display shown on desktop monitor `hmonitor` (e.g. from `MonitorFromWindow`).
#[must_use]
pub fn display_for_monitor(displays: &[Display], hmonitor: isize) -> Option<&Display> {
    if hmonitor == 0 {
        return None;
    }
    displays.iter().find(|display| display.hmonitor == hmonitor)
}

fn describe(path: &DISPLAYCONFIG_PATH_INFO, monitors: &[DesktopMonitor]) -> Option<Display> {
    let source = &path.sourceInfo;
    let target = &path.targetInfo;

    let gdi_name = match device_info::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(source.adapterId, source.id) {
        Ok(name) => from_wide_buf(&name.viewGdiDeviceName),
        Err(error) => {
            warn!(
                code = error.0,
                source = source.id,
                "skipping a display whose GDI source name is unavailable"
            );
            return None;
        }
    };

    let (device_path, edid_name) =
        match device_info::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(target.adapterId, target.id) {
            Ok(name) => {
                (from_wide_buf(&name.monitorDevicePath), from_wide_buf(&name.monitorFriendlyDeviceName))
            }
            Err(error) => {
                debug!(code = error.0, %gdi_name, "target name unavailable");
                (String::new(), String::new())
            }
        };
    let id = DisplayId(if device_path.is_empty() { gdi_name.clone() } else { device_path });
    let friendly_name = if edid_name.is_empty() { gdi_name.clone() } else { edid_name };

    let monitor = monitors.iter().find(|monitor| monitor.gdi_name.eq_ignore_ascii_case(&gdi_name));
    if monitor.is_none() {
        debug!(%gdi_name, "no desktop monitor matches this display yet");
    }

    Some(Display {
        id,
        friendly_name,
        hmonitor: monitor.map_or(0, |monitor| monitor.handle.0.addr().cast_signed()),
        rect: monitor.map_or_else(Rect::default, |monitor| monitor.rect),
        hdr: hdr_active(target.adapterId, target.id),
        sdr_white_nits: sdr_white_nits(target.adapterId, target.id),
        gpu: gpu_vendor(target.adapterId),
        gdi_name,
    })
}

/// The maker of `adapter`, from its device path. The target's adapter is the one with the
/// display engine (and the gamma ramp), even when another GPU renders.
fn gpu_vendor(adapter: LUID) -> GpuVendor {
    match device_info::<DISPLAYCONFIG_ADAPTER_NAME>(adapter, 0) {
        Ok(name) => GpuVendor::from_device_path(&from_wide_buf(&name.adapterDevicePath)),
        Err(error) => {
            debug!(code = error.0, "adapter name unavailable");
            GpuVendor::Unknown
        }
    }
}

/// The active paths, retried when the topology changes between sizing and filling the buffers.
fn query_active_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, EnumerateError> {
    const ATTEMPTS: usize = 4;
    let os_error = |status: WIN32_ERROR| EnumerateError::QueryDisplayConfig(win32_error(status));

    for _ in 0..ATTEMPTS {
        let (mut path_count, mut mode_count) = (0_u32, 0_u32);
        // SAFETY: both pointers refer to live, writable u32s.
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &raw mut path_count, &raw mut mode_count)
        };
        if status != ERROR_SUCCESS {
            return Err(os_error(status));
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: the buffers hold exactly `path_count` and `mode_count` elements, which is what
        // the counts tell the API. They are updated to the number written.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                paths.as_mut_ptr(),
                &raw mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        match status {
            ERROR_SUCCESS => {
                paths.truncate(path_count as usize);
                return Ok(paths);
            }
            ERROR_INSUFFICIENT_BUFFER => debug!("display topology changed while querying; retrying"),
            status => return Err(os_error(status)),
        }
    }
    Err(EnumerateError::TopologyUnstable)
}

/// Whether the target is outputting HDR.
///
/// Windows 11 24H2 added `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2`, whose `activeColorMode`
/// tells HDR from WCG (SDR with Auto Color Management) directly. On older builds the v1 query
/// sets `advancedColorEnabled` for both. There, ACM also sets `wideColorEnforced`, which plain
/// HDR does not.
fn hdr_active(adapter: LUID, target_id: u32) -> bool {
    if let Ok(info) = device_info::<AdvancedColorInfo2>(adapter, target_id) {
        return info.active_color_mode == ADVANCED_COLOR_MODE_HDR;
    }
    match device_info::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(adapter, target_id) {
        Ok(info) => {
            // SAFETY: both union variants are a plain u32 (a bitfield struct or its raw value),
            // so every bit pattern is a valid `value`.
            let flags = unsafe { info.Anonymous.value };
            flags & ADVANCED_COLOR_ENABLED != 0 && flags & WIDE_COLOR_ENFORCED == 0
        }
        Err(error) => {
            debug!(code = error.0, target_id, "advanced color state unavailable; assuming SDR");
            false
        }
    }
}

/// The target's SDR white level in nits. Windows reports it in thousandths of 80 nits, and
/// Gloam converts it as `value / 1000.0 * 80.0` (kept in that order for identical rounding).
fn sdr_white_nits(adapter: LUID, target_id: u32) -> f64 {
    match device_info::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(adapter, target_id) {
        Ok(level) if level.SDRWhiteLevel != 0 => {
            sanitize_sdr_white(f64::from(level.SDRWhiteLevel) / 1000.0 * 80.0)
        }
        Ok(_) => DEFAULT_SDR_WHITE_NITS,
        Err(error) => {
            debug!(code = error.0, target_id, "SDR white level unavailable");
            DEFAULT_SDR_WHITE_NITS
        }
    }
}

/// A `DisplayConfigGetDeviceInfo` request/response packet.
///
/// # Safety
///
/// Implementors must be `#[repr(C)]` structs whose first field is their
/// `DISPLAYCONFIG_DEVICE_INFO_HEADER`, laid out as the packet [`KIND`](Self::KIND) is
/// documented to be. Any bit pattern the OS writes must be a valid value.
unsafe trait DeviceInfoPacket: Default {
    /// The request type the packet answers.
    const KIND: DISPLAYCONFIG_DEVICE_INFO_TYPE;

    fn header_mut(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER;
}

/// Asks the display configuration for packet `P` about the source or target `id` on `adapter`.
fn device_info<P: DeviceInfoPacket>(adapter: LUID, id: u32) -> Result<P, WIN32_ERROR> {
    let mut packet = P::default();
    *packet.header_mut() = DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: P::KIND,
        size: size_of_u32::<P>(),
        adapterId: adapter,
        id,
    };
    // SAFETY: `P` starts with its header and is `size` bytes long (the `DeviceInfoPacket`
    // contract). The pointer is derived from the whole packet, so the OS may fill all of it.
    let status = unsafe { DisplayConfigGetDeviceInfo(ptr::from_mut(&mut packet).cast()) };
    if status == 0 { Ok(packet) } else { Err(WIN32_ERROR(status.cast_unsigned())) }
}

macro_rules! device_info_packets {
    ($($packet:ty => $kind:expr),* $(,)?) => {$(
        // SAFETY: a `#[repr(C)]` packet that starts with its header (the `windows` crate's
        // generated bindings, or `AdvancedColorInfo2` below), made of integers and integer
        // unions, so any bit pattern is valid.
        unsafe impl DeviceInfoPacket for $packet {
            const KIND: DISPLAYCONFIG_DEVICE_INFO_TYPE = $kind;

            fn header_mut(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER {
                &mut self.header
            }
        }
    )*};
}

device_info_packets! {
    DISPLAYCONFIG_SOURCE_DEVICE_NAME => DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME => DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO => DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL => DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_ADAPTER_NAME => DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    AdvancedColorInfo2 => DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2,
}

/// `advancedColorEnabled` in the v1 advanced-color bitfield.
const ADVANCED_COLOR_ENABLED: u32 = 1 << 1;
/// `wideColorEnforced` in the v1 advanced-color bitfield.
const WIDE_COLOR_ENFORCED: u32 = 1 << 2;

/// `DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2` (Windows 11 24H2, SDK 10.0.26100). The
/// `windows` crate does not have it yet.
const DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(15);
/// `DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR`.
const ADVANCED_COLOR_MODE_HDR: i32 = 2;

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2`, mirrored from `wingdi.h` (SDK 10.0.26100).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    /// Bitfield: supported, active, reserved, limited by policy, HDR supported, HDR user
    /// enabled, WCG supported, WCG user enabled.
    flags: u32,
    color_encoding: DISPLAYCONFIG_COLOR_ENCODING,
    bits_per_color_channel: u32,
    /// `DISPLAYCONFIG_ADVANCED_COLOR_MODE`: SDR, WCG or HDR.
    active_color_mode: i32,
}

const _: () = assert!(size_of::<AdvancedColorInfo2>() == 36);

/// A desktop monitor from `EnumDisplayMonitors`.
struct DesktopMonitor {
    handle: HMONITOR,
    gdi_name: String,
    rect: Rect,
}

fn desktop_monitors() -> Result<Vec<DesktopMonitor>, EnumerateError> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    let context = LPARAM(ptr::from_mut(&mut handles).expose_provenance().cast_signed());
    // SAFETY: `collect_monitor` matches MONITORENUMPROC. `context` carries a pointer to
    // `handles`, which outlives the call and is not otherwise touched until it returns, and the
    // callback runs synchronously on this thread.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), context) };
    if !ok.as_bool() {
        return Err(EnumerateError::EnumMonitors(io::Error::last_os_error()));
    }

    Ok(handles
        .into_iter()
        .filter_map(|handle| {
            let mut info = MONITORINFOEXW {
                monitorInfo: MONITORINFO { cbSize: size_of_u32::<MONITORINFOEXW>(), ..Default::default() },
                ..Default::default()
            };
            // SAFETY: `cbSize` announces a MONITORINFOEXW, and the pointer is derived from the
            // whole struct, so the OS may fill `szDevice` too.
            let ok = unsafe { GetMonitorInfoW(handle, ptr::from_mut(&mut info).cast()) };
            if ok.as_bool() {
                Some(DesktopMonitor {
                    handle,
                    gdi_name: from_wide_buf(&info.szDevice),
                    rect: info.monitorInfo.rcMonitor.into(),
                })
            } else {
                debug!("monitor vanished during enumeration");
                None
            }
        })
        .collect())
}

unsafe extern "system" fn collect_monitor(monitor: HMONITOR, _: HDC, _: *mut RECT, context: LPARAM) -> BOOL {
    let handles = ptr::with_exposed_provenance_mut::<Vec<HMONITOR>>(context.0.cast_unsigned());
    // SAFETY: `context` is the `&mut Vec<HMONITOR>` that `desktop_monitors` exposed for the
    // duration of the EnumDisplayMonitors call that invokes this callback, and nothing else
    // accesses the vector meanwhile.
    unsafe { (*handles).push(monitor) };
    TRUE
}

fn win32_error(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status.0.cast_signed())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: &str, hmonitor: isize) -> Display {
        Display {
            id: DisplayId(id.to_owned()),
            gdi_name: format!(r"\\.\{id}"),
            friendly_name: id.to_owned(),
            hmonitor,
            rect: Rect::default(),
            hdr: false,
            sdr_white_nits: DEFAULT_SDR_WHITE_NITS,
            gpu: GpuVendor::Unknown,
        }
    }

    #[test]
    fn finds_display_by_monitor() {
        let displays = [display("A", 0x10), display("B", 0x20), display("C", 0x20)];
        assert_eq!(display_for_monitor(&displays, 0x20).map(|d| d.id.as_str()), Some("B"));
        assert!(display_for_monitor(&displays, 0x30).is_none());
    }

    #[test]
    fn unmatched_displays_never_match_a_null_monitor() {
        let displays = [display("A", 0)];
        assert!(display_for_monitor(&displays, 0).is_none());
    }

    #[test]
    fn rect_size() {
        let rect = Rect { left: -1920, top: 0, right: 0, bottom: 1080 };
        assert_eq!((rect.width(), rect.height()), (1920, 1080));
    }

    #[test]
    fn packet_sizes_match_wingdi() {
        assert_eq!(size_of::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(), 20);
        assert_eq!(size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(), 32);
        assert_eq!(size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(), 24);
        assert_eq!(size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(), 84);
        assert_eq!(size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(), 420);
        assert_eq!(size_of::<DISPLAYCONFIG_ADAPTER_NAME>(), 276);
    }

    #[test]
    fn vendor_from_adapter_paths() {
        let cases = [
            (
                r"\\?\PCI#VEN_10DE&DEV_2C02&SUBSYS_205E1458&REV_A1#4&1b3a8d1&0&0019#{5b45201d}",
                GpuVendor::Nvidia,
            ),
            (r"\\?\pci#ven_1002&dev_7480&subsys_0e361002&rev_c7#6&2c1f&0&0#{5b45201d}", GpuVendor::Amd),
            (r"\\?\PCI#VEN_8086&DEV_A780#3&11583659&0&10#{5b45201d}", GpuVendor::Intel),
            (r"\\?\PCI#VEN_1AB8&DEV_0010#x", GpuVendor::Other(0x1AB8)),
            (r"\\?\ROOT#DISPLAY#0000#{5b45201d}", GpuVendor::Unknown),
            ("VEN_12", GpuVendor::Unknown),
            ("VEN_XYZW&VEN_10DE", GpuVendor::Nvidia),
            ("", GpuVendor::Unknown),
        ];
        for (path, vendor) in cases {
            assert_eq!(GpuVendor::from_device_path(path), vendor, "{path}");
        }
        assert_eq!(GpuVendor::Other(0x1AB8).to_string(), "PCI vendor 1AB8");
    }
}
