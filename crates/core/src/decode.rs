//! Hand decoders for the ETW events we subscribe to, plus the subscription table itself.
//!
//! TDH-based decoding is both slow and wrong for DXGI: the `SwapChain` templates contain
//! count-referenced pointer arrays (`ppBackBuffers{count=BackbufferCount}`) that `TraceEvent` and other
//! generic parsers mis-size, zeroing every later field. Layouts here follow the manifests on Windows
//! 11 build 26300. ETW payloads are packed: `UInt8` is 1 byte, `win:Boolean` 4 bytes, and `Pointer`
//! the size recorded in the event header (4 for 32-bit processes).

use thiserror::Error;

use crate::{ColorSpace, Format, Hwnd, Observation, Pid, SurfaceLuid, SwapChainDesc, SwapChainKey};

/// The providers this crate understands.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Provider {
    /// `Microsoft-Windows-DXGI`
    Dxgi,
    /// `Microsoft-Windows-Dwm-Core`
    DwmCore,
    /// `Microsoft-Windows-Kernel-Process`
    KernelProcess,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::Dxgi, Self::DwmCore, Self::KernelProcess];

    #[must_use]
    pub const fn guid(self) -> u128 {
        match self {
            Self::Dxgi => 0xca11_c036_0102_4a2d_a6ad_f03c_fed5_d3c9,
            Self::DwmCore => 0x9e9b_ba3c_2e38_40cb_99f4_9e82_8142_5164,
            Self::KernelProcess => 0x22fb_2cd6_0e7b_422b_a0c7_2fad_1fd0_e716,
        }
    }

    #[must_use]
    pub fn from_guid(guid: u128) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.guid() == guid)
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dxgi => "Microsoft-Windows-DXGI",
            Self::DwmCore => "Microsoft-Windows-Dwm-Core",
            Self::KernelProcess => "Microsoft-Windows-Kernel-Process",
        }
    }

    /// What to enable for this provider.
    #[must_use]
    pub const fn subscription(self) -> Subscription {
        match self {
            // Objects (swapchain lifetime, rundown) | Events (present, resize, color space).
            Self::Dxgi => Subscription {
                level: LEVEL_VERBOSE,
                keywords: 0x1 | 0x2,
                event_ids: &[
                    dxgi::SWAPCHAIN_START,
                    dxgi::SWAPCHAIN_STOP,
                    dxgi::SWAPCHAIN_DC_START,
                    dxgi::PRESENT_START,
                    dxgi::RESIZE_BUFFERS_STOP,
                    dxgi::SET_COLOR_SPACE1,
                ],
                rundown_keywords: Some(0x1),
            },
            // Windowed flip-model frames (0x1) | display-surface candidate attributes (0x200, verbose).
            Self::DwmCore => Subscription {
                level: LEVEL_VERBOSE,
                keywords: 0x1 | 0x200,
                event_ids: &[dwm::CANDIDATE_ATTRIBUTES, dwm::WINDOWED_FLIP_CONSUMED],
                rundown_keywords: None,
            },
            // WINEVENT_KEYWORD_PROCESS.
            Self::KernelProcess => Subscription {
                level: LEVEL_INFORMATIONAL,
                keywords: 0x10,
                event_ids: &[process::START, process::STOP],
                rundown_keywords: None,
            },
        }
    }
}

pub const LEVEL_INFORMATIONAL: u8 = 4;
pub const LEVEL_VERBOSE: u8 = 5;

/// How a provider is enabled: level, keywords, an event-ID allow list (filtered in the provider, so
/// unwanted events never reach our buffers), and whether to request capture-state rundown.
#[derive(Clone, Copy, Debug)]
pub struct Subscription {
    pub level: u8,
    pub keywords: u64,
    pub event_ids: &'static [u16],
    pub rundown_keywords: Option<u64>,
}

pub mod dxgi {
    pub const SWAPCHAIN_START: u16 = 10;
    pub const SWAPCHAIN_STOP: u16 = 11;
    pub const SWAPCHAIN_DC_START: u16 = 12;
    pub const PRESENT_START: u16 = 42;
    pub const RESIZE_BUFFERS_STOP: u16 = 46;
    pub const SET_COLOR_SPACE1: u16 = 69;
}

