//! The ETW side: one real-time session decoded into a shared presentation state, fanned out to
//! subscribers as a snapshot followed by a compacted event stream.
//!
//! Runs in the service (`LocalSystem`, session 0) for the tray, or in-process for the probe. Either way
//! subscribers see the same message sequence the pipe carries, so both paths share one consumer.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use autogamma_core::compact::{Compactor, CompactorConfig};
use autogamma_core::decode::{Provider, RawEvent, decode};
use autogamma_core::protocol::{Health, ServerMessage};
use autogamma_core::{MonoTime, PresentationState, Stamped};
use autogamma_etw::{Consumer, ConsumerFailure, EtwError, EventRecord, Session, SessionConfig};

/// Session name used by the service.
pub const SERVICE_SESSION: &str = "autogamma";
/// Session name used by `autogamma-cli probe`, so it can run next to the service.
pub const PROBE_SESSION: &str = "autogamma-probe";

/// How many messages a subscriber may fall behind before it is dropped (it then reconnects and gets a
/// fresh snapshot, which is cheaper than buffering without bound). Events are compacted to about one
/// per object per second, so this is minutes of slack. The queue is allocated in full per subscriber.
const SUBSCRIBER_BACKLOG: usize = 1 << 12;
/// Surfaces no window references are forgotten after this long without a DWM report.
pub const SURFACE_MAX_AGE: Duration = Duration::from_secs(30);
/// The service cannot ask whether a window still exists (it runs in another session), so window links
/// DWM has not mentioned for this long are dropped to bound memory. Clients prune exactly.
const LINK_MAX_AGE: Duration = Duration::from_hours(12);
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
const PRUNE_INTERVAL: Duration = Duration::from_secs(10);

/// Decoded state plus the subscribers that mirror it.
#[derive(Debug)]
pub struct Hub {
    inner: Mutex<HubInner>,
}

#[derive(Debug)]
struct HubInner {
    state: PresentationState,
    compactor: Compactor,
    subscribers: Vec<SyncSender<ServerMessage>>,
    health: Health,
    /// `(provider, id, version)` layouts that failed to decode, each logged once.
    bad_layouts: HashSet<(Provider, u16, u8)>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HubInner {
                state: PresentationState::new(),
                compactor: Compactor::new(CompactorConfig::default()),
                subscribers: Vec::new(),
                health: Health::default(),
                bad_layouts: HashSet::new(),
            }),
        }
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Feeds one ETW event. Runs on the consumer thread for every event, so it stays allocation-free on
    /// the hot path (presents and DWM heartbeats).
    pub fn on_event(&self, record: &EventRecord<'_>) {
        if let Some(raw) = record.as_raw_event() {
            self.on_raw(&raw, record.time());
        }
    }

    fn on_raw(&self, raw: &RawEvent<'_>, time: MonoTime) {
        let decoded = decode(raw);
        let mut inner = self.lock();
        inner.health.events += 1;
        match decoded {
            Ok(Some(observation)) => inner.ingest(Stamped::new(time, observation)),
            Ok(None) => {}
            Err(e) => {
                inner.health.decode_errors += 1;
                if inner.bad_layouts.insert((raw.provider, raw.id, raw.version)) {
                    tracing::warn!("{e}");
                }
            }
        }
    }

    /// A new subscriber: receives a snapshot of the current state, then every forwarded event and
    /// periodic health, in order. Dropping the receiver unsubscribes.
    #[must_use]
    pub fn subscribe(&self) -> Receiver<ServerMessage> {
        let (tx, rx) = sync_channel(SUBSCRIBER_BACKLOG);
        let mut inner = self.lock();
        // The channel is empty, so these cannot fail.
        let _ = tx.try_send(ServerMessage::Snapshot(Box::new(inner.state.clone())));
        let _ = tx.try_send(ServerMessage::Health(inner.health));
        inner.subscribers.push(tx);
        rx
    }

    #[must_use]
    pub fn health(&self) -> Health {
        self.lock().health
    }

    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    fn maintain(&self, now: MonoTime, prune: bool, health: Option<Health>) {
        let mut inner = self.lock();
        inner.compactor.prune(now, Duration::from_secs(60));
        if prune {
            inner
                .state
                .prune(now, SURFACE_MAX_AGE, |link| now.saturating_since(link.last_seen) <= LINK_MAX_AGE);
        }
        if let Some(stats) = health {
            inner.health.events_lost = stats.events_lost;
            inner.health.buffers_lost = stats.buffers_lost;
            let health = inner.health;
            inner.broadcast(&ServerMessage::Health(health));
        }
    }
}

