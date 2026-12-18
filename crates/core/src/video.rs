//! Telling a browser's HDR video from its wide-gamut pages, by the video its compositor decodes.
//!
//! Chromium composites a page in FP16 scRGB whenever it holds wide-gamut or HDR content, so DXGI alone
//! cannot tell a Display P3 photo from HDR video. What differs is decoding: HDR video is decoded through
//! `ID3D11VideoDecoder` into a 10-bit or deeper format (P010 for HDR AV1 and VP9), SDR video into an 8-bit
//! one (NV12), and a photo not at all. Decoding starts about a second before Chromium switches the page.
//!
//! - The service pairs each `CreateVideoDecoder` call with its result to learn every decoder's output
//!   format, classifies decoded frames by it, and reports each process's decoding at most every
//!   [`REPORT_INTERVAL`] per [`VideoDepth`] ([`VideoDecoders`]).
//! - The tray turns the reports into "this process shows possible-HDR video" ([`VideoActivity`]). That
//!   starts with a possible-HDR frame and lasts while the process keeps an HDR page swapchain, through
//!   pauses and the page being recreated for fullscreen or a resize.
//!
//! Unknown counts as possible HDR: a decoder created before the service watched, an output format that
//! is not known to be 8-bit. Mistaking a wide-gamut page for HDR video only leaves it uncorrected; the
//! reverse would darken real HDR video.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::decode::VideoEvent;
use crate::observation::Observation;
use crate::state::SwapChain;
use crate::{Format, MonoTime, Pid, PresentationState, Stamped};

/// The bit depth class of decoded video.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum VideoDepth {
    /// Decoded into an 8-bit format: SDR video.
    EightBit,
    /// Decoded into a deeper format, or by a decoder whose output is unknown: may be HDR video.
    PossiblyHdr,
}

impl VideoDepth {
    /// The class of a decoder's `DXGI_FORMAT` output. Only formats known to be 8 bits per component are
    /// SDR.
    #[must_use]
    pub const fn of(output: Format) -> Self {
        match output.0 {
            // AYUV, NV12, 420_OPAQUE, YUY2, NV11, AI44, IA44, P8, A8P8, P208, V208, V408.
            100 | 103 | 106 | 107 | 110..=114 | 130..=132 => Self::EightBit,
            // Y410, Y416, P010, P016, Y210, Y216, and anything else.
            _ => Self::PossiblyHdr,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::EightBit => "8-bit",
            Self::PossiblyHdr => "possible HDR",
        }
    }
}

/// The service → client report that a process decoded video, sent at most every [`REPORT_INTERVAL`]
/// per process and depth while it lasts.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct VideoDecoded {
    /// When the reported frame started decoding.
    pub time: MonoTime,
    /// The process that decoded it (from the event header).
    pub pid: Pid,
    pub depth: VideoDepth,
}

/// How often a process decoding video is reported, per depth. Video decodes a frame every 17 to 42 ms,
/// and the largest gap measured while playing was 133 ms.
pub const REPORT_INTERVAL: Duration = Duration::from_millis(500);
/// A `CreateVideoDecoder` start whose stop has not come within this long is forgotten.
const REQUEST_MAX_AGE: Duration = Duration::from_secs(10);
/// A decoder that has not decoded for this long is forgotten (Direct3D 11 does not log its release);
/// should it decode again, it counts as possible HDR.
const DECODER_MAX_IDLE: Duration = Duration::from_hours(1);

/// The service's half: learns each decoder's output format and turns frames into thinned reports.
#[derive(Clone, Debug, Default)]
pub struct VideoDecoders {
    /// `CreateVideoDecoder` calls in flight: the output format asked for, by process and thread.
    requested: HashMap<(Pid, u32), (Format, MonoTime)>,
    /// The output format of each decoder whose creation was seen, and when it was created or last used.
    decoders: HashMap<(Pid, u64), (Format, MonoTime)>,
    /// When each process was last reported decoding each depth.
    reported: HashMap<(Pid, VideoDepth), MonoTime>,
}

