//! The presentation state folded from observations: swapchains, DWM surfaces and window links.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    ColorSpace, Format, FormatKind, Hwnd, MonoTime, Observation, Pid, PresentationMode, Stamped, SurfaceLuid,
    SwapChainDesc, SwapChainKey,
};

/// How recently a swapchain must have presented to count as on screen. Stream compaction forwards
/// presents about once a second, so this stays comfortably above that.
const ACTIVITY_WINDOW: Duration = Duration::from_secs(3);

/// Whether a swapchain's whole life was observed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum History {
    /// Created while we were watching, so a missing `SetColorSpace1` means the DXGI default color space.
    Complete,
    /// Existed before the session (rundown) or first seen mid-life: anything set before is unknown.
    PreSession,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SwapChain {
    pub key: SwapChainKey,
    pub desc: SwapChainDesc,
    pub color_space: Option<ColorSpace>,
    /// When [`color_space`](Self::color_space) was set. The newest one holds, whatever order the events
    /// arrive in.
    pub color_space_at: Option<MonoTime>,
    /// When the start event was logged, if it has been seen: the newest one's, where an address was used
    /// again. A rundown is not one.
    pub started: Option<MonoTime>,
    /// The earliest time its start, a rundown or a present shows it existed. Not a color space: one can
    /// be set inside `CreateSwapChain`, before the start event is logged (see [`Self::predates`]).
    pub existed_at: Option<MonoTime>,
    pub first_seen: MonoTime,
    pub last_present: Option<MonoTime>,
    pub presents: u64,
}

impl SwapChain {
    fn placeholder(key: SwapChainKey, t: MonoTime) -> Self {
        Self {
            key,
            desc: SwapChainDesc::UNKNOWN,
            color_space: None,
            color_space_at: None,
            started: None,
            existed_at: None,
            first_seen: t,
            last_present: None,
            presents: 0,
        }
    }

    /// Whether its whole life was observed: its start was seen.
    #[must_use]
    pub const fn history(&self) -> History {
        if self.started.is_some() { History::Complete } else { History::PreSession }
    }

    /// Whether only a `SetColorSpace1` or a present made it, so far: no start or rundown described it.
    fn is_placeholder(&self) -> bool {
        self.desc.format == Format::UNKNOWN && self.started.is_none()
    }

    /// Whether this holds evidence of a swapchain gone before one created at `t`, so a start at `t`
    /// with the same key is a new swapchain at a recycled address, and the old one's destroy event
    /// was lost: a start, rundown or present stamped before `t` ([`Self::existed_at`]).
    ///
    /// Anything stamped at `t` or later is the new swapchain's, delivered ahead of its start: an
    /// address is only reused once the swapchain at it is gone. So is a color space with nothing else
    /// before `t`: Auto HDR sets one inside `CreateSwapChain`, just before the start event is logged.
    fn predates(&self, t: MonoTime) -> bool {
        self.existed_at.is_some_and(|existed| existed < t)
    }

    /// Notes that it existed at `t`. Returns whether that is earlier than anything held showed.
    fn existed(&mut self, t: MonoTime) -> bool {
        let earlier = self.existed_at.is_none_or(|existed| t < existed);
        if earlier {
            self.existed_at = Some(t);
        }
        earlier
    }

    /// The mode DXGI is certain of, or `None` when the color space may have been set before we watched.
    #[must_use]
    pub fn definitive_mode(&self) -> Option<PresentationMode> {
        let mode = match (self.color_space, self.history()) {
            (Some(cs), _) => cs.mode().refine(self.desc.format),
            (None, History::PreSession) => return None,
            // Never called SetColorSpace1: DXGI's default is G10 for FP16 swapchains, G22 otherwise.
            (None, History::Complete) if self.desc.format.kind() == FormatKind::Fp16 => {
                PresentationMode::ScRgb
            }
            (None, History::Complete) => PresentationMode::Sdr,
        };
        Some(if self.auto_hdr_converts(mode) { PresentationMode::AutoHdr } else { mode })
    }

    /// Whether Auto HDR is what makes this swapchain's output HDR, given the `mode` its color space says.
    ///
    /// DXGI attaches Auto HDR when the swapchain is created and sets the color space the conversion
    /// presents in: G10 for an 8-bit swapchain, which no app could mean, but HDR10 for a 10-bit one, which
    /// is what a game presenting HDR10 itself sets too. With Auto HDR attached the output is the
    /// conversion's, unless the app has said it presents HDR itself:
    ///
    /// - by setting an HDR color space of its own. Whether DXGI goes on converting then has not been
    ///   recorded: an app that asks for HDR is taken at its word, as it is where DXGI's events say nothing.
    /// - by its format. An FP16 swapchain is scRGB with no call for the app to make, so nothing would show
    ///   that it presents HDR itself.
    fn auto_hdr_converts(&self, mode: PresentationMode) -> bool {
        let own_hdr = self.own_color_space() && mode.is_native_hdr();
        self.desc.auto_hdr && !own_hdr && self.desc.format.kind() != FormatKind::Fp16
    }

    /// Takes in what a start event logged at `t` says of the swapchain, or a rundown's event.
    fn describe(&mut self, desc: SwapChainDesc, rundown: bool, t: MonoTime) -> Effect {
        if self.is_of_one_before(t) {
            return Effect::Ignored;
        }
        // A new swapchain at the address of one whose destroy event was lost: nothing the old one did
        // says anything about it (see `predates`), but for a color space set after this start.
        if !rundown && self.predates(t) {
            let (color_space, color_space_at) = self.color_space_after(t).unzip();
            *self = Self {
                desc,
                color_space,
                color_space_at,
                started: Some(t),
                existed_at: Some(t),
                ..Self::placeholder(self.key, t)
            };
            return Effect::Changed;
        }
        let before = (self.desc, self.started.is_some(), self.own_color_space());
        self.existed(t);
        if rundown {
            self.desc = desc;
        } else {
            // Its start: the whole life was seen, whatever of it arrived first (a SetColorSpace1, a
            // present, the rundown of a session that started just then). A rundown that did was logged
            // after the start, so its description, and any resize since, are the newer.
            if self.is_placeholder() {
                self.desc = desc;
            }
            self.started = Some(t);
        }
        Effect::changed_if((self.desc, self.started.is_some(), self.own_color_space()) != before)
    }

