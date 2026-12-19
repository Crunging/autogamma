//! The decision loop: who owns each display, what they present, and whether to correct.
//!
//! Pure over an [`Environment`], so the whole pipeline from focus changes to corrections is testable
//! without a desktop. The caller applies the corrections it returns.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::time::Duration;

use autogamma_core::arbiter::{Arbiter, Focus, Owner};
use autogamma_core::policy::{Correction, Decision, Policy};
use autogamma_core::resolve::{Desktop, Evidence, ResolveConfig, Source, Target, Verdict, resolve};
use autogamma_core::stabilizer::{Stabilizer, StabilizerConfig};
use autogamma_core::state::SwapChain;
use autogamma_core::video::VideoActivity;
use autogamma_core::{MonoTime, Pid, PresentationMode, PresentationState, SwapChainKey};

/// Desktop facts the controller needs beyond what the resolver uses.
pub trait Environment: Desktop {
    type Display: Clone + Eq + Hash + fmt::Debug;

    /// What has focus now, and on which display.
    fn focus(&self) -> Focus<Self::Display>;

    /// The display `owner` is shown on: `None` if its window is gone, recycled by another process,
    /// minimized, hidden or cloaked.
    fn shown_on(&self, owner: &Owner) -> Option<Self::Display>;

    /// Executable file name of `pid` (`wow.exe`).
    fn exe_name(&self, pid: Pid) -> Option<String>;
}

/// How long the app in front must have looked like it needs the correction before the correction
/// starts on its way on ahead of the decision ([`Assessment::early`]), when that app is the one the
/// decision in force rests on.
///
/// Chromium rebuilds a video's swapchain on play, seek and a player resize, which reads as 0.3 to 0.8 s
/// of SDR, and games drop to SDR on loading screens (see [`autogamma_core::stabilizer`]). A correction
/// that started at once would darken an HDR video every time it is sought.
const EARLY_ON_WAIT: Duration = Duration::from_secs(1);

/// One managed display after a tick.
#[derive(Clone, Debug)]
pub struct Assessment<D> {
    pub display: D,
    /// The window that owns the display right now, and its raw verdict.
    pub owner: Option<Owner>,
    pub verdict: Verdict,
    /// The debounced state the decision is based on: `None` until the first settle.
    pub stable: Option<Stable>,
    /// Set when the decision differs from what was last handed out for this display: apply it.
    pub changed: bool,
    /// What the correction becomes if the verdict holds: set while a verdict that differs from the
    /// stable mode waits out its hold. A display whose correction is about to come off (a native HDR
    /// game has just come to the front) should not have it put back meanwhile.
    pub pending: Option<Correction>,
    /// What the correction should be on its way to already, ahead of the decision: [`pending`](Self::pending),
    /// once it may show before its verdict has held. `None`: what was decided. A caller that fades the
    /// correction can start there and turn back if the verdict does not hold, so the holds decide as they
    /// always did without delaying what shows.
    ///
    /// Another app coming to the front starts at once, and so does a correction about to come off: until it
    /// is off it darkens an HDR picture. A correction about to come on under the app the decision rests on
    /// waits [`EARLY_ON_WAIT`], which rides out the moments of SDR an HDR app passes through.
    pub early: Option<Correction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stable {
    pub owner: Option<Owner>,
    pub exe: Option<String>,
    pub mode: PresentationMode,
    pub decision: Decision,
}

#[derive(Debug)]
struct Slot {
    stabilizer: Stabilizer<Option<Owner>>,
    /// The correction last handed out for this display.
    issued: Option<Correction>,
    /// Whether the stable native HDR mode is kept through a pre-session swapchain's Unknown verdicts.
    hold: Hold,
    /// What the correction is about to become and under which owner, while that is not what was
    /// issued, and since when.
    wanting: Option<(Correction, Option<Owner>, MonoTime)>,
    /// When [`Assessment::early`] begins to say so, while it does not yet.
    early_due: Option<MonoTime>,
}

impl Slot {
    fn new() -> Self {
        Self {
            stabilizer: Stabilizer::new(StabilizerConfig::default()),
            issued: None,
            hold: Hold::Ready,
            wanting: None,
            early_due: None,
        }
    }

    /// What the correction should be on its way to ahead of the decision at `now`
    /// ([`Assessment::early`]), given what it becomes if the verdict in front holds.
    fn early(
        &mut self,
        owner: Option<Owner>,
        pending: Option<Correction>,
        now: MonoTime,
    ) -> Option<Correction> {
        self.wanting = match (pending, self.issued) {
            (Some(want), Some(issued)) if want != issued => {
                // Counted from when this owner began to want it: time another app spent in front
                // is not time the app in front has looked like it needs the correction.
                let since = self
                    .wanting
                    .filter(|(wanted, who, _)| *wanted == want && *who == owner)
                    .map_or(now, |(_, _, since)| since);
                Some((want, owner, since))
            }
            _ => None,
        };
        self.early_due = None;
        let (want, _, since) = self.wanting?;
        let same_app = self.stabilizer.stable().is_some_and(|(stable, _)| stable == owner);
        let due = if same_app && want == Correction::On { since + EARLY_ON_WAIT } else { since };
        self.early_due = (now < due).then_some(due);
        self.early_due.is_none().then_some(want)
    }

