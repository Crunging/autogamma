//! Hand decoders for the ETW events we subscribe to, plus the subscription table itself.
//!
//! TDH-based decoding is both slow and wrong for DXGI: the `SwapChain` templates contain
//! count-referenced pointer arrays (`ppBackBuffers{count=BackbufferCount}`) that `TraceEvent` and other
//! generic parsers mis-size, zeroing every later field. Layouts here follow the manifests on Windows
//! 11 build 26300. ETW payloads are packed: `UInt8` is 1 byte, `win:Boolean` 4 bytes, and `Pointer`
//! the size recorded in the event header (4 for 32-bit processes).
//!
//! Most events become [`Observation`]s for the presentation state. Direct3D 11's video decoding events
//! become [`VideoEvent`]s instead: they only mean something once the service has paired them (see
//! [`crate::video`]).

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
    /// `Microsoft-Windows-Direct3D11`, for its video decoding events only.
    Direct3D11,
}

impl Provider {
    pub const ALL: [Self; 4] = [Self::Dxgi, Self::DwmCore, Self::KernelProcess, Self::Direct3D11];

    #[must_use]
    pub const fn guid(self) -> u128 {
        match self {
            Self::Dxgi => 0xca11_c036_0102_4a2d_a6ad_f03c_fed5_d3c9,
            Self::DwmCore => 0x9e9b_ba3c_2e38_40cb_99f4_9e82_8142_5164,
            Self::KernelProcess => 0x22fb_2cd6_0e7b_422b_a0c7_2fad_1fd0_e716,
            Self::Direct3D11 => 0xdb6f_6ddb_ac77_4e88_8253_819d_f9bb_f140,
        }
    }

    #[must_use]
    pub fn from_guid(guid: u128) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.guid() == guid)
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
            // The video decoding events have no keyword of their own, only their channel's. Enabling just
            // that bit leaves every keyworded Analytic event (resources, contexts, markers: what a D3D11
            // game logs) switched off inside the provider; the allow list drops the channel's others. Every
            // event of this provider is win:LogAlways, so the level filters nothing.
            Self::Direct3D11 => Subscription {
                level: LEVEL_VERBOSE,
                keywords: d3d11::LOGGING_CHANNEL,
                event_ids: &[
                    d3d11::CREATE_VIDEO_DECODER_START,
                    d3d11::CREATE_VIDEO_DECODER_STOP,
                    d3d11::DECODER_BEGIN_FRAME_START,
                ],
                rundown_keywords: None,
            },
        }
    }
}

const LEVEL_INFORMATIONAL: u8 = 4;
const LEVEL_VERBOSE: u8 = 5;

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
    /// `DXGI_PRESENT_TEST` in `Present_Start`'s `Flags`: the call shows nothing. Apps make it to ask
    /// whether their window is visible (or still fullscreen) before presenting for real.
    pub const PRESENT_TEST: u32 = 0x1;
    /// Auto HDR in `EffectsEnabledMask`. Microsoft documents neither the mask nor its bits, so this is
    /// what was recorded: 0x2 on a game's swapchains with Auto HDR on (an 8-bit one presented as scRGB, a
    /// 10-bit one as HDR10), and 0 with it off, on a game presenting HDR10 itself, and on DWM's own
    /// swapchain. Auto HDR's `CreateEffect` event has `EffectType` 1, which fits a mask of a bit per type.
    pub const EFFECT_AUTO_HDR: u32 = 0x2;
}

pub mod dwm {
    pub const CANDIDATE_ATTRIBUTES: u16 = 291;
    pub const WINDOWED_FLIP_CONSUMED: u16 = 467;
}

pub mod process {
    pub const START: u16 = 1;
    pub const STOP: u16 = 2;
}

pub mod d3d11 {
    /// `ID3D11VideoDevice::CreateVideoDecoder` start: the requested output format.
    pub const CREATE_VIDEO_DECODER_START: u16 = 1722;
    /// `ID3D11VideoDevice::CreateVideoDecoder` stop: the result and the new decoder.
    pub const CREATE_VIDEO_DECODER_STOP: u16 = 1723;
    /// `ID3D11VideoContext::DecoderBeginFrame` start: a decoder starts a frame.
    pub const DECODER_BEGIN_FRAME_START: u16 = 1784;
    pub const TASK_CREATE_VIDEO_DECODER: u16 = 911;
    pub const TASK_DECODER_BEGIN_FRAME: u16 = 942;
    /// The keyword the manifest gives every event of its `Microsoft-Windows-Direct3D11/Logging` channel.
    pub const LOGGING_CHANNEL: u64 = 0x4000_0000_0000_0000;
}

/// `win:Start`.
pub const OPCODE_START: u8 = 1;
/// `win:Stop`.
pub const OPCODE_STOP: u8 = 2;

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
    pub task: u16,
    pub opcode: u8,
    /// Process ID from the event header (the process that logged the event).
    pub pid: Pid,
    /// Thread ID from the event header.
    pub tid: u32,
    pub pointer_size: PointerSize,
    pub data: &'a [u8],
}

