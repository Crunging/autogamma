//! Recorded browser sessions, replayed through the resolver and stabilizer the way the tray runs them.
//!
//! Each fixture in `tests/replay/` comes from an `autogamma-cli inspect --record` capture reduced by
//! `cargo xtask replay-fixture`: only the browser GPU process's swapchains and video decoding and the
//! window's DWM evidence, with synthetic ids and times in ms from the capture's first event. Format, one
//! item per line:
//!
//! ```text
//! # comment
//! window WxH                  the window's client area
//! peer WxH                    another on-screen window of the browser (any number)
//! T create ID FMT WxH flags=0xF complete|pre-session
//! T color-space ID CS
//! T present ID
//! T resize ID FMT WxH
//! T destroy ID
//! T surface ID FMT CS         a DWM surface the window flipped from
//! T flip ID                   DWM consumed that surface for the window
//! T decode possible-hdr|8-bit the GPU process decoded video of that depth (the service's report)
//! events                      ends the snapshot the capture started with: the recorded stream follows
//! ```
//!
//! The expected timelines are the stable modes the tray would have acted on and when they took effect, in
//! seconds into the capture. Replaying each full capture gave the same modes, within one 100 ms tick (a
//! fixture keeps fewer presents to step on). Both captures predate decode reporting, so the decode lines
//! in them were added by hand, as each fixture's comment says; with none, an FP16 page is wide color.

use std::time::Duration;

use autogamma_core::PresentationMode::{self, BrowserHdr, Hdr10, Sdr, WideColor};
use autogamma_core::resolve::{Desktop, ResolveConfig, Target, resolve};
use autogamma_core::stabilizer::{Stabilizer, StabilizerConfig};
use autogamma_core::video::{VideoActivity, VideoDecoded, VideoDepth};
use autogamma_core::{
    ColorSpace, Format, Hwnd, MonoTime, Observation, Pid, PresentationState, Stamped, SurfaceLuid,
    SwapChainDesc, SwapChainKey,
};

const BROWSER: Pid = Pid(10);
const GPU: Pid = Pid(20);
const WINDOW: Hwnd = Hwnd(0x100);
/// The capture's first event: a day in, so the starting state's earlier times stay positive.
const ORIGIN: MonoTime = MonoTime::from_ticks(MonoTime::TICKS_PER_SECOND * 60 * 60 * 24);
/// How often the replay re-resolves between events, standing in for the tray's timers.
const TICK: Duration = Duration::from_millis(100);
/// How long the replay keeps ticking after the last event, so a pending change settles.
const TRAILING: Duration = Duration::from_secs(5);

struct Fixture {
    size: (u32, u32),
    peers: Vec<(u32, u32)>,
    starting: Vec<Stamped>,
    events: Vec<Item>,
}

/// One line of the recorded stream.
enum Item {
    Event(Stamped),
    Decoded(VideoDecoded),
}

impl Item {
    const fn time(&self) -> MonoTime {
        match self {
            Self::Event(stamped) => stamped.time,
            Self::Decoded(report) => report.time,
        }
    }
}

struct FakeDesktop<'a>(&'a Fixture);

impl Desktop for FakeDesktop<'_> {
    fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
        Some(hwnd)
    }
    fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
        (hwnd == WINDOW).then_some(BROWSER)
    }
    fn children_of(&self, pid: Pid) -> Vec<Pid> {
        if pid == BROWSER { vec![GPU] } else { Vec::new() }
    }
    fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
        if hwnd == WINDOW { Some(self.0.size) } else { self.0.peers.get(peer_index(hwnd)?).copied() }
    }
    fn windows_of(&self, pid: Pid) -> Vec<Hwnd> {
        if pid != BROWSER {
            return Vec::new();
        }
        std::iter::once(WINDOW).chain((0..self.0.peers.len()).map(peer_window)).collect()
    }
}

fn peer_window(index: usize) -> Hwnd {
    Hwnd(0x200 + index as u64)
}

fn peer_index(hwnd: Hwnd) -> Option<usize> {
    usize::try_from(hwnd.0.checked_sub(0x200)?).ok()
}