pub mod dwm {
    pub const CANDIDATE_ATTRIBUTES: u16 = 291;
    pub const WINDOWED_FLIP_CONSUMED: u16 = 467;
}

pub mod process {
    pub const START: u16 = 1;
    pub const STOP: u16 = 2;
}

/// Pointer width of the process that logged an event (from `EVENT_HEADER_FLAG_32_BIT_HEADER`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PointerSize {
    Four,
    Eight,
}

impl PointerSize {
    const fn bytes(self) -> usize {
        match self {
            Self::Four => 4,
            Self::Eight => 8,
        }
    }
}

/// One undecoded event: the header fields we need and the user-data payload.
#[derive(Clone, Copy, Debug)]
pub struct RawEvent<'a> {
    pub provider: Provider,
    pub id: u16,
    pub version: u8,
    /// Process ID from the event header (the process that logged the event).
    pub pid: Pid,
    pub pointer_size: PointerSize,
    pub data: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Error)]
#[error("{provider:?} event {id} v{version}: {problem}")]
pub struct DecodeError {
    pub provider: Provider,
    pub id: u16,
    pub version: u8,
    pub problem: Problem,
}

/// Why an event yielded nothing usable.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Error)]
pub enum Problem {
    /// The payload ends before a field the decoder reads; `needed` is the shortest that would do.
    #[error("payload is {len} bytes, need at least {needed}")]
    Short { len: usize, needed: usize },
    /// A version whose layout nobody checked against the decoder: its fields may have moved.
    #[error("layout not verified against the decoder, so these events are skipped")]
    UnknownLayout,
    /// A value its type does not define, so the field is not where the decoder read it.
    #[error("{field} is {value}, which its type does not define")]
    OutOfRange { field: &'static str, value: u32 },
}

/// Decodes one event. `Ok(None)` means the event is valid but carries nothing we track.
pub fn decode(ev: &RawEvent<'_>) -> Result<Option<Observation>, DecodeError> {
    let mut r = Reader { data: ev.data, pos: 0, ptr: ev.pointer_size.bytes() };
    let decoded = match ev.provider {
        Provider::Dxgi => decode_dxgi(ev, &mut r),
        Provider::DwmCore => decode_dwm(ev.id, ev.version, &mut r),
        Provider::KernelProcess => decode_process(ev.id, ev.version, &mut r),
    };
    decoded.map_err(|problem| DecodeError { provider: ev.provider, id: ev.id, version: ev.version, problem })
}

fn decode_dxgi(ev: &RawEvent<'_>, r: &mut Reader<'_>) -> Result<Option<Observation>, Problem> {
    let key = |ptr| SwapChainKey { pid: ev.pid, ptr };
    Ok(Some(match ev.id {
        dxgi::SWAPCHAIN_START | dxgi::SWAPCHAIN_DC_START => {
            let (ptr, desc) = swapchain_desc(r)?;
            Observation::SwapChainCreated { key: key(ptr), desc, rundown: ev.id == dxgi::SWAPCHAIN_DC_START }
        }
        dxgi::SWAPCHAIN_STOP => Observation::SwapChainDestroyed { key: key(r.ptr()?) },
        dxgi::PRESENT_START => Observation::Presented { key: key(r.ptr()?) },
        dxgi::SET_COLOR_SPACE1 => {
            let ptr = r.ptr()?;
            Observation::ColorSpaceSet { key: key(ptr), color_space: ColorSpace(r.u32()?) }
        }
        dxgi::RESIZE_BUFFERS_STOP => {
            let ptr = r.ptr()?;
            let hresult = r.u32()?;
            r.skip(1)?; // NewUserBackbufferCount
            let buffers = usize::from(r.u8()?);
            r.skip_ptrs(buffers)?; // ppNewBackBuffers
            r.skip_ptrs(2)?; // pNewPrimary, pNewProxyPrimary
            let (width, height, format) = (r.u32()?, r.u32()?, Format(r.u32()?));
            // A failed ResizeBuffers leaves the swapchain as it was.
            if hresult & 0x8000_0000 != 0 {
                return Ok(None);
            }
            Observation::BuffersResized { key: key(ptr), format, width, height }
        }
        _ => return Ok(None),
    }))
}

/// `SwapChain` start/stop/`DC_Start` share one template; everything we need precedes the second and
/// third pointer arrays, so the tail is not required to be present.
fn swapchain_desc(r: &mut Reader<'_>) -> Result<(u64, SwapChainDesc), Problem> {
    let ptr = r.ptr()?;
    r.skip_ptrs(3)?; // factory, device, output
    r.skip(1)?; // UserBackbufferCount
    let buffers = usize::from(r.u8()?);
    r.skip_ptrs(buffers)?; // ppBackBuffers
    r.skip_ptrs(2)?; // pPrimary, pProxyPrimary
    let (width, height) = (r.u32()?, r.u32()?);
    r.skip(8)?; // refresh numerator/denominator
    let format = Format(r.u32()?);
    r.skip(5 * 4)?; // scanline ordering, scaling, sample count/quality, usage
    let hwnd = r.ptr()?;
    r.skip(4)?; // Windowed
    let (swap_effect, flags) = (r.u32()?, r.u32()?);
    let hwnd = (hwnd != 0).then_some(Hwnd::from_raw(hwnd));
    Ok((ptr, SwapChainDesc { hwnd, format, width, height, swap_effect, flags }))
}

type DwmDecoder = fn(&mut Reader<'_>) -> Result<Observation, Problem>;

/// The `(event id, version)` pairs whose manifest template matches what their decoder reads, up to the
/// last field it uses. DWM evidence can decide HDR or SDR for a window, so a version nobody checked is
/// skipped rather than read at offsets that may have moved.
///
/// The manifests of Windows 10 1511 to 22H2, Windows 11 21H2 to 26H2 and build 26300 all have version 0
/// of both events, in these layouts (467 exists from Windows 11 22H2 on).
const DWM_LAYOUTS: [(u16, u8, DwmDecoder); 2] = [
    (dwm::CANDIDATE_ATTRIBUTES, 0, candidate_attributes_v0),
    (dwm::WINDOWED_FLIP_CONSUMED, 0, windowed_flip_consumed_v0),
];

fn decode_dwm(id: u16, version: u8, r: &mut Reader<'_>) -> Result<Option<Observation>, Problem> {
    match DWM_LAYOUTS.iter().find(|&&(i, v, _)| (i, v) == (id, version)) {
        Some((.., decoder)) => decoder(r).map(Some),
        None if DWM_LAYOUTS.iter().any(|&(i, ..)| i == id) => Err(Problem::UnknownLayout),
        None => Ok(None),
    }
}

fn candidate_attributes_v0(r: &mut Reader<'_>) -> Result<Observation, Problem> {
    let surface = SurfaceLuid(r.u64()?);
    r.skip(7 * 4)?; // DirectFlip/overlay compatibility flags, surface size
    let format = r.format("PixelFormat")?;
    r.skip(4 + 12 * 4 + 2 * 4)?; // Flags, src/dst/clip rects, Rotation, Blend
    Ok(Observation::DwmSurface { surface, format, color_space: r.color_space("ColorSpace")? })
}

fn windowed_flip_consumed_v0(r: &mut Reader<'_>) -> Result<Observation, Problem> {
    let hwnd = Hwnd::from_raw(r.u64()?);
    r.skip(8 + 8 + 4 + 4 + 4)?; // adapter LUIDs, VidPn source/target, uniqueId
    Ok(Observation::DwmWindowFlip { hwnd, surface: SurfaceLuid(r.u64()?) })
}

fn decode_process(id: u16, version: u8, r: &mut Reader<'_>) -> Result<Option<Observation>, Problem> {
    Ok(Some(match id {
        process::START => {
            let pid = Pid(r.u32()?);
            // v3+ inserted ProcessSequenceNumber before CreateTime.
            r.skip(if version >= 3 { 8 + 8 } else { 8 })?;
            Observation::ProcessStarted { pid, parent: Pid(r.u32()?) }
        }
        process::STOP => Observation::ProcessExited { pid: Pid(r.u32()?) },
        _ => return Ok(None),
    }))
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    ptr: usize,
}

impl Reader<'_> {
    const fn short(&self, needed: usize) -> Problem {
        Problem::Short { len: self.data.len(), needed }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], Problem> {
        let end = self.pos + N;
        let bytes = self.data.get(self.pos..end).ok_or(self.short(end))?;
        self.pos = end;
        Ok(bytes.try_into().expect("slice length equals N"))
    }

    fn skip(&mut self, n: usize) -> Result<(), Problem> {
        let end = self.pos + n;
        if end > self.data.len() {
            return Err(self.short(end));
        }
        self.pos = end;
        Ok(())
    }

    fn skip_ptrs(&mut self, count: usize) -> Result<(), Problem> {
        self.skip(count * self.ptr)
    }

    fn u8(&mut self) -> Result<u8, Problem> {
        Ok(self.take::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, Problem> {
        self.take().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, Problem> {
        self.take().map(u64::from_le_bytes)
    }

    fn ptr(&mut self) -> Result<u64, Problem> {
        if self.ptr == 4 { self.u32().map(u64::from) } else { self.u64() }
    }

    fn format(&mut self, field: &'static str) -> Result<Format, Problem> {
        let value = self.u32()?;
        Some(Format(value)).filter(|f| f.is_defined()).ok_or(Problem::OutOfRange { field, value })
    }

    fn color_space(&mut self, field: &'static str) -> Result<ColorSpace, Problem> {
        let value = self.u32()?;
        Some(ColorSpace(value)).filter(|cs| cs.is_defined()).ok_or(Problem::OutOfRange { field, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn run(provider: Provider, id: u16, version: u8, pid: u32, data: &[u8]) -> Option<Observation> {
        let ev = RawEvent { provider, id, version, pid: Pid(pid), pointer_size: PointerSize::Eight, data };
        decode(&ev).expect("decodes")
    }

    // Real payloads captured on the target machine (Windows 11 26300) by the C# prototype.

    #[test]
    fn dxgi_swapchain_start_from_brave() {
        let data = hex(concat!(
            "102ACE26F2010000806AABD8F1010000A03691DBF10100000000000000000000020208299930F2010000C82B9930",
            "F201000000000000000000000000000000000000CB000000170000000000000001000000570000000000000000",
            "000000010000000000000030000000000000000000000001000000030000000000000001000000200C00000000",
            "00000100000000000000F80B000000000000E8030000000000000000000000000000000000000000000000740F",
            "000000000000000000000000",
        ));
        // The prototype logged at most the first 192 bytes; everything decoded precedes that.
        let Some(Observation::SwapChainCreated { key, desc, rundown }) =
            run(Provider::Dxgi, dxgi::SWAPCHAIN_START, 0, 27456, &data)
        else {
            panic!("not a swapchain")
        };
        assert_eq!(key, SwapChainKey::new(27456, 0x1f2_26ce_2a10));
        assert!(!rundown);
        assert_eq!(desc.format, Format::B8G8R8A8_UNORM);
        assert_eq!((desc.width, desc.height), (203, 23)); // a Chromium URL bubble
        assert_eq!(desc.hwnd, None); // composition swapchain
        assert_eq!(desc.swap_effect, 3); // FLIP_DISCARD
    }

    #[test]
    fn dxgi_swapchain_dc_start_rundown() {
        let data = hex(concat!(
            "603C4DE815020000A05A5EE515020000E0E426E81502000000000000000000000202F8884BE81502000078B261",
            "E7150200000000000000000000000000000000000037080000D00400000000000001000000570000000000000000",
            "000000010000000000000030000000000000000000000001000000030000000000000001000000B40800000000",
            "00000100000000000000AC08000000000000B8080000000000000000000000000000000000000000000000B008",
            "000000000000010000000000",
        ));
        let Some(Observation::SwapChainCreated { key, desc, rundown }) =
            run(Provider::Dxgi, dxgi::SWAPCHAIN_DC_START, 0, 33444, &data)
        else {
            panic!("not a swapchain")
        };
        assert!(rundown);
        assert_eq!(key.ptr, 0x215_e84d_3c60);
        assert_eq!((desc.width, desc.height, desc.format), (2103, 1232, Format::B8G8R8A8_UNORM));
    }

    #[test]
    fn dxgi_set_color_space() {
        let data = hex("102ACE26F201000000000000");
        assert_eq!(
            run(Provider::Dxgi, dxgi::SET_COLOR_SPACE1, 0, 27456, &data),
            Some(Observation::ColorSpaceSet {
                key: SwapChainKey::new(27456, 0x1f2_26ce_2a10),
                color_space: ColorSpace::RGB_FULL_G22_NONE_P709,
            })
        );
    }

    #[test]
    fn dxgi_present() {
        let data = hex("D0806903B102000000000000000000000000000000000000");
        assert_eq!(
            run(Provider::Dxgi, dxgi::PRESENT_START, 0, 29984, &data),
            Some(Observation::Presented { key: SwapChainKey::new(29984, 0x2b1_0369_80d0) })
        );
    }

    #[test]
    fn dxgi_resize_buffers_with_six_buffers() {
        let data = hex(concat!(
            "9009AC5E1A00000000000000060678B3485F1A00000088B5485F1A000000A8B9485F1A000000B8BB485F1A0000",
            "00C8BD485F1A00000058BA485F1A00000000000000000000000000000000000000700D0000A00500001800000040",
            "08000001000000401C000000000000EC1D000000000000F01D000000000000F41D000000000000F81D00000000",
            "0000FC1D000000000000001E000000000000D81D00000000000000000000000000000600000000000000000000",
            "0000000000000000000000",
        ));
        assert_eq!(
            run(Provider::Dxgi, dxgi::RESIZE_BUFFERS_STOP, 0, 17128, &data),
            Some(Observation::BuffersResized {
                key: SwapChainKey::new(17128, 0x1a_5eac_0990),
                format: Format::R10G10B10A2_UNORM,
                width: 3440,
                height: 1440,
            })
        );
    }

    #[test]
    fn failed_resize_is_ignored() {
        let mut data = vec![0u8; 8];
        data.extend_from_slice(&0x887A_0001_u32.to_le_bytes()); // DXGI_ERROR_INVALID_CALL
        data.extend_from_slice(&[0, 0]); // no buffers
        data.extend_from_slice(&[0; 16 + 16]);
        assert_eq!(run(Provider::Dxgi, dxgi::RESIZE_BUFFERS_STOP, 0, 1, &data), None);
    }

    #[test]
    fn thirty_two_bit_swapchain_pointers() {
        // A 32-bit game: 4-byte pointers, two back buffers.
        let mut d = Vec::new();
        let ptr = |d: &mut Vec<u8>, v: u32| d.extend_from_slice(&v.to_le_bytes());
        ptr(&mut d, 0x00AB_CDEF);
        for v in [1, 2, 3] {
            ptr(&mut d, v);
        }
        d.extend_from_slice(&[2, 2]);
        for v in [0x10, 0x11, 4, 5] {
            ptr(&mut d, v);
        }
        for v in [1920u32, 1080, 60, 1, 24, 0, 0, 1, 0, 0x20] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        ptr(&mut d, 0x0006_0606); // OutputWindow
        for v in [1u32, 4, 0x800] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        let ev = RawEvent {
            provider: Provider::Dxgi,
            id: dxgi::SWAPCHAIN_START,
            version: 0,
            pid: Pid(7),
            pointer_size: PointerSize::Four,
            data: &d,
        };
        let Ok(Some(Observation::SwapChainCreated { key, desc, .. })) = decode(&ev) else { panic!() };
        assert_eq!(key.ptr, 0x00AB_CDEF);
        assert_eq!(desc.hwnd, Some(Hwnd(0x0006_0606)));
        assert_eq!((desc.width, desc.format, desc.swap_effect, desc.flags), (1920, Format(24), 4, 0x800));
    }

    fn candidate_attributes() -> Vec<u8> {
        hex(concat!(
            "0B38A90D000000000100000000000000010000000000000000000000DA0600008503000057000000000000000000",
            "000000000000DA06000085030000C9040000BA010000A30B00003F050000C9040000BB010000A30B00003F050000",
            "010000000000000000000000",
        ))
    }

    fn windowed_flip_consumed() -> Vec<u8> {
        hex(concat!(
            "96050300000000000156010000000000015601000000000000000000001100002000000060366",
            "30E00000000010000000000000001000000000000000000000000050000D0020000",
        ))
    }

    fn problem(provider: Provider, id: u16, version: u8, data: &[u8]) -> Problem {
        let ev = RawEvent { provider, id, version, pid: Pid(1), pointer_size: PointerSize::Eight, data };
        decode(&ev).expect_err("fails").problem
    }

    #[test]
    fn dwm_candidate_attributes() {
        assert_eq!(
            run(Provider::DwmCore, dwm::CANDIDATE_ATTRIBUTES, 0, 34020, &candidate_attributes()),
            Some(Observation::DwmSurface {
                surface: SurfaceLuid(0x0DA9_380B),
                format: Format::B8G8R8A8_UNORM,
                color_space: ColorSpace::RGB_FULL_G22_NONE_P709,
            })
        );
    }

    #[test]
    fn dwm_windowed_flip_consumed() {
        assert_eq!(
            run(Provider::DwmCore, dwm::WINDOWED_FLIP_CONSUMED, 0, 34020, &windowed_flip_consumed()),
            Some(Observation::DwmWindowFlip { hwnd: Hwnd(0x30596), surface: SurfaceLuid(0x0E63_3660) })
        );
    }

    #[test]
    fn dwm_events_in_an_unverified_layout_are_skipped() {
        for (id, data) in [
            (dwm::CANDIDATE_ATTRIBUTES, candidate_attributes()),
            (dwm::WINDOWED_FLIP_CONSUMED, windowed_flip_consumed()),
        ] {
            assert_eq!(problem(Provider::DwmCore, id, 1, &data), Problem::UnknownLayout, "event {id}");
        }
    }

    #[test]
    fn dwm_formats_and_color_spaces_dxgi_does_not_define_are_rejected() {
        let with = |offset: usize, value: u32| {
            let mut data = candidate_attributes();
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            data
        };
        for (offset, field, value) in
            [(36, "PixelFormat", 116), (100, "ColorSpace", 25), (100, "ColorSpace", 0x8000)]
        {
            assert_eq!(
                problem(Provider::DwmCore, dwm::CANDIDATE_ATTRIBUTES, 0, &with(offset, value)),
                Problem::OutOfRange { field, value }
            );
        }
        let custom = run(Provider::DwmCore, dwm::CANDIDATE_ATTRIBUTES, 0, 1, &with(100, u32::MAX));
        assert!(matches!(custom, Some(Observation::DwmSurface { color_space: ColorSpace::CUSTOM, .. })));
    }

    #[test]
    fn process_start_v4_and_stop_v2() {
        let start = hex(concat!(
            "6C2E00001E160000000000000D586F510687DD01E83900003B12000000000000040000000000000003000000000000",
            "000101000000000010002000005C004400650076006900630065005C0048006100720064006400690073006B0056",
        ));
        assert_eq!(
            run(Provider::KernelProcess, process::START, 4, 14824, &start),
            Some(Observation::ProcessStarted { pid: Pid(11884), parent: Pid(14824) })
        );
        let stop = hex("C00100001D16000000000000C5C49F4F0687DD01");
        assert_eq!(
            run(Provider::KernelProcess, process::STOP, 2, 448, &stop),
            Some(Observation::ProcessExited { pid: Pid(448) })
        );
    }

    #[test]
    fn process_start_v0_layout() {
        let mut d = Vec::new();
        d.extend_from_slice(&500u32.to_le_bytes());
        d.extend_from_slice(&[0; 8]); // CreateTime
        d.extend_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            run(Provider::KernelProcess, process::START, 0, 4, &d),
            Some(Observation::ProcessStarted { pid: Pid(500), parent: Pid(4) })
        );
    }

    #[test]
    fn truncated_payload_reports_needed_length() {
        let ev = RawEvent {
            provider: Provider::Dxgi,
            id: dxgi::SET_COLOR_SPACE1,
            version: 0,
            pid: Pid(1),
            pointer_size: PointerSize::Eight,
            data: &[0; 10],
        };
        assert_eq!(decode(&ev).unwrap_err().problem, Problem::Short { len: 10, needed: 12 });
    }

    #[test]
    fn unrelated_ids_are_ignored() {
        assert_eq!(run(Provider::Dxgi, 43, 0, 1, &[]), None);
        assert_eq!(run(Provider::DwmCore, 468, 0, 1, &[]), None);
    }

    #[test]
    fn provider_guids_round_trip() {
        for p in Provider::ALL {
            assert_eq!(Provider::from_guid(p.guid()), Some(p));
        }
    }
}