impl VideoDecoders {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one event logged at `t`. Returns a report to send, if one is due.
    pub fn apply(&mut self, event: VideoEvent, t: MonoTime) -> Option<VideoDecoded> {
        match event {
            VideoEvent::DecoderRequested { pid, tid, output } => {
                self.requested.insert((pid, tid), (output, t));
                None
            }
            // The stop comes on the thread that logged the start, about 2 ms later.
            VideoEvent::DecoderCreated { pid, tid, decoder } => {
                let requested = self.requested.remove(&(pid, tid));
                match (decoder, requested) {
                    (Some(decoder), Some((output, _))) => {
                        self.decoders.insert((pid, decoder), (output, t));
                    }
                    // Its request was missed: whatever an earlier decoder at this address said is stale.
                    (Some(decoder), None) => {
                        self.decoders.remove(&(pid, decoder));
                    }
                    (None, _) => {}
                }
                None
            }
            VideoEvent::FrameStarted { pid, decoder } => {
                let depth = match self.decoders.get_mut(&(pid, decoder)) {
                    Some((output, used)) => {
                        *used = t;
                        VideoDepth::of(*output)
                    }
                    None => VideoDepth::PossiblyHdr,
                };
                let last = self.reported.get(&(pid, depth));
                if last.is_some_and(|&last| t.saturating_since(last) < REPORT_INTERVAL) {
                    return None;
                }
                self.reported.insert((pid, depth), t);
                Some(VideoDecoded { time: t, pid, depth })
            }
        }
    }

    /// Forgets what `pid` did before `t`: it exited, or a new process started under its ID.
    pub fn forget_process(&mut self, pid: Pid, t: MonoTime) {
        self.requested.retain(|&(p, _), &mut (_, at)| p != pid || at >= t);
        self.decoders.retain(|&(p, _), &mut (_, at)| p != pid || at >= t);
        self.reported.retain(|&(p, _), at| p != pid || *at >= t);
    }

    /// Bounds memory: forgets unanswered requests, idle decoders and old report times.
    pub fn prune(&mut self, now: MonoTime) {
        self.requested.retain(|_, &mut (_, at)| now.saturating_since(at) <= REQUEST_MAX_AGE);
        self.decoders.retain(|_, &mut (_, used)| now.saturating_since(used) <= DECODER_MAX_IDLE);
        self.reported.retain(|_, at| now.saturating_since(*at) <= REPORT_INTERVAL);
    }

    /// How many decoders are known, for diagnostics.
    #[must_use]
    pub fn decoder_count(&self) -> usize {
        self.decoders.len()
    }
}

/// How long a possible-HDR frame keeps its process counting as showing HDR video without an HDR page:
/// decoding starts about 0.9 s before Chromium recreates the page swapchain in scRGB.
pub const FRAME_MEMORY: Duration = Duration::from_secs(2);
/// How long a process showing HDR video may go without an HDR page swapchain: Chromium recreates it to
/// enter or leave fullscreen and on a resize.
pub const PAGE_GAP: Duration = Duration::from_secs(1);
/// A process neither showing HDR video nor reported for this long is forgotten.
const REPORT_MAX_AGE: Duration = Duration::from_secs(60);

/// The tray's half: what each process decoded lately and whether it shows possible-HDR video.
///
/// A process starts showing possible-HDR video with a possible-HDR frame. It keeps showing it while it
/// has an HDR page swapchain, or has had one within [`PAGE_GAP`], or decoded a possible-HDR frame within
/// [`FRAME_MEMORY`]; the first moment none of those holds, it stops. So a paused HDR video stays HDR
/// video through fullscreen and a stalled stream, and a page that went back to SDR ends it, as does the
/// process exiting.
///
/// Fed with every observation after it is applied ([`Self::observe`]) and every report
/// ([`Self::decoded`]), in order, and told when a new snapshot replaces the state ([`Self::carry_over`]).
#[derive(Clone, Debug, Default)]
pub struct VideoActivity {
    processes: HashMap<Pid, ProcessVideo>,
}