    /// Whether an event stamped `t` is of the swapchain that was at this address before the one held,
    /// delivered late: its start, rundown, resize or destroy. One of the held swapchain's own comes after
    /// its start.
    fn is_of_one_before(&self, t: MonoTime) -> bool {
        self.started.is_some_and(|started| t < started)
    }

    /// The color space held and when it was set, if that was after `t`. The swapchain that was here at `t`
    /// is known to be gone, so it is one the app set on the next at this address, delivered ahead of that
    /// one's start.
    fn color_space_after(&self, t: MonoTime) -> Option<(ColorSpace, MonoTime)> {
        self.color_space.zip(self.color_space_at).filter(|&(_, set)| set > t)
    }

    /// Whether the app set [`color_space`](Self::color_space) itself.
    ///
    /// DXGI sets Auto HDR's inside `CreateSwapChain`, so before it logs the start event, and the app can
    /// only set one after. The events' own times say which: they arrive in either order. A swapchain
    /// known only from a rundown was created before anything seen, so a color space seen set on it is the
    /// app's.
    fn own_color_space(&self) -> bool {
        self.color_space_at.is_some_and(|set| self.started.is_none_or(|started| set > started))
    }

    /// Best guess from the format alone, for swapchains that predate the session.
    #[must_use]
    pub fn tentative_mode(&self) -> PresentationMode {
        match self.desc.format.kind() {
            // FP16 presentation only supports G10/P709 in practice.
            FormatKind::Fp16 => PresentationMode::ScRgb,
            // 8-bit swapchains cannot carry PQ.
            FormatKind::Bpc8 => PresentationMode::Sdr,
            // 10-bit: SDR or HDR10, decided by a SetColorSpace1 we did not see.
            _ => PresentationMode::Unknown,
        }
    }

    #[must_use]
    pub fn area(&self) -> u64 {
        u64::from(self.desc.width) * u64::from(self.desc.height)
    }

    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.desc.width, self.desc.height)
    }

    /// Whether it counts as on screen at `now`: it presented within [`ACTIVITY_WINDOW`].
    #[must_use]
    pub fn presenting_at(&self, now: MonoTime) -> bool {
        self.last_present.is_some_and(|t| now.saturating_since(t) <= ACTIVITY_WINDOW)
    }
}

impl fmt::Display for SwapChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sc={} fmt={}", self.key, self.desc.format)?;
        match (self.color_space, self.history()) {
            (Some(cs), _) => write!(f, " cs={cs}")?,
            (None, History::Complete) => f.write_str(" cs=<default>")?,
            (None, History::PreSession) => f.write_str(" cs=<pre-session>")?,
        }
        write!(f, " {}x{}", self.desc.width, self.desc.height)?;
        if self.desc.flags != 0 {
            write!(f, " flags={:#x}", self.desc.flags)?;
        }
        if self.desc.auto_hdr {
            f.write_str(" auto-hdr")?;
            if self.color_space.is_some() {
                f.write_str(if self.own_color_space() { " cs-by=app" } else { " cs-by=dxgi" })?;
            }
        }
        match self.desc.hwnd {
            Some(hwnd) => write!(f, " hwnd={hwnd}"),
            None => f.write_str(" composition"),
        }
    }
}

/// DWM's view of one composition surface.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DwmSurface {
    pub luid: SurfaceLuid,
    pub format: Format,
    pub color_space: ColorSpace,
    pub last_seen: MonoTime,
}

/// The surface DWM most recently consumed windowed flips from for a window.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DwmWindowLink {
    pub hwnd: Hwnd,
    pub surface: SurfaceLuid,
    pub last_seen: MonoTime,
    /// The window's owner when the link was first seen, if the consumer could look it up. Guards against
    /// a recycled window handle inheriting a dead window's link.
    pub owner: Option<Pid>,
}

/// What applying an observation did, used for change logging and stream compaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect {
    /// Nothing tracked was affected (e.g. destroying a swapchain we never saw).
    Ignored,
    /// Only liveness moved: another present by a swapchain still on screen, the same DWM attributes again.
    Refreshed,
    /// Something a verdict can depend on changed.
    Changed,
}

impl Effect {
    fn changed_if(changed: bool) -> Self {
        if changed { Self::Changed } else { Self::Refreshed }
    }
}

/// How long a destroy is remembered. ETW delivers what was logged across a few flushes out of order;
/// this is far longer.
const DESTROY_MEMORY: Duration = Duration::from_secs(10);

/// Everything the detector knows. Single-owner: wrap it in a lock if several threads need it.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(from = "Snapshot", into = "Snapshot")]
pub struct PresentationState {
    swapchains: HashMap<SwapChainKey, SwapChain>,
    surfaces: HashMap<SurfaceLuid, DwmSurface>,
    windows: HashMap<Hwnd, DwmWindowLink>,
    /// When the newest destroy seen at each address was logged, for [`DESTROY_MEMORY`]: whatever was
    /// logged there before it is of a swapchain known to be gone, however late it arrives. Not sent to
    /// clients: what it turns away is never forwarded.
    destroyed: HashMap<SwapChainKey, MonoTime>,
}

