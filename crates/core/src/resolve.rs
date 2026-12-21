//! Answering "what is this window presenting right now?".
//!
//! Evidence, strongest first:
//!
//! 1. **DXGI, definitive**: a swapchain bound to the window (else an unbound one of its process or a
//!    child GPU process, told apart from the app's other windows by size) whose color space we know:
//!    `SetColorSpace1` seen, or created while watching (DXGI default). Native HDR outranks a
//!    compositor's HDR output, so a playing HDR video beats its wide-gamut page.
//! 2. **DWM**: the format and color space DWM composes for the window's last flip surface. Covers
//!    swapchains created before we started; cannot see browsers' composition swapchains.
//! 3. **DXGI, tentative**: format of a pre-session swapchain (FP16 = scRGB, 8-bit = SDR).
//! 4. **The process's other windows**: their swapchains, when nothing above knows this window.
//!
//! HDR presented by a child process of the window's owner is a browser compositor's output encoding,
//! not proof of HDR content. Chromium draws a page in FP16 scRGB for HDR video and images and for
//! wide-gamut SDR content (a Display P3 photo) alike, and HDR video in Brave is drawn into that page
//! rather than a swapchain of its own. What the compositor process decodes tells them apart (see
//! [`crate::video`]): while it shows possible-HDR video the page is [`PresentationMode::BrowserHdr`],
//! otherwise [`PresentationMode::WideColor`], which is not HDR. One process composites every tab and
//! window of a browser, so HDR video in one makes a wide-gamut page in another browser HDR too.
//!
//! The compositor's video swapchains are the exception: their HDR signal comes from the GPU's video
//! processor, which passes HDR video through or, on NVIDIA, expands SDR video itself (RTX Video HDR,
//! which Chromium and Firefox request for every SDR video on an HDR display). Windows' SDR curve never
//! touches that video, so it stays native.
//!
//! A video swapchain counts while it exists, presenting or not: Chromium keeps it while the video is
//! paused and destroys it once the video leaves the page. It must cover a quarter of the window, so a
//! hover preview, a small embed or a store trailer in Steam leaves the page in charge, while a watch
//! page's player (over a third of a maximized window) speaks for the window.

use std::cell::OnceCell;
use std::fmt;
use std::time::Duration;

use crate::state::{DwmSurface, DwmWindowLink, SwapChain};
use crate::video::VideoActivity;
use crate::{Format, Hwnd, MonoTime, Pid, PresentationMode, PresentationState};

/// The window-manager queries resolution needs. Implemented over Win32 by the app, and by fakes in tests.
pub trait Desktop {
    /// The root (`GA_ROOT`) window of `hwnd`, or `None` if it no longer exists.
    fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd>;
    /// The process that currently owns `hwnd`.
    fn owner_of(&self, hwnd: Hwnd) -> Option<Pid>;
    /// Direct child processes of `pid` (browsers present from a GPU child process).
    fn children_of(&self, pid: Pid) -> Vec<Pid>;
    /// The size of `hwnd`'s client area in physical pixels, if it is a live, non-empty window.
    fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)>;
    /// The top-level windows of `pid` that are on screen (visible, not minimized or cloaked).
    fn windows_of(&self, pid: Pid) -> Vec<Hwnd>;
}

/// The top-level window being asked about, and its owning process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Target {
    pub window: Hwnd,
    pub pid: Pid,
}

/// Swapchains smaller than a quarter of the largest candidate are auxiliary (Chromium tooltips and URL
/// bubbles) and cannot outvote the main surface.
const AUX_AREA_DIVISOR: u64 = 4;
/// Video swapchains smaller than a quarter of the window's client area (else of the largest candidate)
/// cannot outvote the page. On a maximized 3440x1440 window a watch page's player is about 2/5, theater
/// mode about 1/2 and a hover preview 1/18; a 640x360 embed in a 1920x1080 window is 1/9, and a store
/// trailer in Steam (780x438 in a 1930x1187 window) about 1/7. A quarter keeps the players and leaves the
/// rest to the page.
const VIDEO_AREA_DIVISOR: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    None,
    Dxgi,
    Dwm,
    DxgiRundownFormat,
}

/// How DXGI candidates were tied to the target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MatchedBy {
    /// Output window is the target or one of its child windows (any process).
    Window,
    /// Owned by the target's process and not bound to any window.
    Process,
    /// A composition swapchain owned by a child process of the target's process.
    ChildProcess,
    /// Bound to another of the process's windows: used only when nothing else is known about the target.
    OtherWindow,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Evidence {
    None,
    Dxgi { matched_by: MatchedBy, presenting: bool, candidates: usize, swapchain: SwapChain },
    Dwm { link: DwmWindowLink, surface: DwmSurface, app_format: Option<Format>, age: Duration },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Verdict {
    pub mode: PresentationMode,
    pub source: Source,
    pub evidence: Evidence,
    /// Weaker sources that also had an opinion, for diagnostics.
    pub others: Vec<(Source, PresentationMode)>,
}

impl Verdict {
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            mode: PresentationMode::Unknown,
            source: Source::None,
            evidence: Evidence::None,
            others: Vec::new(),
        }
    }
}