    /// The mode `verdict` feeds the stabilizer for `owner`: its own, or the stable mode a [`Hold`] keeps.
    fn mode_for(&mut self, owner: Option<Owner>, verdict: &Verdict) -> PresentationMode {
        let Some((stable_owner, stable)) = self.stabilizer.stable() else { return verdict.mode };
        // Only native HDR is kept. Another owner's verdicts say nothing about the stable owner's swapchain
        // until it settles as the stable one, so they go to the stabilizer as they are and leave the hold
        // alone.
        if owner != stable_owner || !stable.is_native_hdr() {
            return verdict.mode;
        }
        let swapchain = pre_session_swapchain(verdict).map(|s| (s.key, s.first_seen));
        self.hold = match (self.hold, swapchain) {
            (Hold::Holding(held), Some(swapchain)) if held == swapchain => Hold::Holding(held),
            (Hold::Ready, Some(swapchain)) => Hold::Holding(swapchain),
            _ if verdict.mode == stable => Hold::Ready,
            (Hold::Ready, None) => Hold::Ready,
            _ => Hold::Ended,
        };
        if matches!(self.hold, Hold::Holding(_)) { stable } else { verdict.mode }
    }
}

/// Whether an owner's stable native HDR mode is kept through verdicts that are Unknown only because the
/// chosen swapchain predates the service's ETW session.
///
/// Such a swapchain may never show its color space (a 10-bit one is HDR10 or SDR), so after the service
/// restarts, or the link reconnects to a new snapshot, a game that has presented HDR all along can
/// resolve to Unknown, which counts as SDR and would soon turn the correction on over it. That verdict
/// says nothing new, so it does not replace the same owner's stable native HDR mode: a hold can only ever
/// keep the correction off. Unknown for want of any candidate still counts as SDR.
///
/// A hold begins on the stable owner's first such verdict and follows that one swapchain. It ends on any
/// other verdict for that owner (a definite one, or its swapchain destroyed or recreated), once another
/// owner settles as the stable one, or on [`Controller::forget_decisions`]. A glance at another window
/// that ends before the stabilizer settles on it leaves the hold alone. A hold that ended is not taken up
/// again until a verdict agrees with the stable mode or the stable mode changes, so a destroyed swapchain
/// does not hand its hold to the next one. It never expires: a game can present from one swapchain for
/// hours. No swapchain is followed from one snapshot into the next ([`Controller::state_replaced`]), and
/// nothing is persisted.
///
/// Known gaps, where such a game is corrected as SDR until something definite is seen: when the tray and
/// the service restart together, or after an outage long enough to forget every decision, there is no
/// earlier mode to keep; and a restarted service can send its snapshot before its session reports the
/// game's swapchain, so if no candidate shows up within the stabilizer's same-owner hold, the Unknown for
/// want of one counts as SDR first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// A hold can begin.
    Ready,
    /// Kept through this swapchain's Unknown verdicts, by key and when it was first seen: a recreated
    /// swapchain can reuse the key.
    Holding((SwapChainKey, MonoTime)),
    /// A hold ended and cannot begin again yet.
    Ended,
}

/// The swapchain `verdict` is about when the verdict is Unknown only because that swapchain predates the
/// session: its color space, if it was ever set, was set before the service watched.
fn pre_session_swapchain(verdict: &Verdict) -> Option<&SwapChain> {
    match &verdict.evidence {
        Evidence::Dxgi { swapchain, .. }
            if verdict.mode == PresentationMode::Unknown && verdict.source == Source::DxgiRundownFormat =>
        {
            Some(swapchain)
        }
        _ => None,
    }
}

#[derive(Debug)]
pub struct Controller<D> {
    arbiter: Arbiter<D>,
    slots: HashMap<D, Slot>,
}

impl<D> Default for Controller<D> {
    fn default() -> Self {
        Self { arbiter: Arbiter::default(), slots: HashMap::new() }
    }
}

impl<D: Clone + Eq + Hash + fmt::Debug> Controller<D> {
    /// Re-evaluates every display in `managed`. Displays that are no longer managed are forgotten (the
    /// caller restores them).
    pub fn tick<E>(
        &mut self,
        env: &E,
        state: &PresentationState,
        video: &VideoActivity,
        policy: &Policy,
        managed: &[D],
        now: MonoTime,
    ) -> Vec<Assessment<D>>
    where
        E: Environment<Display = D>,
    {
        self.arbiter.update(env.focus(), |owner| env.shown_on(owner));
        self.slots.retain(|display, _| managed.contains(display));

        let cfg = ResolveConfig::default();
        managed
            .iter()
            .map(|display| {
                let slot = self.slots.entry(display.clone()).or_insert_with(Slot::new);
                let owner = self.arbiter.owner(display);
                let verdict = owner.map_or_else(Verdict::unknown, |o| {
                    resolve(state, video, Target { window: o.window, pid: o.pid }, now, env, &cfg)
                });
                let mode = slot.mode_for(owner, &verdict);
                if slot.stabilizer.update(owner, mode, now).is_some() {
                    // A hold, or a hold that ended, was about the stable mode before this one.
                    slot.hold = Hold::Ready;
                }

                let stable = slot.stabilizer.stable().map(|(owner, mode)| {
                    let exe = owner.and_then(|o| env.exe_name(o.pid));
                    Stable { owner, mode, decision: policy.decide(mode, exe.as_deref()), exe }
                });
                let wanted = stable.as_ref().map(|s| s.decision.correction);
                let changed = wanted.is_some() && wanted != slot.issued;
                if changed {
                    slot.issued = wanted;
                }
                let pending = slot.stabilizer.deadline().is_some().then(|| {
                    let exe = owner.and_then(|o| env.exe_name(o.pid));
                    policy.decide(mode, exe.as_deref()).correction
                });
                let early = slot.early(owner, pending, now);
                Assessment { display: display.clone(), owner, verdict, stable, changed, pending, early }
            })
            .collect()
    }

    /// When the next tick could promote a pending verdict, or begin an early start
    /// ([`Assessment::early`]), so the caller can schedule a timer.
    #[must_use]
    pub fn next_deadline(&self) -> Option<MonoTime> {
        self.slots.values().flat_map(|s| [s.stabilizer.deadline(), s.early_due]).flatten().min()
    }

    /// Makes the next tick report every display as changed: after the caller reset the hardware
    /// (resume, display reconfiguration, SDR white level change, unpause).
    pub fn reissue_all(&mut self) {
        for slot in self.slots.values_mut() {
            slot.issued = None;
        }
    }