impl PresentationState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, stamped: &Stamped) -> Effect {
        let t = stamped.time;
        if let Some(key) = stamped.observation.swapchain()
            && self.destroyed.get(&key).is_some_and(|&gone| t <= gone)
        {
            return Effect::Ignored;
        }
        match stamped.observation {
            Observation::SwapChainCreated { key, desc, rundown } => {
                let (sc, inserted) = self.swapchain_or_placeholder(key, t);
                let effect = sc.describe(desc, rundown, t);
                if inserted { Effect::Changed } else { effect }
            }
            Observation::SwapChainDestroyed { key } => self.destroy(key, t),
            Observation::ColorSpaceSet { key, color_space } => {
                let (sc, inserted) = self.swapchain_or_placeholder(key, t);
                // One set before the one held, delivered after it.
                if sc.color_space_at.is_some_and(|held| t < held) {
                    return Effect::Ignored;
                }
                let before = (sc.color_space, sc.own_color_space());
                sc.color_space = Some(color_space);
                sc.color_space_at = Some(t);
                Effect::changed_if(inserted || (sc.color_space, sc.own_color_space()) != before)
            }
            Observation::BuffersResized { key, format, width, height, auto_hdr } => {
                // One delivered ahead of its swapchain's start or rundown is lost: their description
                // replaces it.
                let Some(sc) = self
                    .swapchains
                    .get_mut(&key)
                    .filter(|sc| !sc.is_placeholder() && !sc.is_of_one_before(t))
                else {
                    return Effect::Ignored;
                };
                let before = sc.desc;
                if format != Format::UNKNOWN {
                    sc.desc.format = format;
                }
                if width != 0 {
                    sc.desc.width = width;
                }
                if height != 0 {
                    sc.desc.height = height;
                }
                if let Some(auto_hdr) = auto_hdr {
                    sc.desc.auto_hdr = auto_hdr;
                }
                Effect::changed_if(sc.desc != before)
            }
            Observation::Presented { key } => {
                let (sc, inserted) = self.swapchain_or_placeholder(key, t);
                // Going from idle to presenting changes which swapchains count as on screen: the first
                // present, and the first after a gap the resolver already counted as idle. One that shows
                // it existed earlier than anything held is a change too: clients, which hear of only
                // about one present a second, decide by it whether a start is of a new swapchain.
                let was_presenting = sc.presenting_at(t);
                let earlier = sc.existed(t);
                sc.last_present = sc.last_present.max(Some(t));
                sc.presents += 1;
                Effect::changed_if(inserted || !was_presenting || earlier)
            }
            Observation::DwmSurface { surface, format, color_space } => {
                let fresh = DwmSurface { luid: surface, format, color_space, last_seen: t };
                match self.surfaces.insert(surface, fresh) {
                    Some(old) => Effect::changed_if(old.format != format || old.color_space != color_space),
                    None => Effect::Changed,
                }
            }
            Observation::DwmWindowFlip { hwnd, surface } => match self.windows.entry(hwnd) {
                Entry::Vacant(v) => {
                    v.insert(DwmWindowLink { hwnd, surface, last_seen: t, owner: None });
                    Effect::Changed
                }
                Entry::Occupied(o) => {
                    let link = o.into_mut();
                    let changed = link.surface != surface;
                    link.surface = surface;
                    link.last_seen = t;
                    Effect::changed_if(changed)
                }
            },
            // A start with leftover state means the PID was recycled and we missed the exit. Events
            // from the new process can race its start event across ETW buffers, so keep anything newer;
            // and so can an exit delivered late, after a new process took the PID.
            Observation::ProcessStarted { pid, .. } | Observation::ProcessExited { pid } => {
                self.forget_process(pid, |sc| sc.first_seen < t)
            }
        }
    }

    fn destroy(&mut self, key: SwapChainKey, t: MonoTime) -> Effect {
        self.destroyed.insert(key, t);
        let Entry::Occupied(mut held) = self.swapchains.entry(key) else {
            return Effect::Ignored;
        };
        let sc = held.get_mut();
        // The end of the one before, delivered after the next one's start: a color space set before it
        // was the one before's, though it arrived when the next one was held.
        if sc.is_of_one_before(t) {
            if sc.color_space_at.is_some_and(|set| set <= t) {
                (sc.color_space, sc.color_space_at) = (None, None);
                return Effect::Changed;
            }
            return Effect::Ignored;
        }
        match sc.color_space_after(t) {
            Some((color_space, set)) => {
                *sc = SwapChain {
                    color_space: Some(color_space),
                    color_space_at: Some(set),
                    ..SwapChain::placeholder(key, set)
                };
            }
            None => drop(held.remove()),
        }
        Effect::Changed
    }

    fn swapchain_or_placeholder(&mut self, key: SwapChainKey, t: MonoTime) -> (&mut SwapChain, bool) {
        match self.swapchains.entry(key) {
            Entry::Occupied(o) => (o.into_mut(), false),
            Entry::Vacant(v) => (v.insert(SwapChain::placeholder(key, t)), true),
        }
    }

    fn forget_process(&mut self, pid: Pid, mut stale: impl FnMut(&SwapChain) -> bool) -> Effect {
        let before = self.swapchains.len();
        self.swapchains.retain(|k, sc| k.pid != pid || !stale(sc));
        if self.swapchains.len() == before { Effect::Ignored } else { Effect::Changed }
    }

    /// Records who owned `hwnd` when its DWM link appeared (first writer wins).
    pub fn annotate_window_owner(&mut self, hwnd: Hwnd, owner: Pid) {
        if let Some(link) = self.windows.get_mut(&hwnd) {
            link.owner.get_or_insert(owner);
        }
    }

    /// Drops the DWM link of `hwnd`, a window that is gone.
    pub fn forget_window(&mut self, hwnd: Hwnd) {
        self.windows.remove(&hwnd);
    }

    /// Drops window links `keep_window` rejects, then surfaces no link references that DWM has not
    /// reported for `surface_max_age`, and destroys older than [`DESTROY_MEMORY`].
    ///
    /// Window links are deliberately not age-limited by default: DWM only reports a window while it
    /// composes it (launch, alt-tab), and goes quiet for exactly the fullscreen games we care about.
    pub fn prune(
        &mut self,
        now: MonoTime,
        surface_max_age: Duration,
        mut keep_window: impl FnMut(&DwmWindowLink) -> bool,
    ) {
        self.destroyed.retain(|_, &mut gone| now.saturating_since(gone) <= DESTROY_MEMORY);
        self.windows.retain(|_, link| keep_window(link));
        let windows = &self.windows;
        self.surfaces.retain(|luid, s| {
            now.saturating_since(s.last_seen) <= surface_max_age
                || windows.values().any(|w| w.surface == *luid)
        });
    }

    pub fn swapchains(&self) -> impl Iterator<Item = &SwapChain> {
        self.swapchains.values()
    }

    #[must_use]
    pub fn swapchain(&self, key: SwapChainKey) -> Option<&SwapChain> {
        self.swapchains.get(&key)
    }

    #[must_use]
    pub fn surface(&self, luid: SurfaceLuid) -> Option<&DwmSurface> {
        self.surfaces.get(&luid)
    }

    pub fn window_links(&self) -> impl Iterator<Item = &DwmWindowLink> {
        self.windows.values()
    }

    #[must_use]
    pub fn window_link(&self, hwnd: Hwnd) -> Option<&DwmWindowLink> {
        self.windows.get(&hwnd)
    }
}

/// Wire form: plain lists, since every key is also inside its value.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    swapchains: Vec<SwapChain>,
    surfaces: Vec<DwmSurface>,
    windows: Vec<DwmWindowLink>,
}

impl From<PresentationState> for Snapshot {
    fn from(s: PresentationState) -> Self {
        Self {
            swapchains: s.swapchains.into_values().collect(),
            surfaces: s.surfaces.into_values().collect(),
            windows: s.windows.into_values().collect(),
        }
    }
}