/// Resolves what `target` presents at `now`.
pub fn resolve(
    state: &PresentationState,
    video: &VideoActivity,
    target: Target,
    now: MonoTime,
    desktop: &impl Desktop,
) -> Verdict {
    let in_tree = |hwnd: Hwnd| hwnd == target.window || desktop.root_of(hwnd) == Some(target.window);
    // Asked for only when a candidate belongs to another process, or the process has none of its own: a
    // game presenting into its own window never needs them.
    let children = OnceCell::new();
    let children = || children.get_or_init(|| desktop.children_of(target.pid));
    // A child process presenting for the window is a browser-style compositor (Chromium's GPU process).
    // UWP games present into a frame window owned by an unrelated process, so they stay native.
    let compositor = |s: &SwapChain| s.key.pid != target.pid && children().contains(&s.key.pid);

    // 1) Candidates: bound to the window tree, else the process's unbound swapchains, else a child's
    //    composition swapchains. A swapchain bound to another of the process's windows describes that
    //    window (an app with windows on two displays), so it only counts as a last resort, below.
    let client = desktop.client_size(target.window);
    let mut matched_by = MatchedBy::Window;
    let mut candidates: Vec<&SwapChain> =
        state.swapchains().filter(|s| s.desc.hwnd.is_some_and(in_tree)).collect();
    if candidates.is_empty() {
        // Unbound swapchains carry no window, so the pages of a browser's other windows (and its popups)
        // are candidates too. Chromium sizes each window's page swapchain to that window's client area,
        // so a page exactly the size of another of the app's windows, and not of this one, is that
        // window's. Videos are measured against this window below instead, so the windows are asked for
        // only once there is a page to measure.
        let elsewhere = OnceCell::new();
        let elsewhere = || {
            elsewhere.get_or_init(|| -> Vec<(u32, u32)> {
                desktop
                    .windows_of(target.pid)
                    .into_iter()
                    .filter(|&hwnd| hwnd != target.window)
                    .filter_map(|hwnd| desktop.client_size(hwnd))
                    .filter(|&size| Some(size) != client)
                    .collect()
            })
        };
        let unbound_here =
            |s: &&SwapChain| s.desc.hwnd.is_none() && (s.desc.is_video() || !elsewhere().contains(&s.size()));
        matched_by = MatchedBy::Process;
        candidates = state.swapchains().filter(|s| s.key.pid == target.pid).filter(unbound_here).collect();
        if candidates.is_empty() && !children().is_empty() {
            matched_by = MatchedBy::ChildProcess;
            candidates =
                state.swapchains().filter(|s| children().contains(&s.key.pid)).filter(unbound_here).collect();
        }
    }
    let window_area = client.map(|(w, h)| u64::from(w) * u64::from(h));
    let dxgi = pick_dxgi(candidates, matched_by, window_area, &compositor, video, now);

    // 4) DWM: the surface last consumed for a window in the tree. Not age-limited (DWM is quiet while a
    //    game is independently flipped). DWM sees the upgraded FP16 buffer under Auto HDR, so the app's
    //    own swapchain format tells Auto HDR from native scRGB.
    let mut links: Vec<&DwmWindowLink> = state
        .window_links()
        .filter(|l| in_tree(l.hwnd) && l.owner.is_none_or(|p| desktop.owner_of(l.hwnd) == Some(p)))
        .collect();
    links.sort_unstable_by_key(|l| std::cmp::Reverse((l.last_seen, l.hwnd)));
    let dwm = links.into_iter().find_map(|link| {
        let surface = *state.surface(link.surface)?;
        let mode = match (surface.color_space.mode(), dxgi.app_format) {
            (mode, Some(format)) => mode.refine(format),
            (mode, None) => mode,
        };
        let age = now.saturating_since(surface.last_seen);
        Some(Verdict {
            mode,
            source: Source::Dwm,
            evidence: Evidence::Dwm { link: *link, surface, app_format: dxgi.app_format, age },
            others: Vec::new(),
        })
    });

    // 5) Combine in priority order and keep the runners-up for diagnostics.
    let mut ranked: Vec<Verdict> = [dxgi.definitive, dwm, dxgi.tentative].into_iter().flatten().collect();
    if ranked.is_empty() {
        // Nothing at all about this window (a dialog without a swapchain of its own): take after the
        // process's other windows. Not after the window's own swapchains: those step 1 found in the
        // tree were too small to speak for the window (a small video), and still are.
        let elsewhere = state
            .swapchains()
            .filter(|s| s.key.pid == target.pid && s.desc.hwnd.is_some_and(|hwnd| !in_tree(hwnd)))
            .collect();
        let fallback = pick_dxgi(elsewhere, MatchedBy::OtherWindow, None, &compositor, video, now);
        ranked = [fallback.definitive, fallback.tentative].into_iter().flatten().collect();
    }
    if ranked.is_empty() {
        return Verdict::unknown();
    }
    let mut chosen = ranked.remove(0);
    chosen.others = ranked
        .iter()
        .filter(|v| v.source != Source::DxgiRundownFormat && v.mode != PresentationMode::Unknown)
        .map(|v| (v.source, v.mode))
        .collect();
    chosen
}

/// The best DXGI verdicts among one set of candidates.
struct DxgiPick {
    /// From a swapchain whose color space is known.
    definitive: Option<Verdict>,
    /// From formats alone; only when nothing is definitive.
    tentative: Option<Verdict>,
    /// The app's own swapchain format, for telling Auto HDR from scRGB in DWM's view.
    app_format: Option<Format>,
}

/// `window_area` is the target's client area, when the candidates present into the target.
fn pick_dxgi(
    mut candidates: Vec<&SwapChain>,
    matched_by: MatchedBy,
    window_area: Option<u64>,
    compositor: &impl Fn(&SwapChain) -> bool,
    video: &VideoActivity,
    now: MonoTime,
) -> DxgiPick {
    // 2) Videos under a quarter of the window cannot outvote the page, nor auxiliary
    //    swapchains the main surface. Unknown sizes (placeholders) stay. Chromium drops its page
    //    swapchain while a video is on top of the page, so a video is measured against the window
    //    rather than the largest candidate.
    let max_area = |candidates: &[&SwapChain]| candidates.iter().map(|s| s.area()).max().unwrap_or(0);
    let page_area = window_area.filter(|&a| a > 0).unwrap_or_else(|| max_area(&candidates));
    candidates.retain(|s| !s.desc.is_video() || s.area() == 0 || s.area() * VIDEO_AREA_DIVISOR >= page_area);
    let main_area = max_area(&candidates);
    candidates.retain(|s| s.desc.is_video() || s.area() == 0 || s.area() * AUX_AREA_DIVISOR >= main_area);

    // 3) Prefer what is on screen now: presenting, or a video that is paused rather than gone.
    let presenting = candidates.iter().any(|s| s.presenting_at(now));
    let pool: Vec<&SwapChain> = if presenting {
        candidates.into_iter().filter(|s| s.desc.is_video() || s.presenting_at(now)).collect()
    } else {
        candidates
    };

    // HDR from a compositor is its output encoding, except on video: there it is the video's own. A page
    // is HDR video while its process shows some, else wide-gamut SDR.
    let effective = |s: &SwapChain, mode: PresentationMode| {
        if !mode.is_native_hdr() || s.desc.is_video() || !compositor(s) {
            mode
        } else if video.shows_hdr_video(s.key.pid, now) {
            PresentationMode::BrowserHdr
        } else {
            PresentationMode::WideColor
        }
    };
    // Native HDR on screen makes the app HDR (an HDR video inside an SDR or wide-gamut page), then any
    // other HDR output (a page in HDR ranks the same whatever it shows), then the most recently
    // presenting, then the newest. The key makes ties deterministic.
    let rank = |(s, mode): &(&SwapChain, PresentationMode)| {
        let hdr_output = mode.is_hdr() || *mode == PresentationMode::WideColor;
        (mode.is_native_hdr(), hdr_output, s.last_present, s.first_seen, s.key)
    };
    let verdict = |(swapchain, mode): (&SwapChain, PresentationMode), source| Verdict {
        mode,
        source,
        evidence: Evidence::Dxgi {
            matched_by,
            presenting,
            candidates: pool.len(),
            swapchain: swapchain.clone(),
        },
        others: Vec::new(),
    };
    let definitive = pool
        .iter()
        .filter_map(|s| Some((*s, effective(s, s.definitive_mode()?))))
        .max_by_key(rank)
        .map(|best| verdict(best, Source::Dxgi));
    let tentative = if definitive.is_none() {
        pool.iter()
            .map(|s| (*s, effective(s, s.tentative_mode())))
            .max_by_key(rank)
            .map(|best| verdict(best, Source::DxgiRundownFormat))
    } else {
        None
    };
    let app_format = pool
        .iter()
        .filter(|s| s.desc.format != Format::UNKNOWN)
        .max_by_key(|s| (s.area(), s.last_present, s.key))
        .map(|s| s.desc.format);
    DxgiPick { definitive, tentative, app_format }
}