fn num<T: std::str::FromStr>(text: &str) -> T {
    text.parse().unwrap_or_else(|_| panic!("not a number: {text}"))
}

fn size(text: &str) -> (u32, u32) {
    let (w, h) = text.split_once('x').expect("WxH");
    (num(w), num(h))
}

fn parse(text: &str) -> Fixture {
    let mut fixture = Fixture { size: (0, 0), peers: Vec::new(), starting: Vec::new(), events: Vec::new() };
    let mut in_events = false;
    for line in text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["window", wh] => fixture.size = size(wh),
            ["peer", wh] => fixture.peers.push(size(wh)),
            ["events"] => in_events = true,
            [t, op, args @ ..] => {
                let ticks_per_ms = i64::try_from(MonoTime::TICKS_PER_SECOND / 1000).expect("ticks per ms");
                let ticks = ORIGIN.ticks().checked_add_signed(num::<i64>(t) * ticks_per_ms);
                let time = MonoTime::from_ticks(ticks.expect("time within a day of the capture"));
                let key = || SwapChainKey::new(GPU.0, num(args[0]));
                if *op == "decode" {
                    let depth = match args {
                        ["possible-hdr"] => VideoDepth::PossiblyHdr,
                        ["8-bit"] => VideoDepth::EightBit,
                        _ => panic!("unknown fixture line: {line}"),
                    };
                    assert!(in_events, "decoding is only reported live: {line}");
                    fixture.events.push(Item::Decoded(VideoDecoded { time, pid: GPU, depth }));
                    continue;
                }
                let observation = match (*op, args.len()) {
                    ("create", 5) => {
                        let (width, height) = size(args[2]);
                        let flags =
                            u32::from_str_radix(args[3].trim_start_matches("flags=0x"), 16).expect("flags");
                        let desc = SwapChainDesc {
                            hwnd: None,
                            format: Format(num(args[1])),
                            width,
                            height,
                            swap_effect: 0,
                            flags,
                        };
                        Observation::SwapChainCreated { key: key(), desc, rundown: args[4] == "pre-session" }
                    }
                    ("color-space", 2) => {
                        Observation::ColorSpaceSet { key: key(), color_space: ColorSpace(num(args[1])) }
                    }
                    ("present", 1) => Observation::Presented { key: key() },
                    ("resize", 3) => {
                        let (width, height) = size(args[2]);
                        Observation::BuffersResized {
                            key: key(),
                            format: Format(num(args[1])),
                            width,
                            height,
                        }
                    }
                    ("destroy", 1) => Observation::SwapChainDestroyed { key: key() },
                    ("surface", 3) => Observation::DwmSurface {
                        surface: SurfaceLuid(num(args[0])),
                        format: Format(num(args[1])),
                        color_space: ColorSpace(num(args[2])),
                    },
                    ("flip", 1) => {
                        Observation::DwmWindowFlip { hwnd: WINDOW, surface: SurfaceLuid(num(args[0])) }
                    }
                    _ => panic!("unknown fixture line: {line}"),
                };
                let stamped = Stamped::new(time, observation);
                if in_events {
                    fixture.events.push(Item::Event(stamped));
                } else {
                    fixture.starting.push(stamped);
                }
            }
            _ => panic!("unknown fixture line: {line}"),
        }
    }
    fixture
}

fn apply(state: &mut PresentationState, video: &mut VideoActivity, stamped: &Stamped) {
    state.apply(stamped);
    video.observe(state, stamped);
    // As the tray's replica does: the window's owner is looked up when DWM first links it.
    if let Observation::DwmWindowFlip { hwnd, .. } = stamped.observation
        && state.window_link(hwnd).is_some_and(|l| l.owner.is_none())
    {
        state.annotate_window_owner(hwnd, BROWSER);
    }
}