impl From<Snapshot> for PresentationState {
    fn from(s: Snapshot) -> Self {
        Self {
            swapchains: s.swapchains.into_iter().map(|sc| (sc.key, sc)).collect(),
            surfaces: s.surfaces.into_iter().map(|d| (d.luid, d)).collect(),
            windows: s.windows.into_iter().map(|w| (w.hwnd, w)).collect(),
            destroyed: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compact::Compactor;

    const T0: MonoTime = MonoTime::from_ticks(1_000_000_000);
    const KEY: SwapChainKey = SwapChainKey::new(100, 0xA);

    fn at(secs: u64) -> MonoTime {
        T0 + Duration::from_secs(secs)
    }

    fn ms(millis: u64) -> MonoTime {
        T0 + Duration::from_millis(millis)
    }

    fn created(format: Format, rundown: bool) -> Observation {
        let desc = SwapChainDesc { format, width: 3440, height: 1440, ..SwapChainDesc::UNKNOWN };
        Observation::SwapChainCreated { key: KEY, desc, rundown }
    }

    fn apply(s: &mut PresentationState, t: MonoTime, o: Observation) -> Effect {
        s.apply(&Stamped::new(t, o))
    }

    /// A swapchain start with Auto HDR attached or not, as DXGI reports it.
    fn started(format: Format, auto_hdr: bool) -> Observation {
        let desc = SwapChainDesc { format, width: 3440, height: 1440, auto_hdr, ..SwapChainDesc::UNKNOWN };
        Observation::SwapChainCreated { key: KEY, desc, rundown: false }
    }

    fn color_space(color_space: u32) -> Observation {
        Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(color_space) }
    }

    fn mode(s: &PresentationState) -> Option<PresentationMode> {
        s.swapchain(KEY).unwrap().definitive_mode()
    }

    /// The mode after `events` arrive in each possible order: ETW delivers what was logged within one
    /// flush in any order.
    fn modes_in_every_order(events: &[(MonoTime, Observation)]) -> Vec<Option<PresentationMode>> {
        in_every_order(events, mode)
    }

    /// What `f` reads from the state after `events` arrive in each possible order.
    ///
    /// Each order also reaches a client that was connected throughout, through the service's stream
    /// compaction, and the client must end up holding the swapchains a snapshot taken at the end holds:
    /// what a client connecting then would get. Present counts and times are thinned on the way.
    fn in_every_order<T>(events: &[(MonoTime, Observation)], f: impl Fn(&PresentationState) -> T) -> Vec<T> {
        fn orders(n: usize) -> Vec<Vec<usize>> {
            if n == 0 {
                return vec![Vec::new()];
            }
            let shorter = orders(n - 1);
            (0..n)
                .flat_map(|at| {
                    shorter.iter().map(move |o| {
                        let mut o = o.clone();
                        o.insert(at, n - 1);
                        o
                    })
                })
                .collect()
        }
        fn swapchains(s: &PresentationState) -> Vec<SwapChain> {
            let mut all: Vec<SwapChain> = s
                .swapchains()
                .map(|sc| SwapChain { last_present: None, presents: 0, ..sc.clone() })
                .collect();
            all.sort_unstable_by_key(|sc| sc.key);
            all
        }
        orders(events.len())
            .iter()
            .map(|order| {
                let (mut service, mut client, mut compactor) =
                    (PresentationState::new(), PresentationState::new(), Compactor::default());
                for &i in order {
                    let stamped = Stamped::new(events[i].0, events[i].1);
                    if compactor.admit(&stamped, service.apply(&stamped)) {
                        client.apply(&stamped);
                    }
                }
                let snapshot: PresentationState =
                    postcard::from_bytes(&postcard::to_stdvec(&service).unwrap()).unwrap();
                assert_eq!(swapchains(&client), swapchains(&snapshot), "delivered in the order {order:?}");
                f(&service)
            })
            .collect()
    }

    const TEN_BIT: Format = Format::R10G10B10A2_UNORM;

    /// Recorded from a game under Auto HDR: DXGI sets HDR10 inside `CreateSwapChain`, then logs the start
    /// of a 10-bit swapchain with Auto HDR attached. In everything else it reads like a game presenting
    /// HDR10 itself.
    fn auto_hdr_ten_bit() -> PresentationState {
        let mut s = PresentationState::new();
        apply(&mut s, T0, color_space(12));
        apply(&mut s, T0 + Duration::from_millis(3), started(TEN_BIT, true));
        s
    }

    #[test]
    fn auto_hdr_presenting_as_hdr10_is_auto_hdr() {
        let s = auto_hdr_ten_bit();
        assert!(!s.swapchain(KEY).unwrap().own_color_space());
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
        assert!(s.swapchain(KEY).unwrap().to_string().contains(" auto-hdr cs-by=dxgi "), "inspect shows it");

        // The same events from a Windows whose start event does not say: HDR10, as before.
        let mut s = PresentationState::new();
        apply(&mut s, T0, color_space(12));
        apply(&mut s, T0 + Duration::from_millis(3), started(TEN_BIT, false));
        assert_eq!(mode(&s), Some(PresentationMode::Hdr10));
    }

    #[test]
    fn a_game_that_sets_hdr10_itself_is_native() {
        // Recorded from a game presenting HDR10 with Auto HDR on in Windows: the start says nothing is
        // attached, and the game sets the color space 35 ms later.
        let mut s = PresentationState::new();
        apply(&mut s, T0, started(TEN_BIT, false));
        apply(&mut s, T0 + Duration::from_millis(35), color_space(12));
        assert!(s.swapchain(KEY).unwrap().own_color_space());
        assert_eq!(mode(&s), Some(PresentationMode::Hdr10));

        // A game Auto HDR is attached to that then sets an HDR color space of its own is taken at its
        // word, in either encoding.
        for (own, native) in [(12, PresentationMode::Hdr10), (18, PresentationMode::Hlg)] {
            let mut s = auto_hdr_ten_bit();
            assert_eq!(apply(&mut s, at(30), color_space(own)), Effect::Changed);
            assert_eq!(mode(&s), Some(native));
            assert!(s.swapchain(KEY).unwrap().to_string().contains(" auto-hdr cs-by=app "));
        }
    }

    #[test]
    fn whose_color_space_it_is_goes_by_when_it_was_set_not_when_it_arrived() {
        let start = at(1);
        let created = (start, started(TEN_BIT, true));
        let dxgis = (start - Duration::from_millis(3), color_space(12));
        let apps = |cs| (start + Duration::from_millis(35), color_space(cs));

        // DXGI's own alone is the conversion, also when it arrives after the start.
        assert_eq!(modes_in_every_order(&[created, dxgis]), [Some(PresentationMode::AutoHdr); 2]);
        // The app's alone is the app presenting HDR, also when it arrives ahead of the start.
        assert_eq!(modes_in_every_order(&[created, apps(12)]), [Some(PresentationMode::Hdr10); 2]);
        // With both, the app's is the newer and holds, also when DXGI's arrives last.
        assert_eq!(modes_in_every_order(&[created, dxgis, apps(18)]), [Some(PresentationMode::Hlg); 6]);
        assert_eq!(modes_in_every_order(&[created, dxgis, apps(12)]), [Some(PresentationMode::Hdr10); 6]);

        let mut s = PresentationState::new();
        apply(&mut s, apps(18).0, apps(18).1);
        assert_eq!(apply(&mut s, dxgis.0, dxgis.1), Effect::Ignored, "an older one changes nothing");
        assert_eq!(s.swapchain(KEY).unwrap().color_space, Some(ColorSpace(18)));

        // A session that starts as the swapchain is created sees its start and its rundown.
        let Observation::SwapChainCreated { desc, .. } = created.1 else { unreachable!() };
        let rundown = (
            start + Duration::from_millis(5),
            Observation::SwapChainCreated { desc, key: KEY, rundown: true },
        );
        assert_eq!(modes_in_every_order(&[created, dxgis, rundown]), [Some(PresentationMode::AutoHdr); 6]);
        // Until the start arrives the color space reads as the app's, so its arrival is a change.
        let mut s = PresentationState::new();
        apply(&mut s, rundown.0, rundown.1);
        apply(&mut s, dxgis.0, dxgis.1);
        assert_eq!(mode(&s), Some(PresentationMode::Hdr10));
        assert_eq!(apply(&mut s, created.0, created.1), Effect::Changed);
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
    }

    #[test]
    fn what_the_swapchain_that_was_at_an_address_before_did_changes_nothing_when_it_arrives_late() {
        // Its start, rundown, resize and destroy. Not a color space it set: that is stamped before the next
        // one's start, as DXGI's own for the next one is, so times do not tell them apart.
        let presented = Observation::Presented { key: KEY };
        // Auto HDR was attached to the first swapchain. The one created at its address presents HDR itself.
        let (dxgis, first) = ((ms(0), color_space(12)), (ms(3), started(TEN_BIT, true)));

        // The first one's destroy event was lost, and the second is scRGB.
        let second = (ms(60), started(Format::R16G16B16A16_FLOAT, false));
        let modes = modes_in_every_order(&[dxgis, first, (ms(10), presented), second, (ms(70), presented)]);
        assert!(modes.iter().all(|m| m.is_some_and(PresentationMode::is_native_hdr)), "{modes:?}");

        // It was seen, and the app set HDR10 on the second.
        let destroyed = (ms(40), Observation::SwapChainDestroyed { key: KEY });
        let (second, apps) = ((ms(60), started(TEN_BIT, false)), (ms(95), color_space(12)));
        let modes = modes_in_every_order(&[dxgis, first, destroyed, second, apps]);
        assert_eq!(modes, [Some(PresentationMode::Hdr10); 120]);

        // The first one resized, and the second is scRGB.
        let resized = Observation::BuffersResized {
            key: KEY,
            format: TEN_BIT,
            width: 0,
            height: 0,
            auto_hdr: Some(true),
        };
        let scrgb = (ms(60), started(Format::R16G16B16A16_FLOAT, false));
        let modes = modes_in_every_order(&[dxgis, first, (ms(37), resized), destroyed, scrgb]);
        assert!(modes.iter().all(|m| m.is_some_and(PresentationMode::is_native_hdr)), "{modes:?}");

        // The first one was there when the session started, so it is known from its rundown.
        let desc = SwapChainDesc { format: TEN_BIT, auto_hdr: true, ..SwapChainDesc::UNKNOWN };
        let rundown = (ms(5), Observation::SwapChainCreated { key: KEY, desc, rundown: true });
        assert_eq!(modes_in_every_order(&[rundown, destroyed, scrgb]), [Some(PresentationMode::ScRgb); 6]);

        let mut s = PresentationState::new();
        apply(&mut s, second.0, second.1);
        assert_eq!(apply(&mut s, first.0, first.1), Effect::Ignored);
        assert_eq!(apply(&mut s, destroyed.0, destroyed.1), Effect::Ignored);
        assert_eq!(s.swapchain(KEY).unwrap().desc.format, TEN_BIT);
        // The first one's end leaves what the app has already set on the second.
        let mut s = PresentationState::new();
        apply(&mut s, first.0, first.1);
        apply(&mut s, apps.0, apps.1);
        assert_eq!(apply(&mut s, destroyed.0, destroyed.1), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!(
            (sc.color_space, sc.desc, sc.started),
            (Some(ColorSpace(12)), SwapChainDesc::UNKNOWN, None)
        );
    }

    #[test]
    fn an_sdr_color_space_of_the_apps_own_leaves_auto_hdr_converting() {
        let mut s = auto_hdr_ten_bit();
        apply(&mut s, at(30), color_space(0));
        assert!(s.swapchain(KEY).unwrap().own_color_space());
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
        // And one never set at all (the event with DXGI's own was lost).
        let mut s = PresentationState::new();
        apply(&mut s, T0, started(TEN_BIT, true));
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
    }

    #[test]
    fn an_fp16_swapchain_is_native_scrgb_whatever_is_attached() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, started(Format::R16G16B16A16_FLOAT, true));
        assert_eq!(mode(&s), Some(PresentationMode::ScRgb));
        apply(&mut s, at(1), color_space(1));
        assert_eq!(mode(&s), Some(PresentationMode::ScRgb));
    }