/// What one event yields.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decoded {
    /// A fact for the presentation state.
    Observation(Observation),
    /// A step of video decoding, which the service pairs and classifies ([`crate::video::VideoDecoders`]).
    Video(VideoEvent),
}

/// What `Microsoft-Windows-Direct3D11` says about video decoding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VideoEvent {
    /// `CreateVideoDecoder` began on thread `tid`, for a decoder that outputs `output`.
    DecoderRequested { pid: Pid, tid: u32, output: Format },
    /// That call returned on thread `tid`: the new decoder, or `None` if it failed.
    DecoderCreated { pid: Pid, tid: u32, decoder: Option<u64> },
    /// `DecoderBeginFrame`: `decoder` starts decoding a frame.
    FrameStarted { pid: Pid, decoder: u64 },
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
}

/// Decodes one event. `Ok(None)` means the event is valid but carries nothing we track.
pub fn decode(ev: &RawEvent<'_>) -> Result<Option<Decoded>, DecodeError> {
    let mut r = Reader { data: ev.data, pos: 0, ptr: ev.pointer_size.bytes() };
    let observed = |o: Result<Option<Observation>, Problem>| o.map(|o| o.map(Decoded::Observation));
    let decoded = match ev.provider {
        Provider::Dxgi => observed(decode_dxgi(ev, &mut r)),
        Provider::DwmCore => observed(decode_dwm(ev.id, ev.version, &mut r)),
        Provider::KernelProcess => observed(decode_process(ev.id, &mut r)),
        Provider::Direct3D11 => decode_d3d11(ev, &mut r).map(|v| v.map(Decoded::Video)),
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
        dxgi::PRESENT_START => {
            let ptr = r.ptr()?;
            // Version 0 has Flags right after the pointer (then SyncInterval, DirtyRects, ScrollRects).
            // Another version may have moved it, so such a present counts, as every present used to.
            if ev.version == 0 && r.u32()? & dxgi::PRESENT_TEST != 0 {
                return Ok(None);
            }
            Observation::Presented { key: key(ptr) }
        }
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
            // NewFlags, NewRedirected and NewLogicalSurfaceHandle; NewBackbufferHandles and NewFenceHandle;
            // NewActualbufferCount and NewWinFlipProxyBufferCount.
            let auto_hdr = effects(r, 4 + 4 + 8, buffers + 1, 1 + 1);
            Observation::BuffersResized { key: key(ptr), format, width, height, auto_hdr }
        }
        _ => return Ok(None),
    }))
}

/// `SwapChain` start/stop/`DC_Start` share one template. Everything but `EffectsEnabledMask` precedes the
/// second and third pointer arrays, and the events of a Windows build that ends them before that field
/// decode without it.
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
    r.skip(4 + 4)?; // Windowed, SwapEffect
    let flags = r.u32()?;
    let hwnd = (hwnd != 0).then_some(Hwnd::from_raw(hwnd));
    // Redirected, LogicalSurfaceHandle and BindId; BackbufferHandles, BackbufferEventHandles and
    // FenceHandle; ActualBufferCount, ActualSwapEffect and WinFlipProxyBufferCount.
    let auto_hdr = effects(r, 4 + 8 + 8, 2 * buffers + 1, 1 + 4 + 1) == Some(true);
    Ok((ptr, SwapChainDesc { hwnd, format, width, height, flags, auto_hdr }))
}

/// Whether `EffectsEnabledMask` has Auto HDR, read from where the swapchain and resize templates stop
/// differing in what they hold: `lead` bytes, `handles` pointers (the handle arrays and the fence handle),
/// the fence value, `counts` bytes of buffer counts and swap effect, then seven 32-bit fields
/// (`HybridPresentMode`, `ScanoutEligible`, `CrossAdapterTierSupport`, `CASOFallbackReason` and the proxy
/// width, height and format) and the mask. `None` if the payload ends before the mask does.
///
/// The mask is there from Windows 11 24H2 on. Every event here is version 0 in every build, so only a
/// payload's length tells the layouts apart, and that is enough: in the `dxgi.dll` of 150 builds from
/// Windows 10 1507 to Windows 11 26H1 the swapchain template only ever grew at its end, and so did the
/// resize template from Windows 10 1607 on. A payload long enough to hold the mask holds it here. (The
/// resize of Windows 10 1507 and 1511 had one more array of handles, so a long one of theirs would be
/// misread. autogamma needs Windows 11.)
fn effects(r: &mut Reader<'_>, lead: usize, handles: usize, counts: usize) -> Option<bool> {
    r.skip(lead).ok()?;
    r.skip_ptrs(handles).ok()?;
    r.skip(8 + counts + 7 * 4).ok()?;
    Some(r.u32().ok()? & dxgi::EFFECT_AUTO_HDR != 0)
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
    let format = Format(r.u32()?); // PixelFormat
    r.skip(4 + 12 * 4 + 2 * 4)?; // Flags, src/dst/clip rects, Rotation, Blend
    Ok(Observation::DwmSurface { surface, format, color_space: ColorSpace(r.u32()?) })
}

