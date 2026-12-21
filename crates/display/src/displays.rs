//! Enumerating the active displays: identity, desktop placement, HDR state and SDR white level.
//!
//! The source of truth is the display configuration (`QueryDisplayConfig` +
//! `DisplayConfigGetDeviceInfo`), which knows every active path's GDI source, monitor identity
//! and advanced-color state. `EnumDisplayMonitors` then adds the `HMONITOR` and desktop
//! rectangle that window-to-display mapping needs.

use std::fmt;
use std::io;
use std::ptr;

use tracing::debug;
use windows::Win32::Devices::Display::{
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

/// An active display, as found by [`active_displays`].
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// Stable identity (see [`DisplayId`]).
    pub id: DisplayId,
    /// GDI source name (`\\.\DISPLAYn`): what gamma ramps are read and written through. It can
    /// change whenever the topology does.
    pub gdi_name: String,
    /// The monitor's EDID name (e.g. `ACME 27HDR`), or the GDI name when the monitor reports none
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
    /// Where it cannot be read, the level last known for the display (see [`active_displays`]).
    pub sdr_white_nits: f64,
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

/// Enumerates the active displays, in display-configuration path order, and says whether that is
/// every one of them. `known` is the displays as last read: a display whose SDR white level cannot
/// be read now keeps the one it had there.
///
/// A display whose GDI source name cannot be read is left out, as is one whose monitor identity
/// cannot be read now though it was before (as can happen while the topology changes): taken for
/// another display, or its GDI name for its identity, it would look like a change that never
/// happened. A monitor whose identity was never read goes by its GDI name.
///
/// A display cloned to several monitors appears once per monitor, and the entries share
/// `gdi_name` and `hmonitor`.
///
/// # Errors
///
/// If the display configuration or the desktop monitors cannot be read at all.
pub fn active_displays(known: &[Display]) -> Result<(Vec<Display>, bool), EnumerateError> {
    let paths = query_active_paths()?;
    let monitors = desktop_monitors()?;
    let mut complete = true;
    let displays = paths
        .iter()
        .filter_map(|path| {
            let display = describe(path, &monitors, known);
            complete &= display.is_some();
            display
        })
        .collect();
    Ok((displays, complete))
}

/// The first display shown on desktop monitor `hmonitor` (e.g. from `MonitorFromWindow`).
#[must_use]
pub fn display_for_monitor(displays: &[Display], hmonitor: isize) -> Option<&Display> {
    if hmonitor == 0 {
        return None;
    }
    displays.iter().find(|display| display.hmonitor == hmonitor)
}

/// The display on `path`, or `None` if it cannot be read in full (see [`active_displays`]).
fn describe(
    path: &DISPLAYCONFIG_PATH_INFO,
    monitors: &[DesktopMonitor],
    known: &[Display],
) -> Option<Display> {
    let source = &path.sourceInfo;
    let target = &path.targetInfo;

    let gdi_name = match device_info::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(source.adapterId, source.id) {
        Ok(name) => from_wide_buf(&name.viewGdiDeviceName),
        Err(error) => {
            debug!(code = error.0, source = source.id, "GDI source name unavailable");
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
                if identity_read(known, &gdi_name) {
                    return None;
                }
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
        friendly_name,
        hmonitor: monitor.map_or(0, |monitor| monitor.handle.0.addr().cast_signed()),
        rect: monitor.map_or_else(Rect::default, |monitor| monitor.rect),
        hdr: hdr_active(target.adapterId, target.id),
        sdr_white_nits: sdr_white_nits(target.adapterId, target.id)
            .unwrap_or_else(|| known_white(known, &id)),
        id,
        gdi_name,
    })
}

/// Whether `known` has a monitor at `gdi_name` that was read by its own identity, not by its GDI
/// name: one whose identity cannot be read now is left out, not taken for another display.
fn identity_read(known: &[Display], gdi_name: &str) -> bool {
    known.iter().any(|display| display.gdi_name == gdi_name && display.id.0 != gdi_name)
}

/// The SDR white level `known` has for display `id`, for when it cannot be read now:
/// [`DEFAULT_SDR_WHITE_NITS`] for a display not read before.
fn known_white(known: &[Display], id: &DisplayId) -> f64 {
    known
        .iter()
        .find(|display| display.id == *id)
        .map_or(DEFAULT_SDR_WHITE_NITS, |display| display.sdr_white_nits)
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
        // No display is on (a session without one): there is nothing to fill, and empty buffers
        // are not worth handing to the API.
        if path_count == 0 {
            return Ok(Vec::new());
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

/// The target's SDR white level in nits, or `None` if it cannot be read. Windows reports it in
/// thousandths of 80 nits, and Gloam converts it as `value / 1000.0 * 80.0` (kept in that order
/// for identical rounding).
fn sdr_white_nits(adapter: LUID, target_id: u32) -> Option<f64> {
    match device_info::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(adapter, target_id) {
        Ok(level) if level.SDRWhiteLevel != 0 => {
            Some(sanitize_sdr_white(f64::from(level.SDRWhiteLevel) / 1000.0 * 80.0))
        }
        Ok(_) => Some(DEFAULT_SDR_WHITE_NITS),
        Err(error) => {
            debug!(code = error.0, target_id, "SDR white level unavailable");
            None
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
    fn a_monitor_whose_identity_cannot_be_read_goes_by_its_gdi_name_unless_it_was_read_before() {
        let read = Display { gdi_name: r"\\.\DISPLAY1".to_owned(), ..display("A", 0x10) };
        assert!(identity_read(std::slice::from_ref(&read), r"\\.\DISPLAY1"));
        assert!(!identity_read(std::slice::from_ref(&read), r"\\.\DISPLAY2"));
        assert!(!identity_read(&[], r"\\.\DISPLAY1"), "at startup");
        let by_name = Display { id: DisplayId(read.gdi_name.clone()), ..read };
        assert!(!identity_read(&[by_name], r"\\.\DISPLAY1"));
    }

    #[test]
    fn a_white_level_that_cannot_be_read_is_the_one_last_known() {
        let known = [Display { sdr_white_nits: 320.0, ..display("A", 0x10) }];
        assert!((known_white(&known, &known[0].id) - 320.0).abs() < f64::EPSILON);
        let new = DisplayId("B".to_owned());
        assert!((known_white(&known, &new) - DEFAULT_SDR_WHITE_NITS).abs() < f64::EPSILON);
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
    }
}