    #[test]
    fn a_resize_says_whether_auto_hdr_is_still_attached() {
        let resize = |auto_hdr| Observation::BuffersResized {
            key: KEY,
            format: TEN_BIT,
            width: 0,
            height: 0,
            auto_hdr,
        };
        let mut s = auto_hdr_ten_bit();
        assert_eq!(apply(&mut s, at(1), resize(None)), Effect::Refreshed, "an event that does not say");
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
        assert_eq!(apply(&mut s, at(2), resize(Some(true))), Effect::Refreshed);
        assert_eq!(apply(&mut s, at(3), resize(Some(false))), Effect::Changed);
        assert_eq!(mode(&s), Some(PresentationMode::Hdr10));
        assert_eq!(apply(&mut s, at(4), resize(Some(true))), Effect::Changed);
        assert_eq!(mode(&s), Some(PresentationMode::AutoHdr));
    }

    #[test]
    fn a_swapchain_from_before_the_session_is_not_auto_hdr_on_dxgis_word_alone() {
        // Who set its color space is not known, so it is left to the evidence that decided before.
        let mut s = PresentationState::new();
        let desc = SwapChainDesc { format: TEN_BIT, auto_hdr: true, ..SwapChainDesc::UNKNOWN };
        apply(&mut s, T0, Observation::SwapChainCreated { key: KEY, desc, rundown: true });
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!((sc.definitive_mode(), sc.tentative_mode()), (None, PresentationMode::Unknown));
        // A color space seen set on it is the app's own, also when it arrives ahead of the rundown.
        let rundown = (at(1), Observation::SwapChainCreated { key: KEY, desc, rundown: true });
        let presented = (at(1) + Duration::from_millis(5), Observation::Presented { key: KEY });
        let apps = (at(1) + Duration::from_millis(10), color_space(12));
        assert_eq!(modes_in_every_order(&[rundown, presented, apps]), [Some(PresentationMode::Hdr10); 6]);
        // Also one set before the rundown was logged: the rundown is asked for seconds into the session.
        let earlier = (at(1) - Duration::from_secs(2), color_space(12));
        assert_eq!(modes_in_every_order(&[rundown, earlier]), [Some(PresentationMode::Hdr10); 2]);
    }