impl fmt::Display for MatchedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Window => "window",
            Self::Process => "process",
            Self::ChildProcess => "child-process",
            Self::OtherWindow => "other-window",
        })
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Dxgi => "DXGI",
            Self::Dwm => "DWM",
            Self::DxgiRundownFormat => "DXGI format",
        })
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.evidence {
            Evidence::None => f.write_str("no swapchain or DWM surface seen for this window")?,
            Evidence::Dxgi { matched_by, presenting, candidates, swapchain } => {
                let activity = if *presenting { "presenting" } else { "idle" };
                write!(f, "dxgi[{matched_by}, {activity}, {candidates} sc] ")?;
                match (self.source, swapchain.color_space, swapchain.history) {
                    (Source::DxgiRundownFormat, ..) => {
                        f.write_str("format only (color space set before we started)")?;
                    }
                    (_, Some(cs), _) => write!(f, "SetColorSpace1={cs}")?,
                    (_, None, _) => f.write_str("default color space")?,
                }
                write!(f, "; {swapchain}")?;
            }
            Evidence::Dwm { link, surface, app_format, age } => {
                write!(
                    f,
                    "dwm hwnd={} surface={} fmt={} cs={} age={}s",
                    link.hwnd,
                    surface.luid,
                    surface.format,
                    surface.color_space,
                    age.as_secs()
                )?;
                if let Some(format) = app_format {
                    write!(f, " app fmt={format}")?;
                }
            }
        }
        for (source, mode) in &self.others {
            if *mode == self.mode {
                write!(f, " | {source} agrees")?;
            } else {
                write!(f, " | CONFLICT {source}={mode}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::PresentationMode::{AutoHdr, BrowserHdr, Hdr10, ScRgb, Sdr, Unknown, WideColor};
    use crate::video::VideoDecoded;
    use crate::{ColorSpace, Observation, Stamped, SurfaceLuid, SwapChainDesc, SwapChainKey};

    const T0: MonoTime = MonoTime::from_ticks(1_000_000_000);
    const B8G8R8A8: Format = Format::B8G8R8A8_UNORM;
    const R10G10B10A2: Format = Format::R10G10B10A2_UNORM;
    const FP16: Format = Format::R16G16B16A16_FLOAT;

    fn at(secs: f64) -> MonoTime {
        T0 + Duration::from_secs_f64(secs)
    }

    #[derive(Default)]
    struct FakeDesktop {
        roots: HashMap<Hwnd, Hwnd>,
        owners: HashMap<Hwnd, Pid>,
        children: HashMap<Pid, Vec<Pid>>,
        client_sizes: HashMap<Hwnd, (u32, u32)>,
        windows: HashMap<Pid, Vec<Hwnd>>,
        /// How often the child processes were asked for: the app answers from a process list.
        children_asked: std::cell::Cell<usize>,
        /// How often a process's windows were asked for: the app enumerates every top-level window.
        windows_asked: std::cell::Cell<usize>,
    }

    impl Desktop for FakeDesktop {
        fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
            Some(self.roots.get(&hwnd).copied().unwrap_or(hwnd))
        }
        fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
            self.owners.get(&hwnd).copied()
        }
        fn children_of(&self, pid: Pid) -> Vec<Pid> {
            self.children_asked.set(self.children_asked.get() + 1);
            self.children.get(&pid).cloned().unwrap_or_default()
        }
        fn client_size(&self, hwnd: Hwnd) -> Option<(u32, u32)> {
            self.client_sizes.get(&hwnd).copied()
        }
        fn windows_of(&self, pid: Pid) -> Vec<Hwnd> {
            self.windows_asked.set(self.windows_asked.get() + 1);
            self.windows.get(&pid).cloned().unwrap_or_default()
        }
    }

    struct World {
        state: PresentationState,
        video: VideoActivity,
        desktop: FakeDesktop,
    }

    impl World {
        fn new() -> Self {
            Self {
                state: PresentationState::new(),
                video: VideoActivity::new(),
                desktop: FakeDesktop::default(),
            }
        }

        fn at(&mut self, t: MonoTime, o: Observation) -> &mut Self {
            let stamped = Stamped::new(t, o);
            self.state.apply(&stamped);
            self.video.observe(&self.state, &stamped);
            self
        }

        /// The service reports `pid` decoding a frame that may be HDR at `t`.
        fn decoded(&mut self, pid: u32, t: MonoTime) -> &mut Self {
            self.video.decoded(&self.state, VideoDecoded { time: t, pid: Pid(pid) });
            self
        }

        /// Reports every half second from `from` to `to`, as the service sends them while video plays.
        fn decoding(&mut self, pid: u32, from: f64, to: f64) -> &mut Self {
            let mut t = from;
            while t <= to {
                self.decoded(pid, at(t));
                t += 0.5;
            }
            self
        }

        fn create(
            &mut self,
            pid: u32,
            ptr: u64,
            format: Format,
            rundown: bool,
            hwnd: u64,
            t: MonoTime,
        ) -> &mut Self {
            self.create_sized(pid, ptr, format, rundown, hwnd, (3440, 1440), t)
        }

        #[allow(clippy::too_many_arguments)]
        fn create_sized(
            &mut self,
            pid: u32,
            ptr: u64,
            format: Format,
            rundown: bool,
            hwnd: u64,
            (width, height): (u32, u32),
            t: MonoTime,
        ) -> &mut Self {
            let desc = SwapChainDesc {
                hwnd: (hwnd != 0).then_some(Hwnd(hwnd)),
                format,
                width,
                height,
                ..SwapChainDesc::UNKNOWN
            };
            self.at(t, Observation::SwapChainCreated { key: SwapChainKey::new(pid, ptr), desc, rundown })
        }

        /// A composition swapchain created for video, as Chromium's GPU process makes them.
        fn create_video(
            &mut self,
            pid: u32,
            ptr: u64,
            format: Format,
            (width, height): (u32, u32),
            t: MonoTime,
        ) -> &mut Self {
            let desc = SwapChainDesc {
                format,
                width,
                height,
                flags: SwapChainDesc::FULLSCREEN_VIDEO,
                ..SwapChainDesc::UNKNOWN
            };
            self.at(
                t,
                Observation::SwapChainCreated { key: SwapChainKey::new(pid, ptr), desc, rundown: false },
            )
        }

        fn color_space(&mut self, pid: u32, ptr: u64, cs: u32, t: MonoTime) -> &mut Self {
            self.at(
                t,
                Observation::ColorSpaceSet { key: SwapChainKey::new(pid, ptr), color_space: ColorSpace(cs) },
            )
        }

        fn present(&mut self, pid: u32, ptr: u64, t: MonoTime) -> &mut Self {
            self.at(t, Observation::Presented { key: SwapChainKey::new(pid, ptr) })
        }

        fn dwm(&mut self, hwnd: u64, luid: u64, format: Format, cs: u32, t: MonoTime) -> &mut Self {
            self.at(t, Observation::DwmWindowFlip { hwnd: Hwnd(hwnd), surface: SurfaceLuid(luid) }).at(
                t,
                Observation::DwmSurface { surface: SurfaceLuid(luid), format, color_space: ColorSpace(cs) },
            )
        }

        fn resolve(&self, window: u64, pid: u32, now: MonoTime) -> Verdict {
            let target = Target { window: Hwnd(window), pid: Pid(pid) };
            resolve(&self.state, &self.video, target, now, &self.desktop)
        }
    }

    #[test]
    fn created_while_watching_without_set_color_space_is_sdr() {
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, false, 0, T0);
        let v = w.resolve(1, 100, T0);
        assert_eq!((v.mode, v.source), (Sdr, Source::Dxgi));
    }

    #[test]
    fn set_color_space_pq_is_hdr10() {
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, false, 0, T0).color_space(100, 0xA, 12, T0);
        assert_eq!(w.resolve(1, 100, T0).mode, Hdr10);
    }

    #[test]
    fn a_new_sdr_swapchain_at_a_recycled_address_does_not_inherit_hdr() {
        // The HDR10 swapchain's destroy event is lost, and a new 8-bit one is created at its address.
        let mut w = World::new();
        w.create(10, 1, R10G10B10A2, false, 0x100, T0).color_space(10, 1, 12, T0).present(10, 1, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, Hdr10);
        w.create(10, 1, B8G8R8A8, false, 0x200, at(5.0)).present(10, 1, at(5.0));
        let v = w.resolve(0x200, 10, at(5.0));
        assert_eq!((v.mode, v.source), (Sdr, Source::Dxgi), "{v}");
    }

    #[test]
    fn fp16_defaults_to_scrgb() {
        let mut w = World::new();
        w.create(100, 0xA, FP16, false, 0, T0);
        assert_eq!(w.resolve(1, 100, T0).mode, ScRgb);
    }

    #[test]
    fn rundown_ten_bit_is_unknown_without_other_evidence() {
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, true, 0, T0);
        let v = w.resolve(1, 100, T0);
        assert_eq!((v.mode, v.source), (Unknown, Source::DxgiRundownFormat));
    }

    #[test]
    fn rundown_eight_bit_is_tentative_sdr() {
        let mut w = World::new();
        w.create(100, 0xA, B8G8R8A8, true, 0, T0);
        let v = w.resolve(1, 100, T0);
        assert_eq!((v.mode, v.source), (Sdr, Source::DxgiRundownFormat));
    }

    #[test]
    fn swapchain_from_another_process_in_the_window_tree_wins() {
        // Top-level 0x100 owned by pid 1; child window 0x200 presented into by pid 2.
        let mut w = World::new();
        w.desktop.roots.insert(Hwnd(0x200), Hwnd(0x100));
        w.create(2, 0xB, R10G10B10A2, false, 0x200, T0).color_space(2, 0xB, 12, T0);
        let v = w.resolve(0x100, 1, T0);
        assert_eq!(v.mode, Hdr10);
        assert!(matches!(v.evidence, Evidence::Dxgi { matched_by: MatchedBy::Window, .. }));
    }

    #[test]
    fn browser_gpu_process_composition_swapchain_via_child_pid() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create(20, 0xC, FP16, false, 0, T0);
        let v = w.resolve(0x100, 10, T0);
        assert_eq!(v.mode, WideColor, "Chromium's FP16 output, with no HDR video: wide-gamut SDR");
        assert!(matches!(v.evidence, Evidence::Dxgi { matched_by: MatchedBy::ChildProcess, .. }));
        w.decoded(20, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, BrowserHdr);
    }

    #[test]
    fn child_processes_are_asked_for_only_when_another_process_may_present_for_the_window() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        // A game presenting HDR10 into its own window, and an SDR one with no color space set.
        w.create(30, 0xA, R10G10B10A2, false, 0x300, T0).color_space(30, 0xA, 12, T0).present(30, 0xA, T0);
        w.create(40, 0xA, B8G8R8A8, false, 0x400, T0).present(40, 0xA, T0);
        assert_eq!(w.resolve(0x300, 30, T0).mode, Hdr10);
        assert_eq!(w.resolve(0x400, 40, T0).mode, Sdr);
        assert_eq!(w.desktop.children_asked.get(), 0);
        // A browser window: nothing of its own, so its GPU process is looked for, once a resolve.
        w.create(20, 0xC, FP16, false, 0, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, WideColor);
        assert_eq!(w.desktop.children_asked.get(), 1);
    }

    #[test]
    fn the_process_windows_are_asked_for_only_when_an_unbound_page_may_be_another_windows() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.desktop.windows.insert(Pid(10), vec![Hwnd(0x100), Hwnd(0x200)]);
        w.desktop.client_sizes.extend([(Hwnd(0x100), (1920, 1080)), (Hwnd(0x200), (800, 600))]);
        // An app that presents nothing through DXGI, and a browser with only a video unbound.
        assert_eq!(w.resolve(0x300, 30, T0).mode, Unknown);
        w.create_video(20, 0xA, B8G8R8A8, (1280, 720), T0).present(20, 0xA, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, Sdr);
        assert_eq!(w.desktop.windows_asked.get(), 0);
        // A page: once a resolve, however many there are.
        w.create_sized(20, 0xB, B8G8R8A8, false, 0, (1920, 1080), T0).present(20, 0xB, T0);
        w.create_sized(20, 0xC, B8G8R8A8, false, 0, (800, 600), T0).present(20, 0xC, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, Sdr);
        assert_eq!(w.desktop.windows_asked.get(), 1);
    }

    #[test]
    fn browser_video_in_hdr10_is_native_and_sdr_video_stays_sdr() {
        // Chromium on NVIDIA has the video processor expand SDR video to HDR10 (RTX Video HDR); HDR video
        // gets the same swapchain. Either way the video's HDR signal is final.
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_video(20, 0xA, R10G10B10A2, (1328, 748), T0).color_space(20, 0xA, 12, T0);
        w.create_sized(20, 0xB, B8G8R8A8, false, 0, (345, 23), T0);
        w.present(20, 0xA, T0).present(20, 0xB, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, Hdr10);

        w.at(at(1.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 0xA) });
        w.create_video(20, 0xA, Format::NV12, (1328, 748), at(1.0)).color_space(20, 0xA, 8, at(1.0));
        w.present(20, 0xA, at(1.0));
        assert_eq!(w.resolve(0x100, 10, at(1.0)).mode, Sdr);
    }

    #[test]
    fn browser_page_output_in_hdr10_is_read_like_fp16() {
        // Chromium can also composite the page itself into an HDR10 swapchain; only video is exempt.
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 0xA, R10G10B10A2, false, 0, (1672, 1031), T0).color_space(20, 0xA, 12, T0);
        w.present(20, 0xA, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, WideColor);
        w.decoded(20, T0);
        assert_eq!(w.resolve(0x100, 10, T0).mode, BrowserHdr);
    }

    #[test]
    fn child_process_presenting_into_the_window_is_a_compositor_too() {
        // Chromium without DirectComposition: the GPU process presents into a child HWND.
        let mut w = World::new();
        w.desktop.roots.insert(Hwnd(0x200), Hwnd(0x100));
        w.desktop.children.insert(Pid(1), vec![Pid(2)]);
        w.create(2, 0xB, FP16, false, 0x200, T0);
        assert_eq!(w.resolve(0x100, 1, T0).mode, WideColor);
        // The app's own HDR swapchain is native.
        w.create(1, 0xC, R10G10B10A2, false, 0x100, at(1.0)).color_space(1, 0xC, 12, at(1.0));
        w.present(1, 0xC, at(1.0));
        assert_eq!(w.resolve(0x100, 1, at(1.0)).mode, Hdr10);
    }

    #[test]
    fn presenting_swapchain_beats_idle_one() {
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, false, 0, T0).color_space(100, 0xA, 12, T0);
        w.create(100, 0xB, B8G8R8A8, false, 0, at(5.0)).present(100, 0xB, at(9.0));
        assert_eq!(w.resolve(1, 100, at(10.0)).mode, Sdr);
    }

    #[test]
    fn any_presenting_hdr_swapchain_makes_the_app_hdr() {
        let mut w = World::new();
        w.create(100, 0xA, B8G8R8A8, false, 0, T0);
        w.create(100, 0xB, Format::P010, false, 0, T0).color_space(100, 0xB, 13, T0);
        w.present(100, 0xA, T0).present(100, 0xB, T0);
        assert_eq!(w.resolve(1, 100, T0).mode, Hdr10);
    }

    #[test]
    fn resize_to_fp16_flips_to_scrgb() {
        let mut w = World::new();
        w.create(100, 0xA, B8G8R8A8, false, 0, T0);
        let key = SwapChainKey::new(100, 0xA);
        w.at(T0, Observation::BuffersResized { key, format: FP16, width: 0, height: 0, auto_hdr: None });
        assert_eq!(w.resolve(1, 100, T0).mode, ScRgb);
        let (format, width, height) = (Format::UNKNOWN, 1920, 1080);
        w.at(T0, Observation::BuffersResized { key, format, width, height, auto_hdr: None });
        assert_eq!(w.resolve(1, 100, T0).mode, ScRgb);
    }

    #[test]
    fn destroyed_and_exited_swapchains_are_forgotten() {
        let mut w = World::new();
        w.create(100, 0xA, FP16, false, 0, T0);
        w.at(T0, Observation::SwapChainDestroyed { key: SwapChainKey::new(100, 0xA) });
        assert_eq!(w.resolve(1, 100, T0).mode, Unknown);
        w.create(100, 0xB, FP16, false, 0, T0);
        w.at(at(1.0), Observation::ProcessExited { pid: Pid(100) });
        assert_eq!(w.resolve(1, 100, at(1.0)).mode, Unknown);
    }

    #[test]
    fn dwm_surface_linked_to_window() {
        let mut w = World::new();
        w.dwm(0x100, 0x55, R10G10B10A2, 12, T0);
        let v = w.resolve(0x100, 1, T0);
        assert_eq!((v.mode, v.source), (Hdr10, Source::Dwm));
    }

    #[test]
    fn rundown_ten_bit_resolved_by_stale_dwm_link() {
        // Game launched before the logger: rundown gives R10G10B10A2 only; DWM saw its PQ surface at launch.
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, true, 0x500, T0);
        assert_eq!(w.resolve(0x500, 100, T0).mode, Unknown);
        w.dwm(0x500, 0x77, R10G10B10A2, 12, T0);
        let v = w.resolve(0x500, 100, at(300.0)); // independently flipped since: DWM quiet
        assert_eq!((v.mode, v.source), (Hdr10, Source::Dwm));
    }

    #[test]
    fn rundown_eight_bit_with_dwm_fp16_surface_is_auto_hdr() {
        let mut w = World::new();
        w.create(100, 0xA, B8G8R8A8, true, 0x500, T0).dwm(0x500, 0x88, FP16, 1, T0);
        let v = w.resolve(0x500, 100, T0);
        assert_eq!((v.mode, v.source), (AutoHdr, Source::Dwm));
        assert!(v.others.is_empty(), "{v}");
    }

    #[test]
    fn auto_hdr_sets_g10_before_start_on_eight_bit_swapchain() {
        // Observed for BO3 and WoW with HDR off: SetColorSpace1(G10) inside CreateSwapChain, then Start.
        let mut w = World::new();
        w.color_space(100, 0xA, 1, T0).create(100, 0xA, Format::R8G8B8A8_UNORM, false, 0x500, T0);
        let v = w.resolve(0x500, 100, T0);
        assert_eq!((v.mode, v.source), (AutoHdr, Source::Dxgi));
    }

    #[test]
    fn auto_hdr_presenting_as_hdr10_outranks_the_hdr10_surface_dwm_sees() {
        // Recorded from a game under Auto HDR on a 10-bit swapchain: DWM composes HDR10 for its window.
        let mut w = World::new();
        let desc = SwapChainDesc {
            hwnd: Some(Hwnd(0x500)),
            format: R10G10B10A2,
            width: 3440,
            height: 1440,
            flags: 0x842,
            auto_hdr: true,
        };
        let created =
            Observation::SwapChainCreated { key: SwapChainKey::new(100, 0xA), desc, rundown: false };
        w.color_space(100, 0xA, 12, T0).at(T0, created).dwm(0x500, 0x77, R10G10B10A2, 12, T0);
        let v = w.resolve(0x500, 100, T0);
        assert_eq!((v.mode, v.source), (AutoHdr, Source::Dxgi));
        assert_eq!(v.others, [(Source::Dwm, Hdr10)]);
    }

    #[test]
    fn native_fp16_scrgb_is_not_auto_hdr() {
        let mut w = World::new();
        w.create(100, 0xA, FP16, false, 0x500, T0).color_space(100, 0xA, 1, T0);
        assert_eq!(w.resolve(0x500, 100, T0).mode, ScRgb);
    }

    #[test]
    fn wow_toggling_hdr_on_mid_session_goes_auto_hdr_to_hdr10() {
        let mut w = World::new();
        w.color_space(100, 0xA, 1, T0).create(100, 0xA, B8G8R8A8, false, 0x500, T0);
        assert_eq!(w.resolve(0x500, 100, T0).mode, AutoHdr);
        let key = SwapChainKey::new(100, 0xA);
        w.color_space(100, 0xA, 0, at(30.0));
        let (format, width, height) = (R10G10B10A2, 3440, 1440);
        w.at(at(30.0), Observation::BuffersResized { key, format, width, height, auto_hdr: None });
        w.color_space(100, 0xA, 12, at(30.0));
        assert_eq!(w.resolve(0x500, 100, at(31.0)).mode, Hdr10);
    }

    #[test]
    fn tiny_aux_swapchain_does_not_outvote_main_surface() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 0xA, FP16, false, 0, (3440, 1440), T0); // main surface, idle (video in overlay)
        w.create_sized(20, 0xB, B8G8R8A8, false, 0, (422, 50), T0).present(20, 0xB, at(5.0)); // URL bubble
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, WideColor);
    }

    #[test]
    fn a_wide_color_page_outranks_an_sdr_surface_as_browser_hdr_does() {
        // Which surface speaks for the window does not depend on what the page shows, so `wide_color =
        // "off"` leaves exactly the pages uncorrected that were before.
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 0xA, FP16, false, 0, (3440, 1440), T0).present(20, 0xA, at(4.9));
        w.create_sized(20, 0xB, B8G8R8A8, false, 0, (1720, 1440), T0).present(20, 0xB, at(5.0));
        let v = w.resolve(0x100, 10, at(5.0));
        assert_eq!(v.mode, WideColor, "{v}");
        w.decoded(20, at(5.0));
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, BrowserHdr);
    }

    #[test]
    fn recycled_window_handle_does_not_inherit_dead_link() {
        let mut w = World::new();
        w.dwm(0x100, 0x55, R10G10B10A2, 12, T0);
        w.state.annotate_window_owner(Hwnd(0x100), Pid(1));
        w.desktop.owners.insert(Hwnd(0x100), Pid(1));
        assert_eq!(w.resolve(0x100, 1, T0).mode, Hdr10);
        w.desktop.owners.insert(Hwnd(0x100), Pid(2)); // same handle value, new window
        assert_eq!(w.resolve(0x100, 2, T0).mode, Unknown);
    }

    #[test]
    fn conflicts_are_reported() {
        let mut w = World::new();
        w.create(100, 0xA, R10G10B10A2, false, 0x500, T0).color_space(100, 0xA, 12, T0);
        w.dwm(0x500, 0x1, B8G8R8A8, 0, T0);
        let v = w.resolve(0x500, 100, T0);
        assert_eq!(v.mode, Hdr10);
        assert_eq!(v.others, vec![(Source::Dwm, Sdr)]);
        assert!(v.to_string().contains("CONFLICT DWM=SDR"), "{v}");
    }

    #[test]
    fn playing_video_survives_a_much_larger_idle_page() {
        // YouTube's default player on a maximized 3440x1440 window, as recorded: 38% of the page's area.
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 1, B8G8R8A8, false, 0, (3440, 1440), T0).present(20, 1, T0);
        w.create_video(20, 2, R10G10B10A2, (1840, 1036), at(1.0)).color_space(20, 2, 12, at(1.0));
        w.present(20, 2, at(5.0));
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, Hdr10);
    }

    #[test]
    fn thumbnail_preview_video_does_not_outvote_the_page() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 1, B8G8R8A8, false, 0, (3440, 1440), T0).present(20, 1, at(5.0));
        w.create_video(20, 2, R10G10B10A2, (360, 202), at(1.0)).color_space(20, 2, 12, at(1.0));
        w.present(20, 2, at(5.0));
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, Sdr);
    }

    #[test]
    fn hdr_video_outranks_a_wide_gamut_page_that_presented_later() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.create_sized(20, 1, FP16, false, 0, (1920, 1080), T0);
        w.create_video(20, 2, R10G10B10A2, (1328, 748), at(1.0)).color_space(20, 2, 12, at(1.0));
        w.present(20, 2, at(4.9)).present(20, 1, at(5.0));
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, Hdr10);
        // Once the video is gone, the page is what is left: wide gamut, with nothing decoding.
        w.at(at(6.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 2) });
        assert_eq!(w.resolve(0x100, 10, at(6.0)).mode, WideColor);
    }

    /// Brave maximized on the 3440x1440 display, as recorded: pid 10 owns window 0x100 and pid 20 is its
    /// GPU process. Chromium drops the page swapchain while a video is on top of the page.
    fn brave_window() -> World {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.desktop.client_sizes.insert(Hwnd(0x100), (3440, 1438));
        w
    }

    #[test]
    fn hover_preview_is_measured_against_the_window() {
        // With the page swapchain gone, the 706x396 preview is the largest surface left.
        let mut w = brave_window();
        w.create_sized(20, 1, B8G8R8A8, false, 0, (768, 23), T0).present(20, 1, at(1.0)); // status bubble
        w.create_video(20, 2, R10G10B10A2, (706, 396), T0).color_space(20, 2, 12, T0).present(20, 2, at(1.0));
        let v = w.resolve(0x100, 10, at(1.0));
        assert_eq!(v.mode, Sdr, "{v}");
    }

    #[test]
    fn player_and_theater_mode_count_in_a_maximized_window() {
        for size in [(1840, 1036), (2052, 1154), (2560, 1440)] {
            let mut w = brave_window();
            w.create_video(20, 2, R10G10B10A2, size, T0).color_space(20, 2, 12, T0).present(20, 2, at(1.0));
            assert_eq!(w.resolve(0x100, 10, at(1.0)).mode, Hdr10, "{size:?}");
        }
    }

    #[test]
    fn paused_video_keeps_the_window_hdr_while_another_window_presents() {
        let mut w = brave_window();
        // The page of a second Brave window, unbound like every composition swapchain.
        w.create_sized(20, 1, B8G8R8A8, false, 0, (1920, 1078), T0);
        w.create_video(20, 2, R10G10B10A2, (1840, 1036), T0).color_space(20, 2, 12, T0).present(
            20,
            2,
            at(1.0),
        );
        for t in [5.0, 60.0] {
            w.present(20, 1, at(t));
            let v = w.resolve(0x100, 10, at(t));
            assert_eq!(v.mode, Hdr10, "{v}");
        }
        // Leaving the video destroys its swapchain.
        w.at(at(61.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 2) });
        assert_eq!(w.resolve(0x100, 10, at(61.0)).mode, Sdr);
    }

    #[test]
    fn small_embed_leaves_the_page_in_charge() {
        let mut w = World::new();
        w.desktop.children.insert(Pid(10), vec![Pid(20)]);
        w.desktop.client_sizes.insert(Hwnd(0x100), (1920, 1078));
        w.create_sized(20, 1, B8G8R8A8, false, 0, (1920, 1078), T0).present(20, 1, at(1.0));
        w.create_video(20, 2, R10G10B10A2, (640, 360), T0).color_space(20, 2, 12, T0).present(20, 2, at(1.0));
        assert_eq!(w.resolve(0x100, 10, at(1.0)).mode, Sdr);
    }

    #[test]
    fn a_store_trailer_in_a_seventh_of_steams_window_leaves_the_page_in_charge() {
        // Steam's client, as recorded: its store pages are Chromium, drawn by its GPU process, in a
        // 1930x1187 window, with 8-bit video decoding (which the service does not report). RTX Video HDR
        // made a 780x438 trailer HDR10: 15% of the window. The page was SDR then, and FP16 for wide color
        // a second before.
        for (format, color_space, page) in [(B8G8R8A8, 0, Sdr), (FP16, 1, WideColor)] {
            let mut w = World::new();
            w.desktop.children.insert(Pid(10), vec![Pid(20)]);
            w.desktop.client_sizes.insert(Hwnd(0x100), (1930, 1187));
            w.create_sized(20, 1, format, false, 0, (1930, 1187), T0).color_space(20, 1, color_space, T0);
            w.create_video(20, 2, R10G10B10A2, (780, 438), at(1.0)).color_space(20, 2, 12, at(1.0));
            w.present(20, 1, at(1.0)).present(20, 2, at(1.0)).present(20, 2, at(1.5));
            let v = w.resolve(0x100, 10, at(1.5));
            assert_eq!(v.mode, page, "{v}");
            let Evidence::Dxgi { swapchain, .. } = &v.evidence else { panic!("{v}") };
            assert_eq!(swapchain.key, SwapChainKey::new(20, 1), "{v}");
        }
    }

    /// [`brave_window`] plus two more Brave windows, as recorded: one beside it showing the New Tab
    /// page (FP16 for its wide-gamut background photo), one on an SDR display.
    fn three_brave_windows() -> World {
        let mut w = brave_window();
        w.desktop.windows.insert(Pid(10), vec![Hwnd(0x100), Hwnd(0x200), Hwnd(0x300)]);
        w.desktop.client_sizes.insert(Hwnd(0x200), (1770, 1079));
        w.desktop.client_sizes.insert(Hwnd(0x300), (1920, 1078));
        w.create_sized(20, 2, FP16, false, 0, (1770, 1079), T0).present(20, 2, at(1.0));
        w.create_sized(20, 3, B8G8R8A8, false, 0, (1920, 1078), T0).present(20, 3, at(1.0));
        w
    }

    #[test]
    fn another_browser_windows_page_does_not_speak_for_this_one() {
        // This window's YouTube page is SDR. Composition swapchains are unbound, so the other windows'
        // pages are candidates too and only their sizes tell them apart.
        let mut w = three_brave_windows();
        w.create_sized(20, 1, B8G8R8A8, false, 0, (3440, 1438), T0).present(20, 1, at(1.0));
        // Everything idle.
        let v = w.resolve(0x100, 10, at(10.0));
        assert_eq!(v.mode, Sdr, "{v}");
        // Only this window's page presenting counts as this window presenting.
        w.present(20, 3, at(20.0));
        assert_eq!(w.resolve(0x100, 10, at(20.0)).mode, Sdr);
    }

    #[test]
    fn other_windows_pages_are_ignored_while_this_page_is_not_a_swapchain() {
        // Chromium draws the page into a DirectComposition surface (no swapchain) while a video overlay
        // is up and for a while after: nothing is known about this window's page then.
        let w = three_brave_windows();
        assert_eq!(w.resolve(0x100, 10, at(10.0)).mode, Unknown);
    }

    #[test]
    fn a_page_of_no_known_window_is_kept() {
        // Mid-resize the page swapchain lags the window, matching no window at all.
        let mut w = three_brave_windows();
        w.create_sized(20, 1, FP16, false, 0, (3000, 1300), T0).present(20, 1, at(5.0));
        assert_eq!(w.resolve(0x100, 10, at(5.0)).mode, WideColor);
    }

    #[test]
    fn another_window_of_the_same_size_cannot_be_told_apart() {
        let mut w = three_brave_windows();
        w.desktop.client_sizes.insert(Hwnd(0x200), (3440, 1438));
        w.create_sized(20, 4, FP16, false, 0, (3440, 1438), T0).present(20, 4, at(1.0));
        assert_eq!(w.resolve(0x100, 10, at(1.0)).mode, WideColor);
    }

    #[test]
    fn swapchains_bound_to_the_window_are_kept_whatever_their_size() {
        // A game rendering 1920x1080 into a 3440x1440 window, beside an idle window-sized swapchain.
        let mut w = World::new();
        w.desktop.client_sizes.insert(Hwnd(0x100), (3440, 1440));
        w.create_sized(10, 1, R10G10B10A2, false, 0x100, (1920, 1080), T0).color_space(10, 1, 12, T0);
        w.create_sized(10, 2, B8G8R8A8, false, 0x100, (3440, 1440), T0);
        w.present(10, 1, at(10.0));
        assert_eq!(w.resolve(0x100, 10, at(10.0)).mode, Hdr10);
    }

    #[test]
    fn another_windows_swapchain_does_not_overrule_this_windows_dwm_surface() {
        // One app, two windows on two displays: HDR in 0x100, SDR in 0x200.
        let mut w = World::new();
        w.create(10, 1, FP16, false, 0x100, T0).present(10, 1, T0);
        w.dwm(0x200, 0x55, B8G8R8A8, 0, T0);
        let v = w.resolve(0x200, 10, T0);
        assert_eq!((v.mode, v.source), (Sdr, Source::Dwm), "{v}");
    }

    #[test]
    fn window_with_no_evidence_takes_after_the_apps_other_windows() {
        // A dialog of an HDR app, with no swapchain or DWM surface of its own.
        let mut w = World::new();
        w.create(10, 1, FP16, false, 0x100, T0).present(10, 1, T0);
        let v = w.resolve(0x200, 10, T0);
        assert_eq!(v.mode, ScRgb);
        assert!(matches!(v.evidence, Evidence::Dxgi { matched_by: MatchedBy::OtherWindow, .. }), "{v}");
        assert!(v.to_string().contains("other-window"), "{v}");
    }

    #[test]
    fn a_small_video_bound_to_the_window_is_not_taken_up_again_as_another_windows() {
        // A 640x360 HDR video bound to the window, about a twentieth of it: too small to speak for the
        // window, so it does not come back as what the app's other windows show. Nothing else is known
        // about the window (once a swapchain is bound to it, its process's unbound ones are not
        // candidates, the SDR page among them), and unknown counts as SDR.
        for with_page in [false, true] {
            let mut w = brave_window();
            if with_page {
                w.create(20, 1, B8G8R8A8, false, 0, T0).present(20, 1, at(1.0));
            }
            let desc = SwapChainDesc {
                hwnd: Some(Hwnd(0x100)),
                format: R10G10B10A2,
                width: 640,
                height: 360,
                flags: SwapChainDesc::FULLSCREEN_VIDEO,
                auto_hdr: false,
            };
            let key = SwapChainKey::new(10, 2);
            w.at(T0, Observation::SwapChainCreated { key, desc, rundown: false });
            w.color_space(10, 2, 12, T0).present(10, 2, at(1.0));
            let v = w.resolve(0x100, 10, at(1.0));
            assert_eq!(v.mode, Unknown, "with the page: {with_page}; {v}");
            // Another window of the app still speaks for a window nothing is known about.
            w.create(10, 3, FP16, false, 0x200, at(2.0)).present(10, 3, at(2.0));
            let v = w.resolve(0x100, 10, at(2.0));
            assert_eq!(v.mode, ScRgb, "with the page: {with_page}; {v}");
            assert!(matches!(v.evidence, Evidence::Dxgi { matched_by: MatchedBy::OtherWindow, .. }), "{v}");
        }
    }

    #[test]
    #[ignore = "known limitation: an unbound video swapchain cannot be tied to its window yet"]
    fn paused_hdr_video_in_one_window_does_not_claim_another() {
        // Two windows of one browser share a GPU process, and a video swapchain names no window, so a
        // video that outlives being covered is read as the front window's too. Recorded: Chromium
        // destroys a covered video within half a second while it plays but keeps a paused one; Firefox
        // keeps it either way. The mistake is the safe one: the front window is left uncorrected.
        //
        // Sizes cannot settle it: a new browser window opens at the size of the one it came from. Nor
        // can "the window in front when the video was created": a background window's video can start
        // or be rebuilt while another window has focus, and focus changes arrive late.
        //
        // A fix may bind a video to a window only on corroboration, and must leave it unbound otherwise:
        // the window was in front, its page swapchain was destroyed as the video appeared (both engines
        // drop a window's page swapchain when its video overlay starts), and the other window's page
        // swapchain was created later while that window was in front. A video recreated after its
        // window is uncovered has no paired page destroy, so it stays unbound.
        //
        // Cases any attempt has to keep right: a video that starts or is rebuilt in one window while the
        // other has focus, which is then focused; focus delivered late; another app in front; a window
        // handle reused by the same process; swapchains known only from the session rundown; a
        // reconnect to the service. The binding is tray-side state, not a `SwapChain` field (the wire
        // format is positional), and a fixture for it needs focus lines and assertions on both windows.
        let mut w = brave_window();
        w.desktop.windows.insert(Pid(10), vec![Hwnd(0x100), Hwnd(0x200)]);
        w.desktop.client_sizes.insert(Hwnd(0x200), (1200, 800));
        w.create_video(20, 1, R10G10B10A2, (2560, 1440), T0).color_space(20, 1, 12, T0);
        w.present(20, 1, at(1.0));
        w.create_sized(20, 2, B8G8R8A8, false, 0, (1200, 800), T0).present(20, 2, at(60.0));
        w.dwm(0x200, 0x55, B8G8R8A8, 0, at(60.0));
        assert_eq!(w.resolve(0x100, 10, at(60.0)).mode, Hdr10);
        let v = w.resolve(0x200, 10, at(60.0));
        assert_eq!(v.mode, Sdr, "{v}");
    }

    /// A chat app (Electron) maximized: pid 30 owns window 0x300 and pid 40 is its GPU process.
    fn chat_window() -> World {
        let mut w = World::new();
        w.desktop.children.insert(Pid(30), vec![Pid(40)]);
        w.desktop.client_sizes.insert(Hwnd(0x300), (3440, 1438));
        w
    }

    #[test]
    fn a_wide_gamut_image_with_no_video_decoded_is_wide_color() {
        // A screenshot taken on a Mac (Display P3) in a chat: Chromium flips the page to scRGB and back.
        let mut w = chat_window();
        w.create_sized(40, 1, B8G8R8A8, false, 0, (3440, 1438), T0).present(40, 1, T0);
        assert_eq!(w.resolve(0x300, 30, T0).mode, Sdr);
        w.at(at(1.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(40, 1) });
        w.create_sized(40, 2, FP16, false, 0, (3440, 1438), at(1.0)).present(40, 2, at(1.0));
        let v = w.resolve(0x300, 30, at(1.0));
        assert_eq!(v.mode, WideColor, "{v}");
        assert!(!v.mode.is_hdr());
    }

    /// [`brave_window`] with an HDR video starting: decoding (P010) at 10 s, the page recreated in scRGB
    /// 0.9 s later, playing until 20 s.
    fn brave_playing_hdr_video() -> World {
        let mut w = brave_window();
        w.create_sized(20, 1, B8G8R8A8, false, 0, (3440, 1438), T0).present(20, 1, T0);
        w.decoding(20, 10.0, 10.5);
        w.at(at(10.9), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 1) });
        w.create_sized(20, 2, FP16, false, 0, (3440, 1438), at(10.9)).present(20, 2, at(10.9));
        w.decoding(20, 11.0, 20.0).present(20, 2, at(20.0));
        w
    }

    #[test]
    fn hdr_video_drawn_into_the_page_is_browser_hdr() {
        let w = brave_playing_hdr_video();
        assert_eq!(w.resolve(0x100, 10, at(10.9)).mode, BrowserHdr);
        let v = w.resolve(0x100, 10, at(20.0));
        assert_eq!((v.mode, v.source), (BrowserHdr, Source::Dxgi), "{v}");
    }

    #[test]
    fn paused_hdr_video_stays_browser_hdr() {
        // Paused at 20 s: the decoder stays, no frames, the page stays and stops presenting.
        let w = brave_playing_hdr_video();
        for t in [25.0, 600.0] {
            assert_eq!(w.resolve(0x100, 10, at(t)).mode, BrowserHdr, "{t} s");
        }
    }

    #[test]
    fn paused_hdr_video_survives_fullscreen_recreating_the_page() {
        let mut w = brave_playing_hdr_video();
        // Fullscreen while paused: a new page swapchain at the display's size, 0.4 s later.
        w.at(at(60.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 2) });
        w.create_sized(20, 3, FP16, false, 0, (3440, 1440), at(60.4)).present(20, 3, at(60.4));
        w.desktop.client_sizes.insert(Hwnd(0x100), (3440, 1440));
        assert_eq!(w.resolve(0x100, 10, at(60.4)).mode, BrowserHdr);
        assert_eq!(w.resolve(0x100, 10, at(300.0)).mode, BrowserHdr);
    }

    #[test]
    fn sdr_video_on_a_wide_gamut_page_is_wide_color() {
        // An 8-bit (NV12) video playing on a page that is in scRGB for a P3 photo, its video swapchain
        // too small to speak for the window. The service does not report 8-bit decoding.
        let mut w = brave_window();
        w.create_sized(20, 1, FP16, false, 0, (3440, 1438), T0).present(20, 1, at(10.0));
        w.create_video(20, 2, Format::NV12, (400, 225), T0).color_space(20, 2, 8, T0).present(
            20,
            2,
            at(10.0),
        );
        assert_eq!(w.resolve(0x100, 10, at(10.0)).mode, WideColor);
    }

    #[test]
    fn hdr_video_in_one_browser_does_not_make_another_apps_page_browser_hdr() {
        let mut w = brave_playing_hdr_video();
        w.desktop.children.insert(Pid(30), vec![Pid(40)]);
        w.create_sized(40, 1, FP16, false, 0, (1920, 1080), at(15.0)).present(40, 1, at(15.0));
        assert_eq!(w.resolve(0x100, 10, at(15.0)).mode, BrowserHdr);
        assert_eq!(w.resolve(0x300, 30, at(15.0)).mode, WideColor);
    }

    #[test]
    fn a_page_back_in_sdr_ends_the_hdr_video() {
        let mut w = brave_playing_hdr_video();
        // Left the video for another page: the page goes back to 8-bit and decoding stops.
        w.at(at(20.5), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 2) });
        w.create_sized(20, 3, B8G8R8A8, false, 0, (3440, 1438), at(20.5)).present(20, 3, at(20.5));
        assert_eq!(w.resolve(0x100, 10, at(20.5)).mode, Sdr);
        // A wide-gamut photo a minute later is just that.
        w.at(at(80.0), Observation::SwapChainDestroyed { key: SwapChainKey::new(20, 3) });
        w.create_sized(20, 4, FP16, false, 0, (3440, 1438), at(80.0)).present(20, 4, at(80.0));
        assert_eq!(w.resolve(0x100, 10, at(80.0)).mode, WideColor);
    }

    #[test]
    fn a_parent_swapchain_of_another_window_does_not_hide_the_gpu_process() {
        // The browser process presents a page for its other window; the video is in the GPU process.
        let mut w = brave_window();
        w.desktop.windows.insert(Pid(10), vec![Hwnd(0x100), Hwnd(0x200)]);
        w.desktop.client_sizes.insert(Hwnd(0x200), (1200, 800));
        w.create_sized(10, 1, B8G8R8A8, false, 0, (1200, 800), T0).present(10, 1, T0);
        w.create_video(20, 2, R10G10B10A2, (1840, 1036), T0).color_space(20, 2, 12, T0);
        w.present(20, 2, at(1.0));
        let v = w.resolve(0x100, 10, at(1.0));
        assert_eq!(v.mode, Hdr10, "{v}");
    }
}