/// One process's decoding, as reported.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ProcessVideo {
    /// When it last decoded a possible-HDR frame.
    pub possibly_hdr: Option<MonoTime>,
    /// When it last decoded an 8-bit frame.
    pub eight_bit: Option<MonoTime>,
    /// Shows possible-HDR video, unless that lapsed since the last observation (see [`Self::holds`]).
    latched: bool,
    /// When it last stopped having an HDR page swapchain; `None` while it has one.
    page_gone: Option<MonoTime>,
}

impl ProcessVideo {
    /// Whether something still keeps possible-HDR video going at `now`.
    fn holds(&self, now: MonoTime) -> bool {
        self.possibly_hdr.is_some_and(|t| now.saturating_since(t) <= FRAME_MEMORY)
            || self.page_gone.is_none_or(|t| now.saturating_since(t) <= PAGE_GAP)
    }

    /// Ends possible-HDR video if it lapsed before `t`. Nothing that keeps it going changes between
    /// observations, and each only expires, so it lapsed by `t` exactly when it does not hold at `t`.
    fn settle(&mut self, t: MonoTime) {
        if self.latched && !self.holds(t) {
            self.latched = false;
        }
    }

    /// Whether it shows possible-HDR video at `now`.
    #[must_use]
    pub fn hdr_video(&self, now: MonoTime) -> bool {
        self.latched && self.holds(now)
    }
}

impl VideoActivity {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `pid` shows possible-HDR video at `now`.
    #[must_use]
    pub fn shows_hdr_video(&self, pid: Pid, now: MonoTime) -> bool {
        self.processes.get(&pid).is_some_and(|p| p.hdr_video(now))
    }

    /// What `pid` decoded lately, if anything.
    #[must_use]
    pub fn process(&self, pid: Pid) -> Option<&ProcessVideo> {
        self.processes.get(&pid)
    }

    /// A report from the service. Returns whether `pid` just started showing possible-HDR video.
    pub fn decoded(&mut self, state: &PresentationState, report: VideoDecoded) -> bool {
        let t = report.time;
        let page_gone = (!has_hdr_page(state, report.pid)).then_some(t);
        let p = self.processes.entry(report.pid).or_insert(ProcessVideo {
            possibly_hdr: None,
            eight_bit: None,
            latched: false,
            page_gone,
        });
        let before = p.hdr_video(t);
        p.settle(t);
        match report.depth {
            VideoDepth::EightBit => p.eight_bit = p.eight_bit.max(Some(t)),
            VideoDepth::PossiblyHdr => {
                p.possibly_hdr = p.possibly_hdr.max(Some(t));
                p.latched = true;
            }
        }
        !before && p.hdr_video(t)
    }

    /// An observation, after `state` applied it.
    ///
    /// Never changes the answer at the observation's own time (a page that just went is within the gap),
    /// so needs no tick of its own: it only fixes when possible-HDR video ends.
    pub fn observe(&mut self, state: &PresentationState, stamped: &Stamped) {
        let t = stamped.time;
        let pid = match stamped.observation {
            Observation::SwapChainCreated { key, .. }
            | Observation::SwapChainDestroyed { key }
            | Observation::ColorSpaceSet { key, .. }
            | Observation::BuffersResized { key, .. }
            | Observation::Presented { key } => key.pid,
            Observation::ProcessExited { pid } => {
                self.processes.remove(&pid);
                return;
            }
            // A new process under a known ID: what the old one decoded says nothing about it. Reports can
            // race the start event, so a process reported since stays.
            Observation::ProcessStarted { pid, .. } => {
                let older = |p: &ProcessVideo| p.possibly_hdr.max(p.eight_bit).is_none_or(|last| last < t);
                if self.processes.get(&pid).is_some_and(older) {
                    self.processes.remove(&pid);
                }
                return;
            }
            Observation::DwmSurface { .. } | Observation::DwmWindowFlip { .. } => return,
        };
        let Some(p) = self.processes.get_mut(&pid) else { return };
        p.settle(t);
        if has_hdr_page(state, pid) {
            p.page_gone = None;
        } else {
            p.page_gone.get_or_insert(t);
        }
    }