/// The stable modes the tray would have acted on, with when each took effect (seconds into the capture).
fn replay(text: &str) -> Vec<(f64, PresentationMode)> {
    let fixture = parse(text);
    let desktop = FakeDesktop(&fixture);
    let cfg = ResolveConfig::default();
    let mut stabilizer: Stabilizer<()> = Stabilizer::new(StabilizerConfig::default());
    let mut state = PresentationState::new();
    let mut video = VideoActivity::new();
    for stamped in &fixture.starting {
        apply(&mut state, &mut video, stamped);
    }
    let mut timeline = Vec::new();
    let mut step = |state: &PresentationState, video: &VideoActivity, now: MonoTime| {
        let verdict = resolve(state, video, Target { window: WINDOW, pid: BROWSER }, now, &desktop, &cfg);
        if let Some(((), mode)) = stabilizer.update((), verdict.mode, now) {
            timeline.push((now.saturating_since(ORIGIN).as_secs_f64(), mode));
        }
    };
    let mut tick = ORIGIN;
    for item in &fixture.events {
        while tick < item.time() {
            step(&state, &video, tick);
            tick = tick + TICK;
        }
        match item {
            Item::Event(stamped) => apply(&mut state, &mut video, stamped),
            Item::Decoded(report) => {
                video.decoded(&state, *report);
            }
        }
        step(&state, &video, item.time());
    }
    let end = fixture.events.last().expect("events").time() + TRAILING;
    while tick < end {
        step(&state, &video, tick);
        tick = tick + TICK;
    }
    timeline
}

#[track_caller]
fn assert_timeline(actual: &[(f64, PresentationMode)], expected: &[(f64, PresentationMode, &str)]) {
    let modes = |v: &mut dyn Iterator<Item = PresentationMode>| v.collect::<Vec<_>>();
    assert_eq!(
        modes(&mut actual.iter().map(|(_, m)| *m)),
        modes(&mut expected.iter().map(|(_, m, _)| *m)),
        "stable modes, in order\nactual: {actual:?}"
    );
    for ((t, mode), (expected_t, _, what)) in actual.iter().zip(expected) {
        assert!((t - expected_t).abs() <= 0.25, "{mode} ({what}) at {t:.2} s, expected {expected_t:.2} s");
    }
}

/// The user's own session in a Brave window beside a second Brave window on an SDR display. Nothing flips
/// while the SDR video is paused twice, seeked, put in theater mode or fullscreen, or while hover previews play.
#[test]
fn brave_youtube_session_beside_a_second_window() {
    assert_timeline(
        &replay(include_str!("replay/brave-video.txt")),
        &[
            (0.3, Sdr, "an SDR page"),
            (33.1, WideColor, "a page drawn in FP16 for 3 s, nothing HDR decoded"),
            (37.9, Sdr, "an SDR page again"),
            (59.7, Hdr10, "an SDR video, made HDR10 by RTX Video HDR"),
            (217.4, Sdr, "the video left for another page"),
            (270.9, BrowserHdr, "an HDR video drawn into an FP16 page, decoded as possible HDR"),
            (418.9, Sdr, "the FP16 page gone, after the 2 s hold"),
        ],
    );
}

/// A scripted session in a maximized Brave window, with a New Tab page in a second window beside it and a
/// third window on an SDR display. Every change below is one scripted action. Nothing flips for hover
/// previews, pausing, theater mode, fullscreen (twice), or scrolling the player half out of view.
#[test]
fn brave_video_session_beside_two_more_windows() {
    assert_timeline(
        &replay(include_str!("replay/brave-three-windows.txt")),
        &[
            (0.3, Sdr, "YouTube's home page"),
            (136.7, Hdr10, "an SDR video opens, made HDR10 by RTX Video HDR"),
            (278.3, WideColor, "a New Tab page while it plays: Brave's is FP16, the video 8-bit"),
            (286.6, Sdr, "Wikipedia loads in that tab"),
            (300.2, Hdr10, "back to the playing video"),
            (318.2, Sdr, "paused, then to the Wikipedia tab"),
            (331.8, Hdr10, "back to the paused video"),
            (365.5, Sdr, "minimized while playing"),
            (379.1, Hdr10, "restored"),
            (396.2, Sdr, "minimized while paused"),
            (409.8, Hdr10, "restored"),
            (455.0, Sdr, "scrolled down to the comments"),
            (473.4, Hdr10, "scrolled back up"),
            (485.1, Sdr, "the miniplayer, over the home page"),
            (503.7, Hdr10, "back to the watch page"),
            (551.2, Sdr, "left the video for the home page"),
        ],
    );
}
