//! The decision loop: who owns each display, what they present, and whether to correct.
//!
//! Pure over an [`Environment`], so the whole pipeline from focus changes to corrections is testable
//! without a desktop. The caller applies the corrections it returns.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;

use autogamma_core::arbiter::{Arbiter, Focus, Owner};
use autogamma_core::policy::{Correction, Decision, Policy};
use autogamma_core::resolve::{Desktop, ResolveConfig, Target, Verdict, resolve};
use autogamma_core::stabilizer::{Stabilizer, StabilizerConfig};
use autogamma_core::{MonoTime, Pid, PresentationMode, PresentationState};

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

#[derive(Clone, Copy, Debug, Default)]
pub struct ControllerConfig {
    pub resolve: ResolveConfig,
    pub stabilize: StabilizerConfig,
}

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
}

#[derive(Debug)]
pub struct Controller<D> {
    cfg: ControllerConfig,
    arbiter: Arbiter<D>,
    slots: HashMap<D, Slot>,
}

impl<D: Clone + Eq + Hash + fmt::Debug> Controller<D> {
    #[must_use]
    pub fn new(cfg: ControllerConfig) -> Self {
        Self { cfg, arbiter: Arbiter::new(), slots: HashMap::new() }
    }

    /// Re-evaluates every display in `managed`. Displays that are no longer managed are forgotten (the
    /// caller restores them).
    pub fn tick<E>(
        &mut self,
        env: &E,
        state: &PresentationState,
        policy: &Policy,
        managed: &[D],
        now: MonoTime,
    ) -> Vec<Assessment<D>>
    where
        E: Environment<Display = D>,
    {
        self.arbiter.update(env.focus(), |owner| env.shown_on(owner));
        self.slots.retain(|display, _| managed.contains(display));

        managed
            .iter()
            .map(|display| {
                let stabilize = self.cfg.stabilize;
                let slot = self
                    .slots
                    .entry(display.clone())
                    .or_insert_with(|| Slot { stabilizer: Stabilizer::new(stabilize), issued: None });
                let owner = self.arbiter.owner(display);
                let verdict = owner.map_or_else(Verdict::unknown, |o| {
                    resolve(state, Target { window: o.window, pid: o.pid }, now, env, &self.cfg.resolve)
                });
                slot.stabilizer.update(owner, verdict.mode, now);

                let stable = slot.stabilizer.stable().map(|(owner, mode)| {
                    let exe = owner.and_then(|o| env.exe_name(o.pid));
                    Stable { owner, mode, decision: policy.decide(mode, exe.as_deref()), exe }
                });
                let wanted = stable.as_ref().map(|s| s.decision.correction);
                let changed = wanted.is_some() && wanted != slot.issued;
                if changed {
                    slot.issued = wanted;
                }
                Assessment { display: display.clone(), owner, verdict, stable, changed }
            })
            .collect()
    }

    /// When the next tick could promote a pending verdict, so the caller can schedule a timer.
    #[must_use]
    pub fn next_deadline(&self) -> Option<MonoTime> {
        self.slots.values().filter_map(|s| s.stabilizer.deadline()).min()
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
    use std::time::Duration;

    use autogamma_core::policy::Reason;
    use autogamma_core::{
        ColorSpace, Format, Hwnd, Observation, Stamped, SwapChainDesc, SwapChainKey, arbiter::Owner as O,
    };

    use super::*;

    const T0: MonoTime = MonoTime::from_ticks(10_000_000_000);
    const GAME: O = O { window: Hwnd(0x100), pid: Pid(10) };
    const CHAT: O = O { window: Hwnd(0x200), pid: Pid(20) };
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
        fn children_of(&self, _: Pid) -> Vec<Pid> {
            Vec::new()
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
        policy: Policy,
        ctl: Controller<&'static str>,
        managed: Vec<&'static str>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                env: FakeEnv::new(),
                state: PresentationState::new(),
                policy: Policy::default(),
                ctl: Controller::new(ControllerConfig::default()),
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
                .tick(&self.env, &self.state, &self.policy, &self.managed, t)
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
}