fn windowed_flip_consumed_v0(r: &mut Reader<'_>) -> Result<Observation, Problem> {
    let hwnd = Hwnd::from_raw(r.u64()?);
    r.skip(8 + 8 + 4 + 4 + 4)?; // adapter LUIDs, VidPn source/target, uniqueId
    Ok(Observation::DwmWindowFlip { hwnd, surface: SurfaceLuid(r.u64()?) })
}

fn decode_process(id: u16, r: &mut Reader<'_>) -> Result<Option<Observation>, Problem> {
    Ok(Some(match id {
        process::START => Observation::ProcessStarted { pid: Pid(r.u32()?) },
        process::STOP => Observation::ProcessExited { pid: Pid(r.u32()?) },
        _ => return Ok(None),
    }))
}

type VideoDecoder = fn(&RawEvent<'_>, &mut Reader<'_>) -> Result<VideoEvent, Problem>;

/// The `(event id, version, task, opcode)` descriptors whose manifest template matches what their decoder
/// reads, up to the last field it uses. A decoder output format decides whether a browser page counts as
/// HDR video, so one of these ids under any other descriptor (a build that renumbered them) is skipped
/// rather than read at offsets that may mean something else.
///
/// The manifests of Windows 10 1507 to 22H2, Windows 11 21H2 to 24H2, Server 2016 to 2025 and build
/// 26300 all have exactly these descriptors and templates, in the Logging channel.
const D3D11_LAYOUTS: [(u16, u8, u16, u8, VideoDecoder); 3] = [
    (
        d3d11::CREATE_VIDEO_DECODER_START,
        0,
        d3d11::TASK_CREATE_VIDEO_DECODER,
        OPCODE_START,
        create_video_decoder_start_v0,
    ),
    (
        d3d11::CREATE_VIDEO_DECODER_STOP,
        0,
        d3d11::TASK_CREATE_VIDEO_DECODER,
        OPCODE_STOP,
        create_video_decoder_stop_v0,
    ),
    (
        d3d11::DECODER_BEGIN_FRAME_START,
        0,
        d3d11::TASK_DECODER_BEGIN_FRAME,
        OPCODE_START,
        decoder_begin_frame_start_v0,
    ),
];

fn decode_d3d11(ev: &RawEvent<'_>, r: &mut Reader<'_>) -> Result<Option<VideoEvent>, Problem> {
    let descriptor = (ev.id, ev.version, ev.task, ev.opcode);
    match D3D11_LAYOUTS.iter().find(|&&(i, v, t, o, _)| (i, v, t, o) == descriptor) {
        Some((.., decoder)) => decoder(ev, r).map(Some),
        None if D3D11_LAYOUTS.iter().any(|&(i, ..)| i == ev.id) => Err(Problem::UnknownLayout),
        None => Ok(None),
    }
}

fn create_video_decoder_start_v0(ev: &RawEvent<'_>, r: &mut Reader<'_>) -> Result<VideoEvent, Problem> {
    r.skip_ptrs(1)?; // pThis
    r.skip(16 + 4 + 4)?; // decoder profile GUID, SampleWidth, SampleHeight
    let output = Format(r.u32()?); // OutputFormat
    Ok(VideoEvent::DecoderRequested { pid: ev.pid, tid: ev.tid, output })
}

fn create_video_decoder_stop_v0(ev: &RawEvent<'_>, r: &mut Reader<'_>) -> Result<VideoEvent, Problem> {
    let hresult = r.u32()?; // m_Ret
    let decoder = r.ptr()?; // ppDecoder: the decoder it made
    let created = hresult & 0x8000_0000 == 0 && decoder != 0;
    Ok(VideoEvent::DecoderCreated { pid: ev.pid, tid: ev.tid, decoder: created.then_some(decoder) })
}