impl HubInner {
    fn ingest(&mut self, stamped: Stamped) {
        let effect = self.state.apply(&stamped);
        if self.compactor.admit(&stamped, effect) {
            self.health.forwarded += 1;
            self.broadcast(&ServerMessage::Event(stamped));
        }
    }

    fn broadcast(&mut self, message: &ServerMessage) {
        self.subscribers.retain(|tx| match tx.try_send(message.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::warn!("subscriber fell {SUBSCRIBER_BACKLOG} messages behind; disconnecting it");
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
}

/// A running ETW session feeding a [`Hub`]. Stops the session on drop.
#[derive(Debug)]
pub struct Pump {
    hub: Arc<Hub>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    maintenance: Option<JoinHandle<()>>,
    consumer: Option<Consumer>,
    session: Option<Arc<Session>>,
}

impl Pump {
    /// Starts session `name`, enables the providers, attaches a consumer, and requests a rundown of
    /// swapchains that already exist. Needs administrator rights (or Performance Log Users).
    ///
    /// `on_failure` hears if events stop flowing while the pump runs (see [`Consumer::realtime`]).
    /// The hub then holds stale state while its health messages carry on, so the owner should stop.
    pub fn start(
        name: &str,
        on_failure: impl Fn(ConsumerFailure) + Send + Sync + 'static,
    ) -> Result<Self, EtwError> {
        let session = Arc::new(Session::start(&SessionConfig::realtime(name))?);
        // Process lifetimes first, so a recycled PID's start is seen before its new swapchains.
        for provider in [Provider::KernelProcess, Provider::DwmCore, Provider::Dxgi] {
            session.enable(provider)?;
        }
        let hub = Arc::new(Hub::default());
        let consumer = {
            let hub = Arc::clone(&hub);
            Consumer::realtime(name, move |event| hub.on_event(event), on_failure)?
        };
        // Rundown events go to whoever is connected when they are logged, so wait for the consumer.
        if !consumer.wait_attached(Duration::from_secs(5)) {
            tracing::warn!("ETW consumer not attached after 5 s; requesting rundown anyway");
        }
        for provider in Provider::ALL {
            let sub = provider.subscription();
            if let Some(keywords) = sub.rundown_keywords {
                session.capture_state(provider.guid(), sub.level, keywords)?;
            }
        }
        tracing::info!(session = name, "ETW pump running");

        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let maintenance = {
            let (hub, session, stop) = (Arc::clone(&hub), Arc::clone(&session), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("etw-maintenance".into())
                .spawn(move || maintenance_loop(&hub, &session, &stop))
                .map_err(|e| EtwError::Win32 { call: "spawn maintenance thread", source: e.into() })?
        };
        Ok(Self {
            hub,
            stop,
            maintenance: Some(maintenance),
            consumer: Some(consumer),
            session: Some(session),
        })
    }

    #[must_use]
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    #[must_use]
    pub fn subscribe(&self) -> Receiver<ServerMessage> {
        self.hub.subscribe()
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        {
            let (flag, wake) = &*self.stop;
            *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
            wake.notify_all();
        }
        if let Some(thread) = self.maintenance.take() {
            let _ = thread.join();
        }
        drop(self.consumer.take());
        if let Some(session) = self.session.take().and_then(Arc::into_inner) {
            match session.stop() {
                Ok(stats) => tracing::info!(?stats, "ETW session stopped"),
                Err(e) => tracing::warn!("stopping ETW session: {e}"),
            }
        }
    }
}

fn maintenance_loop(hub: &Hub, session: &Session, stop: &(Mutex<bool>, Condvar)) {
    let (flag, wake) = stop;
    let mut last_prune = Instant::now();
    let mut last_health = Instant::now();
    let mut lost = (0u64, 0u64);
    let mut stopped = flag.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        stopped = wake
            .wait_timeout_while(stopped, Duration::from_secs(1), |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        if *stopped {
            return;
        }
        let prune = last_prune.elapsed() >= PRUNE_INTERVAL;
        if prune {
            last_prune = Instant::now();
        }
        let health = (last_health.elapsed() >= HEALTH_INTERVAL).then(|| {
            last_health = Instant::now();
            let stats = session.stats().unwrap_or_else(|e| {
                tracing::warn!("querying ETW session: {e}");
                autogamma_etw::SessionStats::default()
            });
            let now_lost = (u64::from(stats.events_lost), u64::from(stats.realtime_buffers_lost));
            if now_lost != lost {
                tracing::warn!(events_lost = now_lost.0, buffers_lost = now_lost.1, "ETW is dropping events");
                lost = now_lost;
            }
            Health { events_lost: lost.0, buffers_lost: lost.1, ..Health::default() }
        });
        hub.maintain(autogamma_etw::now(), prune, health);
    }
}

#[cfg(test)]
mod tests {
    use autogamma_core::decode::{PointerSize, dwm};
    use autogamma_core::{Format, Hwnd, Observation, SurfaceLuid, SwapChainDesc, SwapChainKey};

    use super::*;

    fn at(ms: u64) -> MonoTime {
        MonoTime::from_ticks(1_000_000_000 + ms * 10_000)
    }

    #[test]
    fn subscribers_get_snapshot_then_compacted_events() {
        let hub = Hub::default();
        let key = SwapChainKey::new(10, 0x1000);
        let desc = SwapChainDesc {
            hwnd: Some(Hwnd(0x55)),
            format: Format::B8G8R8A8_UNORM,
            ..SwapChainDesc::UNKNOWN
        };
        hub.lock().ingest(Stamped::new(at(0), Observation::SwapChainCreated { key, desc, rundown: false }));

        let rx = hub.subscribe();
        let ServerMessage::Snapshot(snapshot) = rx.try_recv().unwrap() else { panic!("snapshot first") };
        assert!(snapshot.swapchain(key).is_some());
        assert!(matches!(rx.try_recv().unwrap(), ServerMessage::Health(_)));

        // Presents every 16 ms for 2.5 s: only the first and one per heartbeat get through.
        for i in 0..=156 {
            hub.lock().ingest(Stamped::new(at(i * 16), Observation::Presented { key }));
        }
        let forwarded = rx.try_iter().count();
        assert_eq!(forwarded, 3, "first present, then 1 s heartbeats");
        assert_eq!(hub.health().forwarded, 4);
    }

    #[test]
    fn dwm_events_in_an_unverified_layout_are_counted_and_logged_once_per_version() {
        let hub = Hub::default();
        let mut flip = [0u8; 44];
        flip[..8].copy_from_slice(&0x30596u64.to_le_bytes());
        flip[36..].copy_from_slice(&0x0E63_3660u64.to_le_bytes());
        let event = |version| RawEvent {
            provider: Provider::DwmCore,
            id: dwm::WINDOWED_FLIP_CONSUMED,
            version,
            pid: autogamma_core::Pid(1),
            pointer_size: PointerSize::Eight,
            data: &flip,
        };
        for version in [1, 1, 2, 1, 0] {
            hub.on_raw(&event(version), at(0));
        }
        let inner = hub.lock();
        assert_eq!((inner.health.events, inner.health.decode_errors), (5, 4));
        let logged: HashSet<_> = [1, 2].map(|v| (Provider::DwmCore, dwm::WINDOWED_FLIP_CONSUMED, v)).into();
        assert_eq!(inner.bad_layouts, logged);
        assert!(
            inner.state.window_link(Hwnd(0x30596)).is_some_and(|l| l.surface == SurfaceLuid(0x0E63_3660))
        );
    }

    #[test]
    fn dropped_receivers_unsubscribe() {
        let hub = Hub::default();
        drop(hub.subscribe());
        let _kept = hub.subscribe();
        hub.lock().ingest(Stamped::new(
            at(0),
            Observation::ProcessStarted { pid: autogamma_core::Pid(1), parent: autogamma_core::Pid(0) },
        ));
        hub.maintain(at(1), false, Some(Health::default()));
        assert_eq!(hub.subscriber_count(), 1);
    }
}