    #[test]
    fn placeholder_from_early_color_space_is_upgraded_by_real_start() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(1) });
        assert_eq!(s.swapchain(KEY).unwrap().history(), History::PreSession);
        assert_eq!(apply(&mut s, T0, created(Format::B8G8R8A8_UNORM, false)), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!(sc.history(), History::Complete);
        assert_eq!(sc.color_space, Some(ColorSpace(1)));
        assert_eq!(sc.definitive_mode(), Some(PresentationMode::AutoHdr));
    }

    #[test]
    fn auto_hdr_color_space_logged_just_before_the_start_is_kept() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(1) });
        let start = T0 + Duration::from_millis(1);
        assert_eq!(apply(&mut s, start, created(Format::B8G8R8A8_UNORM, false)), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!((sc.history(), sc.color_space), (History::Complete, Some(ColorSpace(1))));
        assert_eq!(sc.first_seen, T0);
    }

    #[test]
    fn a_new_swapchain_at_a_recycled_address_starts_afresh() {
        // The HDR10 swapchain's destroy event was lost, and another one was created at its address.
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::R10G10B10A2_UNORM, false));
        apply(&mut s, T0, Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(12) });
        apply(&mut s, at(1), Observation::Presented { key: KEY });
        assert_eq!(apply(&mut s, at(5), created(Format::B8G8R8A8_UNORM, false)), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!(sc.desc.format, Format::B8G8R8A8_UNORM);
        assert_eq!((sc.color_space, sc.history(), sc.first_seen), (None, History::Complete, at(5)));
        assert_eq!((sc.last_present, sc.presents), (None, 0));
        assert_eq!(sc.definitive_mode(), Some(PresentationMode::Sdr));

        // Likewise one known only from its color space and presents.
        let other = SwapChainKey::new(100, 0xB);
        apply(&mut s, T0, Observation::ColorSpaceSet { key: other, color_space: ColorSpace(12) });
        apply(&mut s, at(1), Observation::Presented { key: other });
        let desc = SwapChainDesc { format: Format::B8G8R8A8_UNORM, ..SwapChainDesc::UNKNOWN };
        apply(&mut s, at(5), Observation::SwapChainCreated { key: other, desc, rundown: false });
        assert_eq!(s.swapchain(other).unwrap().color_space, None);
    }

    #[test]
    fn a_color_space_the_app_set_on_the_new_swapchain_at_a_recycled_address_is_kept() {
        // The old swapchain's destroy event was lost, and the HDR10 the app set on the new one arrived
        // ahead of the new one's start.
        let mut s = PresentationState::new();
        apply(&mut s, T0, started(Format::B8G8R8A8_UNORM, false));
        apply(&mut s, at(1), Observation::Presented { key: KEY });
        apply(&mut s, at(5) + Duration::from_millis(35), color_space(12));
        assert_eq!(apply(&mut s, at(5), started(TEN_BIT, true)), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!((sc.first_seen, sc.last_present, sc.presents), (at(5), None, 0));
        assert_eq!(sc.definitive_mode(), Some(PresentationMode::Hdr10));
    }

    #[test]
    fn evidence_stamped_after_the_start_is_the_new_swapchains() {
        // A present and a rundown of the new swapchain, delivered ahead of its start. The start says only
        // that its whole life was seen.
        let mut s = PresentationState::new();
        apply(&mut s, at(2), Observation::Presented { key: KEY });
        apply(&mut s, at(2), created(Format::R10G10B10A2_UNORM, true));
        apply(&mut s, at(2), Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(12) });
        assert_eq!(apply(&mut s, at(1), created(Format::R10G10B10A2_UNORM, false)), Effect::Changed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!((sc.color_space, sc.last_present, sc.presents), (Some(ColorSpace(12)), Some(at(2)), 1));
        assert_eq!(sc.history(), History::Complete);
    }

    #[test]
    fn a_start_seen_completes_the_history_of_a_swapchain_first_known_from_a_rundown() {
        // A session that starts as a game is created sees its start and its rundown, in either order.
        // Auto HDR is attached, and the event with the color space it set was lost.
        let start = (ms(1), started(TEN_BIT, true));
        let Observation::SwapChainCreated { desc, .. } = start.1 else { unreachable!() };
        let rundown = (ms(5), Observation::SwapChainCreated { key: KEY, desc, rundown: true });
        assert_eq!(modes_in_every_order(&[start, rundown]), [Some(PresentationMode::AutoHdr); 2]);
        let history = |s: &PresentationState| s.swapchain(KEY).unwrap().history();
        assert_eq!(in_every_order(&[start, rundown], history), [History::Complete; 2]);

        // A Windows whose start event does not say Auto HDR is attached: the color space set inside
        // CreateSwapChain says, and stays, in any order.
        let dxgis = (ms(0), color_space(1));
        let start = (ms(1), started(Format::B8G8R8A8_UNORM, false));
        let Observation::SwapChainCreated { desc, .. } = start.1 else { unreachable!() };
        let rundown = (ms(5), Observation::SwapChainCreated { key: KEY, desc, rundown: true });
        assert_eq!(modes_in_every_order(&[dxgis, start, rundown]), [Some(PresentationMode::AutoHdr); 6]);
    }

    #[test]
    fn a_start_delivered_late_leaves_a_newer_description() {
        // Resized to scRGB after its start, and seen by a rundown before or after that.
        let start = (ms(1), started(TEN_BIT, false));
        let resized = (
            ms(8),
            Observation::BuffersResized {
                key: KEY,
                format: Format::R16G16B16A16_FLOAT,
                width: 0,
                height: 0,
                auto_hdr: None,
            },
        );
        let rundown = |t, format| (t, created(format, true));
        let after = rundown(ms(10), Format::R16G16B16A16_FLOAT);
        assert_eq!(modes_in_every_order(&[start, resized, after]), [Some(PresentationMode::ScRgb); 6]);
        // A resize that arrives before the swapchain's start or rundown is lost, and one that arrives
        // before an older rundown is undone (as by an older resize), so those orders are not here.
        let before = rundown(ms(5), TEN_BIT);
        for order in [[before, resized, start], [before, start, resized], [start, before, resized]] {
            let mut s = PresentationState::new();
            for (t, o) in order {
                apply(&mut s, t, o);
            }
            assert_eq!(mode(&s), Some(PresentationMode::ScRgb), "{order:?}");
        }
        // Ahead of the start, after a present: the start still says which window it presents to.
        let mut s = PresentationState::new();
        apply(&mut s, ms(5), Observation::Presented { key: KEY });
        apply(&mut s, resized.0, resized.1);
        let desc = SwapChainDesc { hwnd: Some(Hwnd(0x55)), format: TEN_BIT, ..SwapChainDesc::UNKNOWN };
        apply(&mut s, start.0, Observation::SwapChainCreated { key: KEY, desc, rundown: false });
        assert_eq!(s.swapchain(KEY).unwrap().desc.hwnd, Some(Hwnd(0x55)));
    }

    #[test]
    fn a_start_and_rundown_of_a_new_swapchain_at_a_recycled_address_describe_it_afresh() {
        // The first one's destroy event was lost. The second is seen by its start and by a rundown.
        let first = (ms(0), started(TEN_BIT, false));
        let second = (ms(60), started(Format::R16G16B16A16_FLOAT, false));
        let rundown = (ms(65), created(Format::R16G16B16A16_FLOAT, true));
        let presented = (ms(70), Observation::Presented { key: KEY });
        let seen = in_every_order(&[first, second, rundown, presented], |s| {
            let sc = s.swapchain(KEY).unwrap();
            (sc.definitive_mode(), sc.history(), sc.started)
        });
        assert_eq!(seen, [(Some(PresentationMode::ScRgb), History::Complete, Some(ms(60))); 24]);
    }

    #[test]
    fn a_swapchain_whose_destroy_arrived_first_stays_gone() {
        // A video swapchain, its end delivered ahead of the rest of its life.
        let events = [
            (ms(10), started(TEN_BIT, false)),
            (ms(20), color_space(12)),
            (ms(30), Observation::Presented { key: KEY }),
            (ms(130), Observation::SwapChainDestroyed { key: KEY }),
        ];
        assert_eq!(in_every_order(&events, |s| s.swapchain(KEY).is_none()), [true; 24]);
        let mut s = PresentationState::new();
        apply(&mut s, ms(130), Observation::SwapChainDestroyed { key: KEY });
        s.prune(ms(130) + DESTROY_MEMORY, Duration::ZERO, |_| true);
        assert_eq!(apply(&mut s, ms(10), started(TEN_BIT, false)), Effect::Ignored, "still remembered");
        s.prune(ms(131) + DESTROY_MEMORY, Duration::ZERO, |_| true);
        assert_eq!(apply(&mut s, ms(10), started(TEN_BIT, false)), Effect::Changed, "forgotten");
    }

    #[test]
    fn what_was_logged_before_a_destroy_seen_is_of_the_swapchain_it_ended() {
        let first = (ms(0), started(TEN_BIT, false));
        let firsts = (ms(10), color_space(12));
        let destroyed = (ms(25), Observation::SwapChainDestroyed { key: KEY });
        // The address is used again, by an SDR swapchain.
        let second = (ms(40), started(Format::B8G8R8A8_UNORM, false));
        let presented = (ms(55), Observation::Presented { key: KEY });
        let sdr = Some(PresentationMode::Sdr);
        assert_eq!(modes_in_every_order(&[first, firsts, destroyed, second, presented]), [sdr; 120]);
        // A color space stamped at the destroy itself is the ended one's too.
        let at_the_end = (ms(25), color_space(12));
        assert_eq!(modes_in_every_order(&[first, at_the_end, destroyed, second]), [sdr; 24]);
        // Auto HDR's, set inside the next one's CreateSwapChain, is after the destroy and before the start.
        let dxgis = (ms(38), color_space(12));
        let second = (ms(40), started(TEN_BIT, true));
        let auto_hdr = Some(PresentationMode::AutoHdr);
        assert_eq!(modes_in_every_order(&[first, firsts, destroyed, dxgis, second]), [auto_hdr; 120]);
    }

    #[test]
    fn an_exit_delivered_after_its_id_went_to_a_new_process_leaves_that_one() {
        // The process before under this ID exited at 30 ms; the new one started at 40 ms.
        let events = [
            (ms(30), Observation::ProcessExited { pid: KEY.pid }),
            (ms(40), Observation::ProcessStarted { pid: KEY.pid }),
            (ms(50), started(TEN_BIT, false)),
            (ms(51), color_space(12)),
        ];
        let mode = |s: &PresentationState| s.swapchain(KEY).and_then(SwapChain::definitive_mode);
        assert_eq!(in_every_order(&events, mode), [Some(PresentationMode::Hdr10); 24]);

        // The one before's swapchains go with its exit, and an exit after everything the new one did
        // ends that too.
        let old = SwapChainKey::new(100, 0xB);
        let mut s = PresentationState::new();
        let desc = SwapChainDesc::UNKNOWN;
        apply(&mut s, ms(10), Observation::SwapChainCreated { key: old, desc, rundown: false });
        for (t, o) in events {
            apply(&mut s, t, o);
        }
        assert!(s.swapchain(old).is_none() && s.swapchain(KEY).is_some());
        assert_eq!(apply(&mut s, ms(60), Observation::ProcessExited { pid: KEY.pid }), Effect::Changed);
        assert_eq!(s.swapchains().count(), 0);
    }

    #[test]
    fn a_rundown_of_a_known_swapchain_keeps_what_is_known() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::R10G10B10A2_UNORM, false));
        apply(&mut s, T0, Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(12) });
        apply(&mut s, at(1), Observation::Presented { key: KEY });
        assert_eq!(apply(&mut s, at(5), created(Format::R10G10B10A2_UNORM, true)), Effect::Refreshed);
        let sc = s.swapchain(KEY).unwrap();
        assert_eq!(
            (sc.color_space, sc.history(), sc.first_seen),
            (Some(ColorSpace(12)), History::Complete, T0)
        );
        assert_eq!(sc.last_present, Some(at(1)));
    }

    #[test]
    fn rundown_after_start_keeps_complete_history() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::R10G10B10A2_UNORM, false));
        assert_eq!(apply(&mut s, T0, created(Format::R10G10B10A2_UNORM, true)), Effect::Refreshed);
        assert_eq!(s.swapchain(KEY).unwrap().history(), History::Complete);
    }

    #[test]
    fn effects_distinguish_changes_from_refreshes() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::B8G8R8A8_UNORM, false));
        assert_eq!(apply(&mut s, at(1), Observation::Presented { key: KEY }), Effect::Changed);
        assert_eq!(apply(&mut s, at(2), Observation::Presented { key: KEY }), Effect::Refreshed);
        let surface = Observation::DwmSurface {
            surface: SurfaceLuid(5),
            format: Format::R16G16B16A16_FLOAT,
            color_space: ColorSpace(1),
        };
        assert_eq!(apply(&mut s, T0, surface), Effect::Changed);
        assert_eq!(apply(&mut s, at(1), surface), Effect::Refreshed);
        assert_eq!(
            apply(&mut s, T0, Observation::SwapChainDestroyed { key: SwapChainKey::new(1, 1) }),
            Effect::Ignored
        );
    }

    #[test]
    fn a_present_after_an_idle_gap_is_a_change() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::B8G8R8A8_UNORM, false));
        let mut present = |t| apply(&mut s, t, Observation::Presented { key: KEY });
        assert_eq!(present(at(1)), Effect::Changed);
        // Firefox presents a covered, playing video about once a second.
        for secs in 2..10 {
            assert_eq!(present(at(secs)), Effect::Refreshed);
        }
        // A gap of exactly the window never left the swapchain idle; a longer one did.
        let edge = at(9) + ACTIVITY_WINDOW;
        assert_eq!(present(edge), Effect::Refreshed);
        let resumed = edge + ACTIVITY_WINDOW + Duration::from_millis(1);
        assert_eq!(present(resumed), Effect::Changed);
        assert_eq!(present(resumed + Duration::from_millis(16)), Effect::Refreshed);
    }

    #[test]
    fn resize_keeps_unspecified_fields() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::B8G8R8A8_UNORM, false));
        let resize = |format, width, height| Observation::BuffersResized {
            key: KEY,
            format,
            width,
            height,
            auto_hdr: None,
        };
        assert_eq!(apply(&mut s, T0, resize(Format::R16G16B16A16_FLOAT, 0, 0)), Effect::Changed);
        assert_eq!(apply(&mut s, T0, resize(Format::UNKNOWN, 1920, 1080)), Effect::Changed);
        let desc = s.swapchain(KEY).unwrap().desc;
        assert_eq!((desc.format, desc.width, desc.height), (Format::R16G16B16A16_FLOAT, 1920, 1080));
    }

    #[test]
    fn recycled_pid_drops_only_older_swapchains() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::B8G8R8A8_UNORM, false));
        let newer = SwapChainKey::new(100, 0xB);
        apply(&mut s, at(10), Observation::Presented { key: newer });
        let start = Observation::ProcessStarted { pid: Pid(100) };
        assert_eq!(apply(&mut s, at(5), start), Effect::Changed);
        assert!(s.swapchain(KEY).is_none());
        assert!(s.swapchain(newer).is_some());
        assert_eq!(apply(&mut s, at(20), Observation::ProcessExited { pid: Pid(100) }), Effect::Changed);
        assert_eq!(s.swapchains().count(), 0);
    }

    #[test]
    fn prune_keeps_surfaces_referenced_by_live_windows() {
        let mut s = PresentationState::new();
        let (live, dead) = (Hwnd(1), Hwnd(2));
        for (hwnd, luid) in [(live, 10), (dead, 20)] {
            apply(&mut s, T0, Observation::DwmWindowFlip { hwnd, surface: SurfaceLuid(luid) });
            let attrs = Observation::DwmSurface {
                surface: SurfaceLuid(luid),
                format: Format::R10G10B10A2_UNORM,
                color_space: ColorSpace(12),
            };
            apply(&mut s, T0, attrs);
        }
        s.prune(at(3600), Duration::from_secs(60), |w| w.hwnd == live);
        assert!(s.window_link(live).is_some() && s.surface(SurfaceLuid(10)).is_some());
        assert!(s.window_link(dead).is_none() && s.surface(SurfaceLuid(20)).is_none());
    }

    #[test]
    fn owner_annotation_is_first_writer_wins() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, Observation::DwmWindowFlip { hwnd: Hwnd(1), surface: SurfaceLuid(1) });
        s.annotate_window_owner(Hwnd(1), Pid(10));
        s.annotate_window_owner(Hwnd(1), Pid(20));
        assert_eq!(s.window_link(Hwnd(1)).unwrap().owner, Some(Pid(10)));
    }

    #[test]
    fn serializes_round_trip() {
        let mut s = PresentationState::new();
        apply(&mut s, T0, created(Format::R10G10B10A2_UNORM, true));
        apply(&mut s, T0, Observation::ColorSpaceSet { key: KEY, color_space: ColorSpace(12) });
        apply(&mut s, T0, Observation::DwmWindowFlip { hwnd: Hwnd(9), surface: SurfaceLuid(3) });
        let bytes = postcard::to_stdvec(&s).unwrap();
        let back: PresentationState = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, s);
    }
}