    /// Bounds memory: forgets processes that neither show possible-HDR video nor were reported lately.
    pub fn prune(&mut self, now: MonoTime) {
        self.processes.retain(|_, p| {
            p.hdr_video(now)
                || p.possibly_hdr.max(p.eight_bit).is_some_and(|t| now.saturating_since(t) <= REPORT_MAX_AGE)
        });
    }

    /// `snapshot` replaces `state`: the link to the service reconnected. Reports are not part of a
    /// snapshot, so what each process decoded is kept, but only for a process that still has an HDR page
    /// it had in `state`: the same swapchain, by its key and when it was first seen, still in HDR. A
    /// paused HDR video then still counts, as it would had the link stayed up. A page that closed, left
    /// HDR or was recreated meanwhile, a process that exited, and every page after a service restart
    /// (it sees each swapchain anew) start afresh, with the next frame decoded.
    pub fn carry_over(&mut self, state: &PresentationState, snapshot: &PresentationState) {
        self.processes.retain(|&pid, _| {
            state.swapchains().any(|before| {
                before.key.pid == pid
                    && is_hdr_page(before)
                    && snapshot
                        .swapchain(before.key)
                        .is_some_and(|now| now.first_seen == before.first_seen && is_hdr_page(now))
            })
        });
    }
}

/// Whether `pid` has a page swapchain in HDR.
fn has_hdr_page(state: &PresentationState, pid: Pid) -> bool {
    state.swapchains().any(|s| s.key.pid == pid && is_hdr_page(s))
}