    /// Makes the next tick report `display` as changed, e.g. after applying its correction failed.
    pub fn reissue(&mut self, display: &D) {
        if let Some(slot) = self.slots.get_mut(display) {
            slot.issued = None;
        }
    }

    /// Forgets every display's decision, as if just started: nothing is decided until a verdict
    /// settles, and then every display is reported as changed. For after the caller released every
    /// display because the service was gone too long to trust what was decided before it left.
    pub fn forget_decisions(&mut self) {
        self.slots.clear();
    }

    /// The presentation state was replaced by a new snapshot (the service link reconnected, possibly to
    /// a restarted service). No swapchain is followed from one snapshot into the next, so every hold on
    /// a pre-session swapchain, and every hold that ended, is forgotten. Stable modes stay, so a hold
    /// can begin on the new snapshot's swapchain.
    pub fn state_replaced(&mut self) {
        for slot in self.slots.values_mut() {
            slot.hold = Hold::Ready;
        }
    }

    /// The correction last issued for `display`.
    #[must_use]
    pub fn issued(&self, display: &D) -> Option<Correction> {
        self.slots.get(display).and_then(|s| s.issued)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::ops::Range;
    use std::time::Duration;

    use autogamma_core::policy::Reason;
    use autogamma_core::protocol::ServerMessage;
    use autogamma_core::video::{VideoDecoded, VideoDepth};
    use autogamma_core::{
        ColorSpace, Format, Hwnd, Observation, Stamped, SwapChainDesc, SwapChainKey, arbiter::Owner as O,
    };

    use super::*;
    use crate::replica::Replica;

    const T0: MonoTime = MonoTime::from_ticks(10_000_000_000);
    const GAME: O = O { window: Hwnd(0x100), pid: Pid(10) };
    const CHAT: O = O { window: Hwnd(0x200), pid: Pid(20) };
    /// The chat app's GPU process (it is built on Chromium), which composites its pages.
    const CHAT_GPU: Pid = Pid(21);
    const LEFT: &str = "left";
    const RIGHT: &str = "right";

    fn at(secs: f64) -> MonoTime {
        T0 + Duration::from_secs_f64(secs)
    }

    #[derive(Default)]
    struct FakeEnv {
        focus: RefCell<Option<(O, &'static str)>>,
        shown: RefCell<HashMap<Hwnd, &'static str>>,
        exes: HashMap<Pid, &'static str>,
        transient: RefCell<bool>,
    }

    impl FakeEnv {
        fn new() -> Self {
            Self { exes: HashMap::from([(GAME.pid, "game.exe"), (CHAT.pid, "chat.exe")]), ..Self::default() }
        }

        fn focus(&self, owner: O, display: &'static str) {
            *self.transient.borrow_mut() = false;
            *self.focus.borrow_mut() = Some((owner, display));
            self.shown.borrow_mut().insert(owner.window, display);
        }

        fn minimize(&self, owner: O) {
            self.shown.borrow_mut().remove(&owner.window);
        }
    }

    impl Desktop for FakeEnv {
        fn root_of(&self, hwnd: Hwnd) -> Option<Hwnd> {
            Some(hwnd)
        }
        fn owner_of(&self, hwnd: Hwnd) -> Option<Pid> {
            [GAME, CHAT].into_iter().find(|o| o.window == hwnd).map(|o| o.pid)
        }
        fn children_of(&self, pid: Pid) -> Vec<Pid> {
            if pid == CHAT.pid { vec![CHAT_GPU] } else { Vec::new() }
        }
        fn client_size(&self, _: Hwnd) -> Option<(u32, u32)> {
            None
        }
        fn windows_of(&self, _: Pid) -> Vec<Hwnd> {
            Vec::new()
        }
    }

    impl Environment for FakeEnv {
        type Display = &'static str;

        fn focus(&self) -> Focus<&'static str> {
            if *self.transient.borrow() {
                return Focus::Transient;
            }
            match *self.focus.borrow() {
                Some((owner, display)) => Focus::Window { owner, display },
                None => Focus::Nothing,
            }
        }

        fn shown_on(&self, owner: &O) -> Option<&'static str> {
            self.shown.borrow().get(&owner.window).copied()
        }

        fn exe_name(&self, pid: Pid) -> Option<String> {
            self.exes.get(&pid).map(|s| (*s).to_owned())
        }
    }

