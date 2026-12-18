//! Thinning the observation stream between the service and its clients.
//!
//! Raw volume is dominated by liveness: a present per frame per swapchain and hundreds of identical
//! DWM surface reports a second. Clients only need changes plus enough liveness to know what is on
//! screen, so refreshes are forwarded at most once per heartbeat per object.

use std::collections::HashMap;
use std::time::Duration;

use crate::state::Effect;
use crate::{Hwnd, MonoTime, Observation, Pid, Stamped, SurfaceLuid, SwapChainKey};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Subject {
    Presents(SwapChainKey),
    Window(Hwnd),
    Surface(SurfaceLuid),
}

#[derive(Debug, Default)]
pub struct Compactor {
    last_forwarded: HashMap<Subject, MonoTime>,
}

impl Compactor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether to forward `s`, given what applying it to the state did.
    pub fn admit(&mut self, s: &Stamped, effect: Effect) -> bool {
        match s.observation {
            Observation::SwapChainDestroyed { key } => {
                self.last_forwarded.remove(&Subject::Presents(key));
            }
            Observation::ProcessExited { pid } | Observation::ProcessStarted { pid, .. } => {
                self.forget_pid(pid);
            }
            _ => {}
        }
        let subject = subject_of(&s.observation);
        match (effect, subject) {
            (Effect::Ignored, _) => false,
            (Effect::Changed, _) | (Effect::Refreshed, None) => {
                if let Some(subject) = subject {
                    self.last_forwarded.insert(subject, s.time);
                }
                true
            }
            (Effect::Refreshed, Some(subject)) => {
                let heartbeat = heartbeat(subject);
                let due = self
                    .last_forwarded
                    .get(&subject)
                    .is_none_or(|&t| s.time.saturating_since(t) >= heartbeat);
                if due {
                    self.last_forwarded.insert(subject, s.time);
                }
                due
            }
        }
    }

    /// Bounds memory: forgets objects not forwarded for `max_age`.
    pub fn prune(&mut self, now: MonoTime, max_age: Duration) {
        self.last_forwarded.retain(|_, t| now.saturating_since(*t) <= max_age);
    }

    fn forget_pid(&mut self, pid: Pid) {
        self.last_forwarded.retain(|s, _| !matches!(s, Subject::Presents(k) if k.pid == pid));
    }
}

const fn heartbeat(subject: Subject) -> Duration {
    match subject {
        Subject::Presents(_) | Subject::Window(_) => Duration::from_secs(1),
        Subject::Surface(_) => Duration::from_secs(5),
    }
}

fn subject_of(o: &Observation) -> Option<Subject> {
    match *o {
        Observation::Presented { key } => Some(Subject::Presents(key)),
        Observation::DwmWindowFlip { hwnd, .. } => Some(Subject::Window(hwnd)),
        Observation::DwmSurface { surface, .. } => Some(Subject::Surface(surface)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PresentationState;

    const T0: MonoTime = MonoTime::from_ticks(1_000_000_000);

    fn at(millis: u64) -> MonoTime {
        T0 + Duration::from_millis(millis)
    }

    #[test]
    fn presents_are_thinned_to_heartbeats_and_replica_stays_equivalent() {
        let (mut origin, mut replica) = (PresentationState::new(), PresentationState::new());
        let mut c = Compactor::new();
        let key = SwapChainKey::new(1, 0xA);
        let mut forwarded = 0;
        for frame in 0..600u64 {
            let s = Stamped::new(at(frame * 1000 / 120), Observation::Presented { key }); // 5 s at 120 fps
            let effect = origin.apply(&s);
            if c.admit(&s, effect) {
                replica.apply(&s);
                forwarded += 1;
            }
        }
        assert_eq!(forwarded, 5);
        let (o, r) = (origin.swapchain(key).unwrap(), replica.swapchain(key).unwrap());
        assert!(o.last_present.unwrap().saturating_since(r.last_present.unwrap()) <= Duration::from_secs(1));
    }

    #[test]
    fn changes_always_pass_and_ignored_never_do() {
        let mut c = Compactor::new();
        let s = Stamped::new(T0, Observation::DwmWindowFlip { hwnd: Hwnd(1), surface: SurfaceLuid(1) });
        assert!(c.admit(&s, Effect::Changed));
        assert!(c.admit(&s, Effect::Changed));
        assert!(!c.admit(&s, Effect::Refreshed));
        assert!(!c.admit(&s, Effect::Ignored));
        let later = Stamped { time: at(1000), ..s };
        assert!(c.admit(&later, Effect::Refreshed));
    }

    #[test]
    fn exit_forgets_presents() {
        let mut c = Compactor::new();
        let key = SwapChainKey::new(7, 1);
        assert!(c.admit(&Stamped::new(T0, Observation::Presented { key }), Effect::Changed));
        c.admit(&Stamped::new(T0, Observation::ProcessExited { pid: Pid(7) }), Effect::Changed);
        assert!(c.last_forwarded.is_empty());
        c.prune(T0, Duration::ZERO);
    }
}