/// Whether `s` is a page swapchain in HDR: not a video swapchain, and native HDR by its color space or,
/// for one older than the session, its format.
fn is_hdr_page(s: &SwapChain) -> bool {
    !s.desc.is_video() && s.definitive_mode().unwrap_or_else(|| s.tentative_mode()).is_native_hdr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColorSpace, SwapChainDesc, SwapChainKey};

    const T0: MonoTime = MonoTime::from_ticks(1_000_000_000);
    const GPU: Pid = Pid(8176);
    const OTHER: Pid = Pid(9000);
    const P010: Format = Format::P010;
    const NV12: Format = Format::NV12;

    fn at(secs: f64) -> MonoTime {
        T0 + Duration::from_secs_f64(secs)
    }

    fn requested(pid: Pid, tid: u32, output: Format) -> VideoEvent {
        VideoEvent::DecoderRequested { pid, tid, output }
    }

    fn created(pid: Pid, tid: u32, decoder: Option<u64>) -> VideoEvent {
        VideoEvent::DecoderCreated { pid, tid, decoder }
    }

    fn frame(pid: Pid, decoder: u64) -> VideoEvent {
        VideoEvent::FrameStarted { pid, decoder }
    }

    /// The depth of a frame from `decoder`, when it is reported.
    fn first_report(d: &mut VideoDecoders, pid: Pid, decoder: u64, t: MonoTime) -> Option<VideoDepth> {
        d.apply(frame(pid, decoder), t).map(|r| r.depth)
    }

    #[test]
    fn eight_bit_formats_are_sdr_and_everything_else_may_be_hdr() {
        for n in [100, 103, 106, 107, 110, 111, 112, 113, 114, 130, 131, 132] {
            assert_eq!(VideoDepth::of(Format(n)), VideoDepth::EightBit, "format {n}");
        }
        for n in [0, 101, 102, 104, 105, 108, 109, 87, 10, 24, 115] {
            assert_eq!(VideoDepth::of(Format(n)), VideoDepth::PossiblyHdr, "format {n}");
        }
    }

    #[test]
    fn a_decoders_frames_take_the_depth_of_its_output() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, P010), T0);
        d.apply(created(GPU, 1, Some(0xA)), at(0.002));
        d.apply(requested(GPU, 2, NV12), at(1.0));
        d.apply(created(GPU, 2, Some(0xB)), at(1.002));
        assert_eq!(first_report(&mut d, GPU, 0xA, at(2.0)), Some(VideoDepth::PossiblyHdr));
        assert_eq!(first_report(&mut d, GPU, 0xB, at(2.0)), Some(VideoDepth::EightBit));
    }

    #[test]
    fn creations_pair_by_thread() {
        // Two decoders created at once on two threads, their stops in the other order.
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, P010), T0);
        d.apply(requested(GPU, 2, NV12), T0);
        d.apply(created(GPU, 2, Some(0xB)), at(0.002));
        d.apply(created(GPU, 1, Some(0xA)), at(0.002));
        assert_eq!(first_report(&mut d, GPU, 0xB, at(1.0)), Some(VideoDepth::EightBit));
        assert_eq!(first_report(&mut d, GPU, 0xA, at(1.0)), Some(VideoDepth::PossiblyHdr));
    }

    #[test]
    fn a_failed_creation_makes_no_decoder() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, NV12), T0);
        d.apply(created(GPU, 1, None), at(0.002));
        assert_eq!(d.decoder_count(), 0);
        // Nor does it pair the next stop on that thread with its request.
        d.apply(created(GPU, 1, Some(0xA)), at(1.0));
        assert_eq!(first_report(&mut d, GPU, 0xA, at(2.0)), Some(VideoDepth::PossiblyHdr));
    }

    #[test]
    fn a_decoder_never_seen_created_may_be_hdr() {
        // Created before the service watched: an SDR video already playing counts as possible HDR.
        let mut d = VideoDecoders::new();
        assert_eq!(first_report(&mut d, GPU, 0xA, T0), Some(VideoDepth::PossiblyHdr));
    }

    #[test]
    fn a_decoder_recreated_at_the_same_address_takes_its_new_format() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, NV12), T0);
        d.apply(created(GPU, 1, Some(0xA)), T0);
        d.apply(requested(GPU, 1, P010), at(10.0));
        d.apply(created(GPU, 1, Some(0xA)), at(10.0));
        assert_eq!(first_report(&mut d, GPU, 0xA, at(11.0)), Some(VideoDepth::PossiblyHdr));
        // Recreated again, its request missed: nothing known.
        d.apply(created(GPU, 3, Some(0xA)), at(20.0));
        assert_eq!(d.decoder_count(), 0);
    }

    #[test]
    fn frames_are_reported_twice_a_second_per_process_and_depth() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, P010), T0);
        d.apply(created(GPU, 1, Some(0xA)), T0);
        d.apply(requested(GPU, 1, NV12), T0);
        d.apply(created(GPU, 1, Some(0xB)), T0);
        let mut reports = Vec::new();
        // 62 fps of HDR video and 30 fps of SDR video for 3 s, and another process's HDR video.
        for frame_index in 0..186u32 {
            let t = at(f64::from(frame_index) / 62.0);
            reports.extend(d.apply(frame(GPU, 0xA), t));
            if frame_index % 2 == 0 {
                reports.extend(d.apply(frame(GPU, 0xB), t));
            }
            reports.extend(d.apply(frame(OTHER, 0xA), t));
        }
        let count = |pid, depth| reports.iter().filter(|r| r.pid == pid && r.depth == depth).count();
        assert_eq!(count(GPU, VideoDepth::PossiblyHdr), 6);
        assert_eq!(count(GPU, VideoDepth::EightBit), 6);
        assert_eq!(count(OTHER, VideoDepth::PossiblyHdr), 6, "unknown to us, so possible HDR");
        let gaps = reports.iter().filter(|r| r.pid == GPU && r.depth == VideoDepth::PossiblyHdr);
        let times: Vec<MonoTime> = gaps.map(|r| r.time).collect();
        assert!(times.windows(2).all(|w| w[1].saturating_since(w[0]) < Duration::from_millis(600)));
    }

    #[test]
    fn an_exited_process_is_forgotten_and_its_id_starts_afresh() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, NV12), T0);
        d.apply(created(GPU, 1, Some(0xA)), T0);
        d.apply(requested(OTHER, 1, NV12), T0);
        d.apply(created(OTHER, 1, Some(0xA)), T0);
        d.forget_process(GPU, at(5.0));
        assert_eq!(first_report(&mut d, GPU, 0xA, at(6.0)), Some(VideoDepth::PossiblyHdr));
        assert_eq!(first_report(&mut d, OTHER, 0xA, at(6.0)), Some(VideoDepth::EightBit));
    }

    #[test]
    fn prune_forgets_unanswered_requests_and_idle_decoders() {
        let mut d = VideoDecoders::new();
        d.apply(requested(GPU, 1, NV12), T0);
        d.apply(created(GPU, 1, Some(0xA)), T0);
        d.apply(requested(GPU, 2, NV12), T0);
        d.prune(at(30.0));
        assert_eq!(d.decoder_count(), 1);
        d.apply(created(GPU, 2, Some(0xB)), at(30.0));
        assert_eq!(
            first_report(&mut d, GPU, 0xB, at(31.0)),
            Some(VideoDepth::PossiblyHdr),
            "request forgotten"
        );
        // A paused SDR video's decoder is kept for an hour.
        assert_eq!(first_report(&mut d, GPU, 0xA, at(3000.0)), Some(VideoDepth::EightBit));
        d.prune(at(3000.0 + 3601.0));
        assert_eq!(d.decoder_count(), 0);
    }

    /// The tray's side: a browser GPU process and its page swapchain.
    struct Tray {
        state: PresentationState,
        video: VideoActivity,
    }

    impl Tray {
        fn new() -> Self {
            Self { state: PresentationState::new(), video: VideoActivity::new() }
        }

        fn observe(&mut self, t: MonoTime, observation: Observation) {
            let stamped = Stamped::new(t, observation);
            self.state.apply(&stamped);
            self.video.observe(&self.state, &stamped);
        }

        /// The page swapchain `ptr` created at `t`, FP16 scRGB or 8-bit SDR.
        fn page(&mut self, pid: Pid, ptr: u64, hdr: bool, t: MonoTime) {
            let format = if hdr { Format::R16G16B16A16_FLOAT } else { Format::B8G8R8A8_UNORM };
            let desc = SwapChainDesc { format, width: 3440, height: 1440, ..SwapChainDesc::UNKNOWN };
            let key = SwapChainKey { pid, ptr };
            self.observe(t, Observation::SwapChainCreated { key, desc, rundown: false });
        }

        fn destroy(&mut self, pid: Pid, ptr: u64, t: MonoTime) {
            self.observe(t, Observation::SwapChainDestroyed { key: SwapChainKey { pid, ptr } });
        }

        fn report(&mut self, pid: Pid, depth: VideoDepth, t: MonoTime) -> bool {
            self.video.decoded(&self.state, VideoDecoded { time: t, pid, depth })
        }

        /// Reports `depth` every half second over `secs`.
        fn decoding(&mut self, pid: Pid, depth: VideoDepth, secs: std::ops::Range<f64>) {
            let mut t = secs.start;
            while t < secs.end {
                self.report(pid, depth, at(t));
                t += 0.5;
            }
        }

        fn hdr_video(&self, pid: Pid, t: MonoTime) -> bool {
            self.video.shows_hdr_video(pid, t)
        }
    }

    #[test]
    fn hdr_video_starting_before_its_page_counts_from_the_first_frame() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, false, T0);
        assert!(tray.report(GPU, VideoDepth::PossiblyHdr, at(1.0)), "a change worth a tick");
        assert!(!tray.report(GPU, VideoDepth::PossiblyHdr, at(1.5)), "no change");
        assert!(tray.hdr_video(GPU, at(1.0)));
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 1.5..1.9);
        // Chromium switches the page to scRGB 0.9 s after decoding began.
        tray.page(GPU, 2, true, at(1.9));
        tray.destroy(GPU, 1, at(1.9));
        assert!(tray.hdr_video(GPU, at(1.9)));
    }

    #[test]
    fn paused_hdr_video_lasts_as_long_as_its_page() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..10.0);
        // Paused at 10 s: no more frames, for minutes.
        assert!(tray.hdr_video(GPU, at(600.0)));
        // Fullscreen recreates the page while paused: gone for 0.3 s.
        tray.destroy(GPU, 1, at(600.0));
        assert!(tray.hdr_video(GPU, at(600.2)));
        tray.page(GPU, 2, true, at(600.3));
        assert!(tray.hdr_video(GPU, at(1200.0)));
    }

    #[test]
    fn a_page_recreated_within_the_gap_keeps_it_and_a_longer_gap_ends_it() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..10.0);
        tray.destroy(GPU, 1, at(100.0));
        tray.page(GPU, 2, true, at(101.0));
        assert!(tray.hdr_video(GPU, at(101.0)), "exactly the gap");
        tray.destroy(GPU, 2, at(200.0));
        assert!(!tray.hdr_video(GPU, at(201.1)), "the page is gone");
        // The page back in scRGB after the gap: a wide-gamut page now, and it stays one.
        tray.page(GPU, 3, true, at(201.2));
        assert!(!tray.hdr_video(GPU, at(201.2)));
        assert!(!tray.hdr_video(GPU, at(300.0)));
    }

    #[test]
    fn the_page_going_back_to_sdr_ends_it() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..30.0);
        // Navigated away: the page is recreated in 8-bit and decoding stops.
        tray.page(GPU, 2, false, at(30.0));
        tray.destroy(GPU, 1, at(30.0));
        assert!(tray.hdr_video(GPU, at(31.0)), "within two seconds of the last frame");
        assert!(!tray.hdr_video(GPU, at(32.0)));
    }

    #[test]
    fn a_color_space_change_counts_as_the_page_leaving_hdr() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, false, T0);
        let key = SwapChainKey { pid: GPU, ptr: 1 };
        tray.observe(T0, Observation::ColorSpaceSet { key, color_space: ColorSpace(12) });
        tray.observe(
            T0,
            Observation::BuffersResized { key, format: Format::R10G10B10A2_UNORM, width: 0, height: 0 },
        );
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..1.0);
        assert!(tray.hdr_video(GPU, at(60.0)), "an HDR10 page counts too");
        tray.observe(at(60.0), Observation::ColorSpaceSet { key, color_space: ColorSpace(0) });
        assert!(!tray.hdr_video(GPU, at(61.1)));
    }

    #[test]
    fn eight_bit_video_on_a_wide_gamut_page_is_not_hdr_video() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        assert!(!tray.report(GPU, VideoDepth::EightBit, T0));
        tray.decoding(GPU, VideoDepth::EightBit, 0.0..10.0);
        assert!(!tray.hdr_video(GPU, at(5.0)));
        let p = tray.video.process(GPU).unwrap();
        assert_eq!((p.possibly_hdr, p.eight_bit), (None, Some(at(9.5))));
    }

    #[test]
    fn decoding_in_one_process_does_not_speak_for_another() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.page(OTHER, 1, true, T0);
        tray.decoding(OTHER, VideoDepth::PossiblyHdr, 0.0..10.0);
        assert!(tray.hdr_video(OTHER, at(5.0)));
        assert!(!tray.hdr_video(GPU, at(5.0)));
    }

    #[test]
    fn possible_hdr_frames_without_an_hdr_page_count_for_two_seconds() {
        let mut tray = Tray::new();
        tray.report(GPU, VideoDepth::PossiblyHdr, T0);
        assert!(tray.hdr_video(GPU, at(2.0)));
        assert!(!tray.hdr_video(GPU, at(2.1)));
        // A page turning HDR later is not HDR video: that lapsed.
        tray.page(GPU, 1, true, at(3.0));
        assert!(!tray.hdr_video(GPU, at(3.0)));
    }

    #[test]
    fn a_page_known_only_from_the_rundown_counts_by_its_format() {
        let mut tray = Tray::new();
        let desc = SwapChainDesc { format: Format::R16G16B16A16_FLOAT, ..SwapChainDesc::UNKNOWN };
        let key = SwapChainKey { pid: GPU, ptr: 1 };
        tray.observe(T0, Observation::SwapChainCreated { key, desc, rundown: true });
        tray.report(GPU, VideoDepth::PossiblyHdr, T0);
        assert!(tray.hdr_video(GPU, at(60.0)));
    }

    #[test]
    fn a_video_swapchain_is_not_a_page() {
        let mut tray = Tray::new();
        let desc = SwapChainDesc {
            format: Format::R10G10B10A2_UNORM,
            flags: SwapChainDesc::FULLSCREEN_VIDEO,
            ..SwapChainDesc::UNKNOWN
        };
        let key = SwapChainKey { pid: GPU, ptr: 1 };
        tray.observe(T0, Observation::SwapChainCreated { key, desc, rundown: false });
        tray.observe(T0, Observation::ColorSpaceSet { key, color_space: ColorSpace(12) });
        tray.report(GPU, VideoDepth::PossiblyHdr, T0);
        assert!(!tray.hdr_video(GPU, at(10.0)));
    }

    #[test]
    fn exit_ends_it_and_a_recycled_id_starts_afresh() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..1.0);
        tray.observe(at(5.0), Observation::ProcessExited { pid: GPU });
        assert!(tray.video.process(GPU).is_none());

        tray.page(OTHER, 1, true, T0);
        tray.decoding(OTHER, VideoDepth::PossiblyHdr, 0.0..1.0);
        // A report from the new process can arrive before its start event: it stays.
        tray.report(OTHER, VideoDepth::PossiblyHdr, at(10.1));
        tray.observe(at(10.0), Observation::ProcessStarted { pid: OTHER, parent: Pid(4) });
        assert!(tray.video.process(OTHER).is_some());
        tray.observe(at(20.0), Observation::ProcessStarted { pid: OTHER, parent: Pid(4) });
        assert!(tray.video.process(OTHER).is_none());
    }

    #[test]
    fn prune_keeps_what_still_shows_hdr_video() {
        let mut tray = Tray::new();
        tray.page(GPU, 1, true, T0);
        tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..1.0);
        tray.decoding(OTHER, VideoDepth::EightBit, 0.0..1.0);
        tray.video.prune(at(30.0));
        assert!(tray.video.process(OTHER).is_some(), "reported within the minute");
        tray.video.prune(at(120.0));
        assert!(tray.video.process(OTHER).is_none());
        assert!(tray.hdr_video(GPU, at(120.0)), "paused, page still there");
    }

    #[test]
    fn a_new_snapshot_keeps_hdr_video_only_for_the_same_hdr_page() {
        let key = SwapChainKey { pid: GPU, ptr: 1 };
        let desc = SwapChainDesc {
            format: Format::R16G16B16A16_FLOAT,
            width: 3440,
            height: 1440,
            ..SwapChainDesc::UNKNOWN
        };
        let created = |rundown| Observation::SwapChainCreated { key, desc, rundown };
        let destroyed = Observation::SwapChainDestroyed { key };
        let sdr = Observation::BuffersResized { key, format: Format::B8G8R8A8_UNORM, width: 0, height: 0 };
        let exited = Observation::ProcessExited { pid: GPU };
        let started = Observation::ProcessStarted { pid: GPU, parent: Pid(4) };
        // What happened while the link was down, and whether the service restarted meanwhile.
        let gaps = [
            ("nothing", false, vec![], true),
            ("the page closed", false, vec![destroyed], false),
            ("the page left HDR", false, vec![sdr], false),
            ("the page was recreated", false, vec![destroyed, created(false)], false),
            ("another process took the ID", false, vec![exited, started, created(false)], false),
            ("the service restarted", true, vec![created(true)], false),
        ];
        for (gap, restarted, observations, kept) in gaps {
            let mut tray = Tray::new();
            tray.page(GPU, 1, true, T0);
            tray.decoding(GPU, VideoDepth::PossiblyHdr, 0.0..10.0);
            let mut snapshot = if restarted { PresentationState::new() } else { tray.state.clone() };
            for observation in observations {
                snapshot.apply(&Stamped::new(at(30.0), observation));
            }
            tray.video.carry_over(&tray.state, &snapshot);
            tray.state = snapshot;
            assert_eq!(tray.hdr_video(GPU, at(60.0)), kept, "{gap}");
        }
    }

    #[test]
    fn reports_round_trip_through_serde() {
        let report = VideoDecoded { time: T0, pid: GPU, depth: VideoDepth::EightBit };
        let back: VideoDecoded = postcard::from_bytes(&postcard::to_stdvec(&report).unwrap()).unwrap();
        assert_eq!(back, report);
    }
}