    struct Rig {
        env: FakeEnv,
        state: PresentationState,
        video: VideoActivity,
        policy: Policy,
        ctl: Controller<&'static str>,
        managed: Vec<&'static str>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                env: FakeEnv::new(),
                state: PresentationState::new(),
                video: VideoActivity::new(),
                policy: Policy::default(),
                ctl: Controller::default(),
                managed: vec![LEFT, RIGHT],
            }
        }

        /// A swapchain for `owner`, created while watching, presenting at `t`.
        fn present(&mut self, owner: O, format: Format, cs: Option<ColorSpace>, t: MonoTime) {
            let key = SwapChainKey { pid: owner.pid, ptr: owner.window.0 };
            if self.state.swapchain(key).is_none() {
                let desc = SwapChainDesc {
                    hwnd: Some(owner.window),
                    format,
                    width: 3440,
                    height: 1440,
                    ..SwapChainDesc::UNKNOWN
                };
                self.state
                    .apply(&Stamped::new(t, Observation::SwapChainCreated { key, desc, rundown: false }));
            }
            if let Some(color_space) = cs {
                self.state.apply(&Stamped::new(t, Observation::ColorSpaceSet { key, color_space }));
            }
            self.state.apply(&Stamped::new(t, Observation::Presented { key }));
        }

        fn tick(&mut self, t: MonoTime) -> HashMap<&'static str, Assessment<&'static str>> {
            self.ctl
                .tick(&self.env, &self.state, &self.video, &self.policy, &self.managed, t)
                .into_iter()
                .map(|a| (a.display, a))
                .collect()
        }

        /// The corrections that changed at `t`.
        fn changes(&mut self, t: MonoTime) -> HashSet<(&'static str, Correction)> {
            self.tick(t)
                .into_values()
                .filter(|a| a.changed)
                .map(|a| (a.display, a.stable.expect("changed implies stable").decision.correction))
                .collect()
        }

        /// Ticks every 100 ms over `ms` (milliseconds after `T0`), with `presenting` presenting before
        /// each tick. Returns the corrections that changed, with when, in order.
        fn run(&mut self, presenting: Option<O>, ms: Range<u64>) -> Vec<(u64, &'static str, Correction)> {
            let mut changed = Vec::new();
            for ms in ms.step_by(100) {
                let t = T0 + Duration::from_millis(ms);
                if let Some(owner) = presenting {
                    self.state.apply(&Stamped::new(t, Observation::Presented { key: swapchain_of(owner) }));
                }
                let mut now: Vec<_> = self.changes(t).into_iter().map(|(d, c)| (ms, d, c)).collect();
                now.sort_unstable_by_key(|&(_, display, _)| display);
                changed.extend(now);
            }
            changed
        }

        /// The service link comes back at `t` from a service that restarted meanwhile, as the tray sees
        /// it: a new snapshot in which every swapchain predates the service's session.
        fn reconnect_to_restarted_service(&mut self, t: MonoTime) {
            for sc in std::mem::take(&mut self.state).swapchains() {
                let created = Observation::SwapChainCreated { key: sc.key, desc: sc.desc, rundown: true };
                self.state.apply(&Stamped::new(t, created));
            }
            self.ctl.state_replaced();
        }

        /// Another 10-bit swapchain of the game's window, created while watching and presenting once at
        /// `t`: SDR unless given a color space.
        fn another_game_swapchain(&mut self, ptr: u64, color_space: Option<ColorSpace>, t: MonoTime) {
            let key = SwapChainKey { pid: GAME.pid, ptr };
            let desc = SwapChainDesc {
                hwnd: Some(GAME.window),
                format: Format::R10G10B10A2_UNORM,
                width: 3440,
                height: 1440,
                ..SwapChainDesc::UNKNOWN
            };
            self.state.apply(&Stamped::new(t, Observation::SwapChainCreated { key, desc, rundown: false }));
            if let Some(color_space) = color_space {
                self.state.apply(&Stamped::new(t, Observation::ColorSpaceSet { key, color_space }));
            }
            self.state.apply(&Stamped::new(t, Observation::Presented { key }));
        }

        fn destroy(&mut self, key: SwapChainKey, t: MonoTime) {
            self.state.apply(&Stamped::new(t, Observation::SwapChainDestroyed { key }));
        }

        /// The chat app's page at `t`: its GPU process replaces the page swapchain with one in `format`.
        fn chat_page(&mut self, format: Format, t: MonoTime) {
            let old = self.state.swapchains().find(|s| s.key.pid == CHAT_GPU).map(|s| s.key);
            let key = SwapChainKey { pid: CHAT_GPU, ptr: old.map_or(1, |k| k.ptr + 1) };
            let desc = SwapChainDesc { format, width: 3440, height: 1440, ..SwapChainDesc::UNKNOWN };
            let observations = old.map(|key| Observation::SwapChainDestroyed { key }).into_iter().chain([
                Observation::SwapChainCreated { key, desc, rundown: false },
                Observation::Presented { key },
            ]);
            for o in observations {
                let stamped = Stamped::new(t, o);
                self.state.apply(&stamped);
                self.video.observe(&self.state, &stamped);
            }
        }
    }

    /// What [`Rig::run`] returns when nothing changed.
    const NO_CHANGE: [(u64, &str, Correction); 0] = [];

    /// The swapchain [`Rig::present`] makes for `owner`.
    const fn swapchain_of(owner: O) -> SwapChainKey {
        SwapChainKey { pid: owner.pid, ptr: owner.window.0 }
    }

    /// The game presenting HDR10 on the left display, its correction off.
    fn hdr_game_on_left() -> Rig {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(0.0));
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
        rig
    }

    #[test]
    fn nothing_is_decided_before_the_first_settle() {
        let mut rig = Rig::new();
        let first = rig.tick(at(0.0));
        assert!(first.values().all(|a| a.stable.is_none() && !a.changed));
        assert_eq!(rig.ctl.next_deadline(), Some(at(0.25)));
        assert_eq!(rig.changes(at(0.25)), HashSet::from([(LEFT, Correction::On), (RIGHT, Correction::On)]));
        assert!(rig.changes(at(1.0)).is_empty(), "unchanged decisions are not reissued");
    }

    #[test]
    fn a_verdict_waiting_out_its_hold_says_what_the_correction_becomes() {
        let mut rig = Rig::new();
        rig.env.focus(CHAT, LEFT);
        rig.tick(at(0.0));
        assert_eq!(rig.tick(at(0.1))[LEFT].pending, Some(Correction::On), "before the first settle");
        assert_eq!(rig.tick(at(0.3))[LEFT].pending, None, "settled");

        // The game comes to the front presenting HDR10: its display is about to lose the correction.
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(1.0));
        let left = rig.tick(at(1.0)).remove(LEFT).unwrap();
        assert_eq!((left.pending, left.changed), (Some(Correction::Off), false));
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::On), "still corrected meanwhile");
        let left = rig.tick(at(1.3)).remove(LEFT).unwrap();
        assert_eq!((left.pending, left.changed), (None, true));

        // An override that keeps the game corrected: the same verdict would change nothing.
        let mut rig = Rig::new();
        rig.policy.set_app_override("game.exe", Some(Correction::On));
        rig.env.focus(CHAT, LEFT);
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(1.0));
        assert_eq!(rig.tick(at(1.0))[LEFT].pending, Some(Correction::On));
    }

    #[test]
    fn a_correction_starts_early_at_once_unless_it_comes_on_under_the_app_that_was_in_front() {
        let hdr10 = Some(ColorSpace::RGB_FULL_G2084_NONE_P2020);
        let set = |rig: &mut Rig, color_space, t| {
            let key = SwapChainKey { pid: GAME.pid, ptr: GAME.window.0 };
            rig.state.apply(&Stamped::new(t, Observation::ColorSpaceSet { key, color_space }));
        };

        // Another app coming to the front: at once, whichever way the correction goes.
        let mut rig = Rig::new();
        rig.env.focus(CHAT, LEFT);
        rig.tick(at(0.0));
        assert_eq!(rig.tick(at(0.1))[LEFT].early, None, "nothing is decided yet to start ahead of");
        rig.tick(at(0.3));
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, hdr10, at(1.0));
        assert_eq!(rig.tick(at(1.0))[LEFT].early, Some(Correction::Off));
        assert_eq!(rig.tick(at(1.3))[LEFT].early, None, "decided: nothing is ahead of it");
        rig.env.focus(CHAT, LEFT);
        assert_eq!(rig.tick(at(2.0))[LEFT].early, Some(Correction::On));
        rig.env.focus(GAME, LEFT);
        assert_eq!(rig.tick(at(2.1))[LEFT].early, None, "a glance: back to what was decided");

        // The app in front drops to SDR (a loading screen, a video being sought): not for a second.
        let mut rig = hdr_game_on_left();
        set(&mut rig, ColorSpace::RGB_FULL_G22_NONE_P709, at(1.0));
        let left = rig.tick(at(1.0)).remove(LEFT).unwrap();
        assert_eq!((left.pending, left.early), (Some(Correction::On), None));
        assert_eq!(rig.ctl.next_deadline(), Some(at(2.0)), "the early start, before the hold ends at 3 s");
        assert_eq!(rig.tick(at(1.9))[LEFT].early, None);
        assert_eq!(rig.tick(at(2.0))[LEFT].early, Some(Correction::On));
        assert_eq!(rig.ctl.next_deadline(), Some(at(3.0)), "then the decision");
        // HDR again before the hold ends: nothing was decided, and nothing is ahead any more.
        set(&mut rig, ColorSpace::RGB_FULL_G2084_NONE_P2020, at(2.5));
        let left = rig.tick(at(2.5)).remove(LEFT).unwrap();
        assert_eq!((left.pending, left.early, left.changed), (None, None, false));

        // Each such moment is timed afresh: two short ones do not add up to a start.
        set(&mut rig, ColorSpace::RGB_FULL_G22_NONE_P709, at(4.0));
        assert_eq!(rig.tick(at(4.0))[LEFT].early, None);
        set(&mut rig, ColorSpace::RGB_FULL_G2084_NONE_P2020, at(4.6));
        rig.tick(at(4.6));
        set(&mut rig, ColorSpace::RGB_FULL_G22_NONE_P709, at(5.0));
        assert_eq!(rig.tick(at(5.0))[LEFT].early, None);
        assert_eq!(rig.tick(at(5.9))[LEFT].early, None, "0.9 s into the second");
        assert_eq!(rig.tick(at(6.0))[LEFT].early, Some(Correction::On));

        // The same app turning HDR on once its correction is on: at once.
        assert_eq!(rig.changes(at(7.0)), HashSet::from([(LEFT, Correction::On)]));
        set(&mut rig, ColorSpace::RGB_FULL_G2084_NONE_P2020, at(8.0));
        let left = rig.tick(at(8.0)).remove(LEFT).unwrap();
        assert_eq!((left.pending, left.early), (Some(Correction::Off), Some(Correction::Off)));
        assert_eq!(rig.ctl.next_deadline(), Some(at(8.5)), "only the decision is waited for");

        // The second is counted from when the app in front began to look like SDR, not from a glance
        // at another app just before: it comes back with its swapchain rebuilt, which reads as SDR.
        let mut rig = hdr_game_on_left();
        rig.env.focus(CHAT, LEFT);
        assert_eq!(rig.tick(at(1.0))[LEFT].early, Some(Correction::On), "another app: at once");
        rig.env.focus(GAME, LEFT);
        set(&mut rig, ColorSpace::RGB_FULL_G22_NONE_P709, at(1.2));
        assert_eq!(rig.tick(at(1.2))[LEFT].early, None, "back before the other app settled");
        assert_eq!(rig.ctl.next_deadline(), Some(at(2.2)));
        assert_eq!(rig.tick(at(2.1))[LEFT].early, None);
        assert_eq!(rig.tick(at(2.2))[LEFT].early, Some(Correction::On));
    }

    #[test]
    fn native_hdr_game_turns_its_display_off_only() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(0.0));
        rig.tick(at(0.0));
        let changes = rig.changes(at(0.3));
        assert_eq!(changes, HashSet::from([(LEFT, Correction::Off), (RIGHT, Correction::On)]));

        let left = &rig.tick(at(0.4))[LEFT];
        let stable = left.stable.as_ref().unwrap();
        assert_eq!(stable.mode, PresentationMode::Hdr10);
        assert_eq!(stable.exe.as_deref(), Some("game.exe"));
        assert_eq!(stable.decision.reason, Reason::NativeHdr);
    }

    #[test]
    fn focusing_another_display_keeps_the_game_display_uncorrected() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R16G16B16A16_FLOAT, None, at(0.0));
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));

        rig.env.focus(CHAT, RIGHT);
        rig.present(GAME, Format::R16G16B16A16_FLOAT, None, at(1.0));
        rig.tick(at(1.0));
        assert!(rig.changes(at(1.3)).is_empty());
        let now = rig.tick(at(1.5));
        assert_eq!(now[LEFT].owner, Some(GAME));
        assert_eq!(now[RIGHT].owner, Some(CHAT));
    }

    #[test]
    fn transient_shell_focus_leaves_ownership_alone() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(0.0));
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        *rig.env.transient.borrow_mut() = true; // Start menu opened over the game
        rig.tick(at(0.5));
        assert!(rig.changes(at(3.0)).is_empty());
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
    }

    #[test]
    fn minimizing_the_game_returns_its_display_to_sdr() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(0.0));
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        rig.env.minimize(GAME);
        *rig.env.transient.borrow_mut() = true; // focus went to the taskbar
        rig.tick(at(1.0));
        // A different owner (none), so the short settle applies.
        assert_eq!(rig.changes(at(1.3)), HashSet::from([(LEFT, Correction::On)]));
    }

    #[test]
    fn auto_hdr_and_app_overrides_follow_policy() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        // An 8-bit game that Windows Auto HDR upgraded: G10 on a non-FP16 swapchain.
        rig.present(GAME, Format::B8G8R8A8_UNORM, Some(ColorSpace::RGB_FULL_G10_NONE_P709), at(0.0));
        rig.tick(at(0.0));
        let left = rig.tick(at(0.3)).remove(LEFT).unwrap();
        let stable = left.stable.unwrap();
        assert_eq!((stable.mode, stable.decision.correction), (PresentationMode::AutoHdr, Correction::On));

        rig.policy.auto_hdr = Correction::Off;
        assert_eq!(rig.changes(at(0.4)), HashSet::from([(LEFT, Correction::Off)]));

        rig.policy.auto_hdr = Correction::On;
        rig.policy.set_app_override("GAME.EXE", Some(Correction::Off));
        assert!(rig.changes(at(0.5)).is_empty(), "override keeps it off");
        let reason = rig.tick(at(0.6))[LEFT].stable.as_ref().unwrap().decision.reason;
        assert_eq!(reason, Reason::AppOverride);
    }

    #[test]
    fn same_owner_mode_flaps_are_held() {
        let mut rig = Rig::new();
        rig.env.focus(GAME, LEFT);
        let key = SwapChainKey { pid: GAME.pid, ptr: GAME.window.0 };
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(0.0));
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        // A loading screen briefly switches the swapchain to SDR.
        rig.state.apply(&Stamped::new(
            at(1.0),
            Observation::ColorSpaceSet { key, color_space: ColorSpace::RGB_FULL_G22_NONE_P709 },
        ));
        rig.tick(at(1.0));
        assert!(rig.changes(at(2.0)).is_empty());
        rig.state.apply(&Stamped::new(
            at(2.5),
            Observation::ColorSpaceSet { key, color_space: ColorSpace::RGB_FULL_G2084_NONE_P2020 },
        ));
        assert!(rig.changes(at(2.5)).is_empty());
        assert!(rig.changes(at(5.0)).is_empty());
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
    }

    /// The chat app on the left display showing an SDR page, then from 1 s on a Display P3 screenshot,
    /// which its GPU process composites in scRGB. Returns the corrections that changed from then on.
    fn chat_shows_a_wide_gamut_image(rig: &mut Rig) -> Vec<(u64, &'static str, Correction)> {
        rig.env.focus(CHAT, LEFT);
        rig.chat_page(Format::B8G8R8A8_UNORM, at(0.0));
        rig.run(None, 0..1000);
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::On));
        rig.chat_page(Format::R16G16B16A16_FLOAT, at(1.0));
        rig.run(None, 1000..4000)
    }

    #[test]
    fn a_wide_gamut_image_keeps_the_correction() {
        let mut rig = Rig::new();
        assert_eq!(chat_shows_a_wide_gamut_image(&mut rig), NO_CHANGE);
        let left = rig.tick(at(4.0)).remove(LEFT).unwrap();
        let stable = left.stable.unwrap();
        assert_eq!((stable.mode, stable.decision.reason), (PresentationMode::WideColor, Reason::WideColor));
    }

    #[test]
    fn wide_color_set_off_takes_the_correction_off_like_browser_hdr() {
        let mut rig = Rig::new();
        rig.policy.wide_color = Correction::Off;
        assert_eq!(chat_shows_a_wide_gamut_image(&mut rig), [(1500, LEFT, Correction::Off)]);
    }

    /// The chat app's GPU process decoding P010 from 0.1 s before its page turns scRGB, then twice a second.
    fn chat_decodes_hdr_video(rig: &mut Rig) {
        for t in [0.9, 1.4, 1.9, 2.4] {
            rig.video.decoded(
                &rig.state,
                VideoDecoded { time: at(t), pid: CHAT_GPU, depth: VideoDepth::PossiblyHdr },
            );
        }
    }

    #[test]
    fn hdr_video_in_the_page_takes_the_correction_off() {
        let mut rig = Rig::new();
        chat_decodes_hdr_video(&mut rig);
        assert_eq!(chat_shows_a_wide_gamut_image(&mut rig), [(1500, LEFT, Correction::Off)]);
        let stable = rig.tick(at(4.0)).remove(LEFT).unwrap().stable.unwrap();
        assert_eq!(stable.mode, PresentationMode::BrowserHdr, "paused: the page stays");
        assert_eq!(stable.decision.reason, Reason::BrowserHdr);
    }

    #[test]
    fn an_app_override_keeps_hdr_video_in_the_page_corrected() {
        let mut rig = Rig::new();
        rig.policy.set_app_override("chat.exe", Some(Correction::On));
        chat_decodes_hdr_video(&mut rig);
        assert_eq!(chat_shows_a_wide_gamut_image(&mut rig), NO_CHANGE);
        let stable = rig.tick(at(4.0)).remove(LEFT).unwrap().stable.unwrap();
        assert_eq!(
            (stable.mode, stable.decision.reason),
            (PresentationMode::BrowserHdr, Reason::AppOverride)
        );
    }

    #[test]
    fn paused_hdr_video_in_the_page_stays_uncorrected_when_the_service_link_reconnects() {
        let mut rig = Rig::new();
        rig.env.focus(CHAT, LEFT);
        rig.chat_page(Format::R16G16B16A16_FLOAT, at(0.0));
        // The tray's replica hears the page's GPU process decode HDR video for a second, then the video
        // is paused.
        let snapshot = ServerMessage::Snapshot(Box::new(rig.state.clone()));
        let mut replica = Replica::new();
        replica.apply(snapshot.clone(), |_| None);
        for t in [0.0, 0.5, 1.0] {
            let report = VideoDecoded { time: at(t), pid: CHAT_GPU, depth: VideoDepth::PossiblyHdr };
            replica.apply(ServerMessage::Video(report), |_| None);
        }
        rig.video = replica.video().clone();
        rig.run(None, 0..5_000);
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));

        // The link drops and reconnects to the same service, which sends the same state again.
        replica.reset();
        replica.apply(snapshot, |_| None);
        rig.video = replica.video().clone();
        rig.ctl.state_replaced();
        assert_eq!(rig.run(None, 5_000..65_000), NO_CHANGE);
        assert_eq!(rig.tick(at(65.0))[LEFT].stable.as_ref().unwrap().mode, PresentationMode::BrowserHdr);
    }

    #[test]
    fn reissue_reports_unchanged_decisions_again_and_unmanaged_displays_drop_out() {
        let mut rig = Rig::new();
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        rig.ctl.reissue_all();
        assert_eq!(rig.changes(at(0.4)).len(), 2);
        rig.ctl.reissue(&LEFT);
        assert_eq!(rig.changes(at(0.5)), HashSet::from([(LEFT, Correction::On)]));

        rig.managed = vec![RIGHT];
        let after = rig.tick(at(0.6));
        assert_eq!(after.keys().copied().collect::<Vec<_>>(), vec![RIGHT]);
        assert_eq!(rig.ctl.issued(&LEFT), None);
    }

    #[test]
    fn a_long_outage_never_writes_the_decision_from_before_it() {
        let mut rig = Rig::new();
        rig.env.focus(CHAT, LEFT);
        rig.tick(at(0.0));
        rig.tick(at(0.3));
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::On));

        // The service stays away past the grace period, so the tray releases every display. Meanwhile a
        // native HDR game starts on the left one.
        rig.ctl.forget_decisions();
        rig.env.focus(GAME, LEFT);
        rig.present(GAME, Format::R10G10B10A2_UNORM, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(40.0));
        rig.ctl.state_replaced();
        let changed = rig.run(Some(GAME), 40_000..41_000);
        assert_eq!(changed, [(40_300, LEFT, Correction::Off), (40_300, RIGHT, Correction::On)]);
    }

    #[test]
    fn a_short_disconnect_keeps_a_running_hdr_game_uncorrected() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        let first = rig.tick(at(2.3)).remove(LEFT).unwrap();
        assert_eq!(
            (first.verdict.mode, first.verdict.source),
            (PresentationMode::Unknown, Source::DxgiRundownFormat)
        );

        assert_eq!(rig.run(Some(GAME), 2_300..62_300), NO_CHANGE);
        let last = rig.tick(at(62.3)).remove(LEFT).unwrap();
        assert_eq!(last.verdict.mode, PresentationMode::Unknown);
        assert_eq!(last.stable.unwrap().mode, PresentationMode::Hdr10);
    }

    #[test]
    fn a_definite_sdr_verdict_still_turns_the_correction_on_after_the_hold() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..10_000), NO_CHANGE);
        // The game switches HDR off in its settings.
        let sdr = Observation::ColorSpaceSet {
            key: swapchain_of(GAME),
            color_space: ColorSpace::RGB_FULL_G22_NONE_P709,
        };
        rig.state.apply(&Stamped::new(at(10.0), sdr));
        assert_eq!(rig.run(Some(GAME), 10_000..15_000), [(12_000, LEFT, Correction::On)]);
    }

    #[test]
    fn unknown_still_means_sdr_for_an_owner_that_was_not_in_native_hdr() {
        // SDR, and Auto HDR on a 10-bit swapchain (HDR, but not the app's own).
        for color_space in [ColorSpace::RGB_FULL_G22_NONE_P709, ColorSpace::RGB_FULL_G10_NONE_P709] {
            let mut rig = Rig::new();
            rig.env.focus(GAME, LEFT);
            rig.present(GAME, Format::R10G10B10A2_UNORM, Some(color_space), at(0.0));
            rig.tick(at(0.0));
            rig.tick(at(0.3));
            assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::On));

            rig.reconnect_to_restarted_service(at(2.3));
            assert_eq!(rig.run(Some(GAME), 2_300..62_300), NO_CHANGE, "{color_space}");
            let stable = rig.tick(at(62.3)).remove(LEFT).unwrap().stable.unwrap();
            assert_eq!(stable.mode, PresentationMode::Sdr, "{color_space}");
        }
    }

    #[test]
    fn a_long_outage_leaves_no_hdr_mode_to_keep() {
        let mut rig = hdr_game_on_left();
        rig.ctl.forget_decisions();
        rig.reconnect_to_restarted_service(at(40.0));
        // The known gap: nothing says the game was in HDR, so its Unknown counts as SDR again.
        let changed = rig.run(Some(GAME), 40_000..41_000);
        assert_eq!(changed, [(40_300, LEFT, Correction::On), (40_300, RIGHT, Correction::On)]);
    }

    #[test]
    fn the_hold_begins_again_after_another_restart() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..10_000), NO_CHANGE);
        rig.reconnect_to_restarted_service(at(12.0));
        assert_eq!(rig.run(Some(GAME), 12_000..30_000), NO_CHANGE);
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
    }

    #[test]
    fn a_destroyed_swapchain_ends_the_hold() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        rig.destroy(swapchain_of(GAME), at(5.0));
        // Nothing left to present from at all, which still counts as SDR.
        assert_eq!(rig.tick(at(5.0))[LEFT].verdict.source, Source::None);
        assert_eq!(rig.run(None, 5_100..8_000), [(7_000, LEFT, Correction::On)]);
    }

    #[test]
    fn a_recreated_swapchain_ends_the_hold() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        // Recreated at the same address, its creation missed: first seen presenting, color space unknown.
        rig.destroy(swapchain_of(GAME), at(5.0));
        assert_eq!(rig.run(Some(GAME), 5_000..8_000), [(7_000, LEFT, Correction::On)]);
    }

    #[test]
    fn a_verdict_agreeing_with_the_stable_mode_lets_a_hold_begin_again() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        // Another swapchain of the game's says HDR10 for a second, then goes.
        rig.another_game_swapchain(0x999, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(5.0));
        let verdict = rig.tick(at(5.0)).remove(LEFT).unwrap().verdict;
        assert_eq!((verdict.mode, verdict.source), (PresentationMode::Hdr10, Source::Dxgi));
        rig.destroy(SwapChainKey { pid: GAME.pid, ptr: 0x999 }, at(6.0));
        assert_eq!(rig.run(Some(GAME), 6_000..66_000), NO_CHANGE);
    }

    #[test]
    fn a_hold_can_begin_again_once_the_stable_mode_has_changed() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        // The game turns HDR off and on again through swapchains of its own, beside the pre-session one.
        rig.another_game_swapchain(0x998, None, at(5.0));
        assert_eq!(rig.run(Some(GAME), 5_000..7_500), [(7_000, LEFT, Correction::On)]);
        rig.destroy(SwapChainKey { pid: GAME.pid, ptr: 0x998 }, at(7.5));
        rig.another_game_swapchain(0x999, Some(ColorSpace::RGB_FULL_G2084_NONE_P2020), at(7.5));
        assert_eq!(rig.run(Some(GAME), 7_500..8_100), [(8_000, LEFT, Correction::Off)]);
        rig.destroy(SwapChainKey { pid: GAME.pid, ptr: 0x999 }, at(8.1));
        assert_eq!(rig.tick(at(8.1))[LEFT].verdict.source, Source::DxgiRundownFormat);
        assert_eq!(rig.run(Some(GAME), 8_200..68_200), NO_CHANGE);
    }

    #[test]
    fn a_glance_shorter_than_the_settle_keeps_the_hold() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        // A glance at the chat window, back before it settles as the owner.
        rig.env.focus(CHAT, LEFT);
        assert_eq!(rig.run(Some(GAME), 5_000..5_200), NO_CHANGE);
        rig.env.focus(GAME, LEFT);
        assert_eq!(rig.run(Some(GAME), 5_200..65_200), NO_CHANGE);
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
    }

    #[test]
    fn a_settled_switch_away_and_back_leaves_no_mode_to_keep() {
        let mut rig = hdr_game_on_left();
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.run(Some(GAME), 2_300..5_000), NO_CHANGE);
        rig.env.focus(CHAT, LEFT);
        assert_eq!(rig.run(Some(GAME), 5_000..6_000), [(5_300, LEFT, Correction::On)]);
        // Back to the game: nothing says it was in HDR any more, so its Unknown counts as SDR.
        rig.env.focus(GAME, LEFT);
        assert_eq!(rig.run(Some(GAME), 6_000..66_000), NO_CHANGE);
        assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::On));
    }

    #[test]
    fn a_snapshot_sent_before_the_service_saw_the_game_still_lets_the_hold_begin() {
        for placeholder_first in [true, false] {
            let mut rig = hdr_game_on_left();
            let sc = rig.state.swapchain(swapchain_of(GAME)).unwrap();
            let rundown = Observation::SwapChainCreated { key: sc.key, desc: sc.desc, rundown: true };
            // The restarted service sends its snapshot before its session has reported anything.
            rig.state = PresentationState::new();
            rig.ctl.state_replaced();
            assert_eq!(rig.run(None, 2_300..2_600), NO_CHANGE);
            assert_eq!(rig.tick(at(2.6))[LEFT].verdict.source, Source::None);
            if placeholder_first {
                // The game's presents arrive before its rundown.
                assert_eq!(rig.run(Some(GAME), 2_700..3_000), NO_CHANGE);
            }
            rig.state.apply(&Stamped::new(at(3.0), rundown));
            let changed = rig.run(Some(GAME), 3_000..63_000);
            assert_eq!(changed, NO_CHANGE, "placeholder first: {placeholder_first}");
            assert_eq!(rig.ctl.issued(&LEFT), Some(Correction::Off));
        }
    }

    #[test]
    fn another_owner_does_not_inherit_the_hdr_mode() {
        let mut rig = hdr_game_on_left();
        rig.present(CHAT, Format::R10G10B10A2_UNORM, None, at(1.0));
        // The chat window takes the display while the service restarts.
        rig.env.focus(CHAT, LEFT);
        rig.reconnect_to_restarted_service(at(2.3));
        assert_eq!(rig.tick(at(2.3))[LEFT].verdict.source, Source::DxgiRundownFormat);
        assert_eq!(rig.run(Some(CHAT), 2_400..4_000), [(2_600, LEFT, Correction::On)]);
    }

    #[test]
    fn unknown_for_a_color_space_seen_is_not_held() {
        // A color space this build has no name for: Unknown, but not for want of history.
        let mut rig = hdr_game_on_left();
        let custom = Observation::ColorSpaceSet { key: swapchain_of(GAME), color_space: ColorSpace::CUSTOM };
        rig.state.apply(&Stamped::new(at(1.0), custom));
        assert_eq!(rig.run(Some(GAME), 1_000..4_000), [(3_000, LEFT, Correction::On)]);
    }
}