fn decoder_begin_frame_start_v0(ev: &RawEvent<'_>, r: &mut Reader<'_>) -> Result<VideoEvent, Problem> {
    r.skip_ptrs(1)?; // pThis: the video context
    Ok(VideoEvent::FrameStarted { pid: ev.pid, decoder: r.ptr()? })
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// An event from a 64-bit process, with no task or opcode (as DXGI, DWM and Kernel-Process log).
    fn event(provider: Provider, id: u16, version: u8, data: &[u8]) -> RawEvent<'_> {
        RawEvent {
            provider,
            id,
            version,
            task: 0,
            opcode: 0,
            pid: Pid(1),
            tid: 1,
            pointer_size: PointerSize::Eight,
            data,
        }
    }

    fn run(provider: Provider, id: u16, version: u8, pid: u32, data: &[u8]) -> Option<Observation> {
        match decode(&RawEvent { pid: Pid(pid), ..event(provider, id, version, data) }).expect("decodes") {
            Some(Decoded::Observation(o)) => Some(o),
            Some(other) => panic!("not an observation: {other:?}"),
            None => None,
        }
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

    /// `Present_Start` version 0 from a process with `width` pointers: swapchain 0xA, `flags`, and
    /// zero `SyncInterval`, `DirtyRects` and `ScrollRects`.
    fn present_start(width: PointerSize, flags: u32) -> Vec<u8> {
        let mut data = Vec::new();
        push_ptr(&mut data, width, 0xA);
        data.extend_from_slice(&flags.to_le_bytes());
        data.extend([0; 12]);
        data
    }

    fn decode_present(width: PointerSize, version: u8, data: &[u8]) -> Result<Option<Decoded>, Problem> {
        let ev =
            RawEvent { pointer_size: width, ..event(Provider::Dxgi, dxgi::PRESENT_START, version, data) };
        decode(&ev).map_err(|e| e.problem)
    }

    #[test]
    fn a_test_present_is_not_a_present() {
        for width in [PointerSize::Four, PointerSize::Eight] {
            let probe = present_start(width, dxgi::PRESENT_TEST);
            assert_eq!(decode_present(width, 0, &probe), Ok(None), "{width:?}");
            // DXGI_PRESENT_DO_NOT_WAIT | DXGI_PRESENT_ALLOW_TEARING: a frame all the same.
            let frame = present_start(width, 0x8 | 0x200);
            let presented = Decoded::Observation(Observation::Presented { key: SwapChainKey::new(1, 0xA) });
            assert_eq!(decode_present(width, 0, &frame), Ok(Some(presented)), "{width:?}");
        }
    }

    #[test]
    fn present_flags_are_read_only_where_their_place_is_known() {
        // Another version may have moved Flags: its presents count, whatever follows the pointer.
        let probe = present_start(PointerSize::Eight, dxgi::PRESENT_TEST);
        assert!(matches!(decode_present(PointerSize::Eight, 1, &probe), Ok(Some(_))));
        // Version 0 cut short before Flags.
        assert_eq!(
            decode_present(PointerSize::Eight, 0, &probe[..10]),
            Err(Problem::Short { len: 10, needed: 12 })
        );
    }

    // Whole payloads recorded on Windows 11 26300: one game started with Auto HDR on and with it off, and
    // another that presents HDR10 itself, started with Auto HDR on in Windows.

    /// Auto HDR on, the game's first swapchain: 2x2, 8-bit, converted to FP16 (`ProxyFormat` 10).
    const START_AUTO_HDR_EIGHT_BIT: &str = concat!(
        "A08A33A60C020000A06ABAB00C02000080EAD4B00C02000000000000000000000202C8B934A60C02000058B937A6",
        "0C02000000000000000000000000000000000000020000000200000000000000000000001C000000000000000000",
        "0000010000000000000020000000BA0856000000000001000000000000000000000001000000D40B000000000000",
        "0100000000000000B00B000000000000B40B00000000000000000000000000000000000000000000AC0B00000000",
        "000000000000000000000204000000020000000000000000000000000000000002000000020000000A0000000200",
        "00000100000001000000000000000001",
    );
    /// Auto HDR on, the swapchain the game plays in: 3440x1440, 10-bit, presented as HDR10.
    const START_AUTO_HDR_TEN_BIT: &str = concat!(
        "C01A55D80C0200006037BDB00C020000E0A21EA60C02000000000000000000000202C8943CD30C020000D8AC3CD3",
        "0C02000000000000000000000000000000000000700D0000A0050000000000000000000018000000000000000000",
        "0000010000000000000030000000A40765000000000001000000040000004208000001000000B411000000000000",
        "0100000000000000FC13000000000000281100000000000000000000000000000000000000000000F81300000000",
        "0000000000000000000002040000000200000000000000000000000000000000700D0000A0050000180000000200",
        "00000100000001000000000000000001",
    );
    /// The same swapchain of the same game with Auto HDR off.
    const START_AUTO_HDR_OFF: &str = concat!(
        "30006C83B5010000803F8849B5010000707FCB4DB501000000000000000000000202B8A69483B501000048AE9483",
        "B501000000000000000000000000000000000000700D0000A0050000000000000000000018000000000000000000",
        "00000100000000000000300000008A0719000000000001000000040000004208000001000000D411000000000000",
        "01000000000000000C12000000000000A81100000000000000000000000000000000000000000000981100000000",
        "00000000000000000000020400000000000000000000000000000000000000000000000000000000000000000000",
        "00000100000001000000000000000001",
    );
    /// A game that presents HDR10 itself, with Auto HDR on in Windows: 1280x720, 10-bit, six buffers.
    const START_NATIVE_HDR: &str = concat!(
        "2002CE5E1A00000050C7299800000000A035454D00000000000000000000000006068830AF6903000000782EAF69",
        "030000006837AF69030000009816E25E1A000000881FE25E1A000000D81EE25E1A00000000000000000000000000",
        "00000000000000050000D00200000000000000000000180000000000000000000000010000000000000020000000",
        "060913000000000001000000040000004008000001000000A81C0000000000000100000000000000801C00000000",
        "0000841C000000000000881C0000000000008C1C000000000000901C000000000000941C00000000000000000000",
        "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000007C1C",
        "00000000000000000000000000000604000000000000000000000000000000000000000000000000000000000000",
        "0000000000000100000001000000000000000001",
    );
    /// The resize that followed [`START_AUTO_HDR_TEN_BIT`].
    const RESIZE_AUTO_HDR: &str = concat!(
        "C01A55D80C020000000000000202F8C63CD30C020000B8C93CD30C02000000000000000000000000000000000000",
        "700D0000A0050000180000004208000001000000B411000000000000FC13000000000000F8130000000000002811",
        "0000000000000000000000000000020200000000000000000000000000000000700D0000A0050000180000000200",
        "0000",
    );
    /// The resize that followed [`START_AUTO_HDR_OFF`].
    const RESIZE_AUTO_HDR_OFF: &str = concat!(
        "30006C83B5010000000000000202C8A89483B501000078B49483B501000000000000000000000000000000000000",
        "700D0000A0050000180000004208000001000000D411000000000000B814000000000000BC14000000000000B414",
        "00000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000",
        "0000",
    );
    /// The resize to 3440x1440 that followed [`START_NATIVE_HDR`].
    const RESIZE_NATIVE_HDR: &str = concat!(
        "2002CE5E1A000000000000000606C8DE8FB70000000018000F5F1A00000088F80E5F1A00000098FA0E5F1A000000",
        "E8040F5F1A00000078010F5F1A00000000000000000000000000000000000000700D0000A0050000180000004008",
        "000001000000A81C000000000000841E000000000000881E0000000000008C1E000000000000901E000000000000",
        "941E000000000000981E000000000000801E00000000000000000000000000000600000000000000000000000000",
        "0000000000000000000000000000000000000000",
    );

    fn started(payload: &str, id: u16) -> SwapChainDesc {
        match run(Provider::Dxgi, id, 0, 1, &hex(payload)) {
            Some(Observation::SwapChainCreated { desc, .. }) => desc,
            other => panic!("not a swapchain: {other:?}"),
        }
    }

    fn resized(payload: &[u8]) -> (Format, Option<bool>) {
        match run(Provider::Dxgi, dxgi::RESIZE_BUFFERS_STOP, 0, 1, payload) {
            Some(Observation::BuffersResized { format, auto_hdr, .. }) => (format, auto_hdr),
            other => panic!("not a resize: {other:?}"),
        }
    }

    #[test]
    fn a_swapchain_start_says_whether_auto_hdr_is_attached() {
        let (eight, ten) = (Format::R8G8B8A8_UNORM, Format::R10G10B10A2_UNORM);
        for (payload, size, format, flags, auto_hdr) in [
            (START_AUTO_HDR_EIGHT_BIT, (2, 2), eight, 0, true),
            (START_AUTO_HDR_TEN_BIT, (3440, 1440), ten, 0x842, true),
            (START_AUTO_HDR_OFF, (3440, 1440), ten, 0x842, false),
            (START_NATIVE_HDR, (1280, 720), ten, 0x840, false),
        ] {
            // The rundown of a swapchain made before the session has the same template.
            for id in [dxgi::SWAPCHAIN_START, dxgi::SWAPCHAIN_DC_START] {
                let desc = started(payload, id);
                assert_eq!(((desc.width, desc.height), desc.format, desc.flags), (size, format, flags));
                assert_eq!(desc.auto_hdr, auto_hdr, "{size:?} {format}");
            }
        }
    }

    #[test]
    fn a_resize_says_whether_auto_hdr_is_attached() {
        for (payload, auto_hdr) in
            [(RESIZE_AUTO_HDR, true), (RESIZE_AUTO_HDR_OFF, false), (RESIZE_NATIVE_HDR, false)]
        {
            assert_eq!(resized(&hex(payload)), (Format::R10G10B10A2_UNORM, Some(auto_hdr)));
        }
    }

    #[test]
    fn an_event_that_ends_before_the_effects_mask_decodes_without_it() {
        // Wherever a shorter template may end between the last field read before and the mask's last byte.
        let start = hex(START_AUTO_HDR_TEN_BIT);
        let whole = started(START_AUTO_HDR_TEN_BIT, dxgi::SWAPCHAIN_START);
        for len in 126..232 {
            let ev = event(Provider::Dxgi, dxgi::SWAPCHAIN_START, 0, &start[..len]);
            let Ok(Some(Decoded::Observation(Observation::SwapChainCreated { desc, .. }))) = decode(&ev)
            else {
                panic!("{len} bytes do not decode")
            };
            assert_eq!(desc, SwapChainDesc { auto_hdr: false, ..whole }, "{len} bytes");
        }
        assert!(started(&START_AUTO_HDR_TEN_BIT[..2 * 232], dxgi::SWAPCHAIN_START).auto_hdr);

        let resize = hex(RESIZE_AUTO_HDR);
        for len in 58..140 {
            assert_eq!(resized(&resize[..len]), (Format::R10G10B10A2_UNORM, None), "{len} bytes");
        }
    }

    fn push_u32s(d: &mut Vec<u8>, values: &[u32]) {
        for v in values {
            d.extend(v.to_le_bytes());
        }
    }

    /// A swapchain start as the manifest template lays it out, from a process with `width` pointers.
    fn swapchain_start(width: PointerSize, buffers: u8, effects: u32) -> Vec<u8> {
        let mut d = Vec::new();
        let ptrs = |d: &mut Vec<u8>, count: u8| (0..count).for_each(|_| push_ptr(d, width, 0xA));
        let u32s = push_u32s;
        ptrs(&mut d, 4); // swapchain, factory, device, output
        d.extend([buffers, buffers]); // UserBackbufferCount, BackbufferCount
        ptrs(&mut d, buffers + 2); // ppBackBuffers, pPrimary, pProxyPrimary
        u32s(&mut d, &[1920, 1080, 0, 0, 24, 0, 0, 1, 0, 0x20]); // Width to Usage
        ptrs(&mut d, 1); // OutputWindow
        u32s(&mut d, &[1, 4, 0x800, 1]); // Windowed, SwapEffect, Flags, Redirected
        d.extend([0; 16]); // LogicalSurfaceHandle, BindId
        ptrs(&mut d, 2 * buffers + 1); // BackbufferHandles, BackbufferEventHandles, FenceHandle
        d.extend([0; 8]); // FenceValue
        d.push(buffers); // ActualBufferCount
        u32s(&mut d, &[4]); // ActualSwapEffect
        d.push(buffers); // WinFlipProxyBufferCount
        u32s(&mut d, &[0, 0, 0, 0, 1920, 1080, 24, effects, 1]); // HybridPresentMode to the upgrade reason
        d
    }

    /// A `ResizeBuffers` stop as the manifest template lays it out, from a process with `width` pointers.
    fn resize_buffers(width: PointerSize, buffers: u8, effects: u32) -> Vec<u8> {
        let mut d = Vec::new();
        let ptrs = |d: &mut Vec<u8>, count: u8| (0..count).for_each(|_| push_ptr(d, width, 0xA));
        ptrs(&mut d, 1); // swapchain
        push_u32s(&mut d, &[0]); // HResult
        d.extend([buffers, buffers]); // NewUserBackbufferCount, NewBackbufferCount
        ptrs(&mut d, buffers + 2); // ppNewBackBuffers, pNewPrimary, pNewProxyPrimary
        push_u32s(&mut d, &[1920, 1080, 24, 0x800, 1]); // NewWidth to NewRedirected
        d.extend([0; 8]); // NewLogicalSurfaceHandle
        ptrs(&mut d, buffers + 1); // NewBackbufferHandles, NewFenceHandle
        d.extend([0; 8]); // NewFenceValue
        d.extend([buffers, buffers]); // NewActualbufferCount, NewWinFlipProxyBufferCount
        push_u32s(&mut d, &[0, 0, 0, 0, 1920, 1080, 24, effects]); // four more, the proxy's size and format
        d
    }

    #[test]
    fn the_effects_mask_is_found_whatever_the_pointer_width_and_buffer_count() {
        let ten_bit = Format::R10G10B10A2_UNORM;
        for width in [PointerSize::Four, PointerSize::Eight] {
            let decoded = |id, data: &[u8]| match decode(&RawEvent {
                pointer_size: width,
                ..event(Provider::Dxgi, id, 0, data)
            }) {
                Ok(Some(Decoded::Observation(observation))) => observation,
                _ => panic!("does not decode"),
            };
            for buffers in 1..=8 {
                // Only bit 1 says Auto HDR. The other bits are other effects.
                for (effects, auto_hdr) in [(0x2, true), (0x3, true), (0x0, false), (0x5, false)] {
                    let what = format!("{width:?}, {buffers} buffers, mask {effects:#x}");
                    let start = swapchain_start(width, buffers, effects);
                    let Observation::SwapChainCreated { desc, .. } = decoded(dxgi::SWAPCHAIN_START, &start)
                    else {
                        panic!("not a start")
                    };
                    assert_eq!(
                        (desc.format, desc.flags, desc.auto_hdr),
                        (ten_bit, 0x800, auto_hdr),
                        "{what}"
                    );

                    let resize = resize_buffers(width, buffers, effects);
                    let Observation::BuffersResized { format, auto_hdr: resized, .. } =
                        decoded(dxgi::RESIZE_BUFFERS_STOP, &resize)
                    else {
                        panic!("not a resize")
                    };
                    assert_eq!((format, resized), (ten_bit, Some(auto_hdr)), "resize, {what}");
                }
            }
        }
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
                auto_hdr: None,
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
            pid: Pid(7),
            pointer_size: PointerSize::Four,
            ..event(Provider::Dxgi, dxgi::SWAPCHAIN_START, 0, &d)
        };
        let Ok(Some(Decoded::Observation(Observation::SwapChainCreated { key, desc, .. }))) = decode(&ev)
        else {
            panic!()
        };
        assert_eq!(key.ptr, 0x00AB_CDEF);
        assert_eq!(desc.hwnd, Some(Hwnd(0x0006_0606)));
        assert_eq!((desc.width, desc.format, desc.flags), (1920, Format(24), 0x800));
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
        decode(&event(provider, id, version, data)).expect_err("fails").problem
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
    fn process_start_v4_and_stop_v2() {
        let start = hex(concat!(
            "6C2E00001E160000000000000D586F510687DD01E83900003B12000000000000040000000000000003000000000000",
            "000101000000000010002000005C004400650076006900630065005C0048006100720064006400690073006B0056",
        ));
        assert_eq!(
            run(Provider::KernelProcess, process::START, 4, 14824, &start),
            Some(Observation::ProcessStarted { pid: Pid(11884) })
        );
        let stop = hex("C00100001D16000000000000C5C49F4F0687DD01");
        assert_eq!(
            run(Provider::KernelProcess, process::STOP, 2, 448, &stop),
            Some(Observation::ProcessExited { pid: Pid(448) })
        );
    }

    #[test]
    fn truncated_payload_reports_needed_length() {
        let ev = event(Provider::Dxgi, dxgi::SET_COLOR_SPACE1, 0, &[0; 10]);
        assert_eq!(decode(&ev).unwrap_err().problem, Problem::Short { len: 10, needed: 12 });
    }

    #[test]
    fn unrelated_ids_are_ignored() {
        assert_eq!(run(Provider::Dxgi, 43, 0, 1, &[]), None);
        assert_eq!(run(Provider::DwmCore, 468, 0, 1, &[]), None);
    }

    fn push_ptr(d: &mut Vec<u8>, size: PointerSize, value: u64) {
        match size {
            PointerSize::Four => d.extend_from_slice(&u32::try_from(value).unwrap().to_le_bytes()),
            PointerSize::Eight => d.extend_from_slice(&value.to_le_bytes()),
        }
    }

    /// `CreateVideoDecoder` start for the HDR video in the trace: AV1 profile 0
    /// {b8be4ccb-cf53-46ba-8d59-d6b8a6da5d2a}, 3840x2160 to `format`, then the decoder configuration and
    /// the out pointer, as the manifest template lays them out.
    fn create_decoder_start(size: PointerSize, format: u32) -> Vec<u8> {
        let mut d = Vec::new();
        push_ptr(&mut d, size, 0x0ACE_5000); // pThis
        d.extend_from_slice(&hex("CB4CBEB853CFBA468D59D6B8A6DA5D2A"));
        for v in [3840u32, 2160, format] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&[0; 3 * 16 + 12 * 4 + 2 + 2]); // encryption GUIDs, config fields
        push_ptr(&mut d, size, 0x0ACE_6000); // ppDecoder, not yet written
        d
    }

    fn create_decoder_stop(size: PointerSize, hresult: u32, decoder: u64) -> Vec<u8> {
        let mut d = hresult.to_le_bytes().to_vec();
        push_ptr(&mut d, size, decoder);
        d
    }

    fn begin_frame(size: PointerSize, decoder: u64) -> Vec<u8> {
        let mut d = Vec::new();
        for value in [0x0C0_7E47, decoder, 0x0F1E_3000] {
            push_ptr(&mut d, size, value); // pThis, pDecoder, View
        }
        d.extend_from_slice(&0u32.to_le_bytes()); // ContentKeySize
        push_ptr(&mut d, size, 0); // pContentKey
        d
    }

    /// The Direct3D 11 descriptor each event has in the manifests.
    fn descriptor(id: u16) -> (u16, u8) {
        match id {
            d3d11::CREATE_VIDEO_DECODER_START => (d3d11::TASK_CREATE_VIDEO_DECODER, OPCODE_START),
            d3d11::CREATE_VIDEO_DECODER_STOP => (d3d11::TASK_CREATE_VIDEO_DECODER, OPCODE_STOP),
            d3d11::DECODER_BEGIN_FRAME_START => (d3d11::TASK_DECODER_BEGIN_FRAME, OPCODE_START),
            _ => (0, 0),
        }
    }

    /// A Direct3D 11 event from thread 77 of process 8176, with the descriptor the manifests give `id`.
    fn d3d11_event(id: u16, size: PointerSize, data: &[u8]) -> RawEvent<'_> {
        let (task, opcode) = descriptor(id);
        RawEvent {
            task,
            opcode,
            pid: Pid(8176),
            tid: 77,
            pointer_size: size,
            ..event(Provider::Direct3D11, id, 0, data)
        }
    }

    fn video(ev: &RawEvent<'_>) -> VideoEvent {
        match decode(ev) {
            Ok(Some(Decoded::Video(v))) => v,
            other => panic!("not a video event: {other:?}"),
        }
    }

    #[test]
    fn d3d11_create_video_decoder_start_gives_the_output_format() {
        for size in [PointerSize::Eight, PointerSize::Four] {
            let data = create_decoder_start(size, 104);
            assert_eq!(
                video(&d3d11_event(d3d11::CREATE_VIDEO_DECODER_START, size, &data)),
                VideoEvent::DecoderRequested { pid: Pid(8176), tid: 77, output: Format::P010 },
                "{size:?}"
            );
        }
    }

    #[test]
    fn d3d11_create_video_decoder_stop_gives_the_decoder_only_on_success() {
        for size in [PointerSize::Eight, PointerSize::Four] {
            let created = |hresult, decoder| {
                let data = create_decoder_stop(size, hresult, decoder);
                match video(&d3d11_event(d3d11::CREATE_VIDEO_DECODER_STOP, size, &data)) {
                    VideoEvent::DecoderCreated { pid: Pid(8176), tid: 77, decoder } => decoder,
                    other => panic!("{other:?}"),
                }
            };
            assert_eq!(created(0, 0x0DEC_0DE0), Some(0x0DEC_0DE0), "{size:?}");
            assert_eq!(created(0x8007_0057, 0x0DEC_0DE0), None, "E_INVALIDARG, {size:?}");
            assert_eq!(created(1, 0), None, "S_FALSE: parameters checked, nothing made, {size:?}");
        }
    }

    #[test]
    fn d3d11_decoder_begin_frame_gives_the_decoder() {
        for size in [PointerSize::Eight, PointerSize::Four] {
            let data = begin_frame(size, 0x0DEC_0DE0);
            assert_eq!(
                video(&d3d11_event(d3d11::DECODER_BEGIN_FRAME_START, size, &data)),
                VideoEvent::FrameStarted { pid: Pid(8176), decoder: 0x0DEC_0DE0 },
                "{size:?}"
            );
        }
    }

    #[test]
    fn d3d11_short_payloads_report_needed_length() {
        let start = create_decoder_start(PointerSize::Eight, 104);
        let stop = create_decoder_stop(PointerSize::Eight, 0, 1);
        let frame = begin_frame(PointerSize::Eight, 1);
        for (id, data, needed) in [
            (d3d11::CREATE_VIDEO_DECODER_START, &start[..35], 36),
            (d3d11::CREATE_VIDEO_DECODER_STOP, &stop[..11], 12),
            (d3d11::DECODER_BEGIN_FRAME_START, &frame[..15], 16),
        ] {
            let error = decode(&d3d11_event(id, PointerSize::Eight, data)).expect_err("short");
            assert_eq!(error.problem, Problem::Short { len: needed - 1, needed }, "event {id}");
        }
    }

    #[test]
    fn d3d11_events_under_another_descriptor_are_skipped() {
        let start = create_decoder_start(PointerSize::Eight, 104);
        let stop = create_decoder_stop(PointerSize::Eight, 0, 1);
        let frame = begin_frame(PointerSize::Eight, 1);
        for (id, data) in [
            (d3d11::CREATE_VIDEO_DECODER_START, &start),
            (d3d11::CREATE_VIDEO_DECODER_STOP, &stop),
            (d3d11::DECODER_BEGIN_FRAME_START, &frame),
        ] {
            let good = d3d11_event(id, PointerSize::Eight, data);
            for (what, ev) in [
                ("version 1", RawEvent { version: 1, ..good }),
                ("another task", RawEvent { task: good.task + 1, ..good }),
                ("another opcode", RawEvent { opcode: OPCODE_STOP + OPCODE_START - good.opcode, ..good }),
            ] {
                let error = decode(&ev).expect_err(what);
                assert_eq!(error.problem, Problem::UnknownLayout, "event {id}, {what}");
            }
        }
    }

    #[test]
    fn other_d3d11_events_are_ignored() {
        // DecoderBeginFrame stop, should the allow list ever let it through.
        let ev = RawEvent {
            task: d3d11::TASK_DECODER_BEGIN_FRAME,
            opcode: OPCODE_STOP,
            ..event(Provider::Direct3D11, 1785, 0, &[0; 4])
        };
        assert_eq!(decode(&ev), Ok(None));
    }

    #[test]
    fn provider_guids_round_trip() {
        for p in Provider::ALL {
            assert_eq!(Provider::from_guid(p.guid()), Some(p));
        }
    }
}
