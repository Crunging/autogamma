//! The ETW side: one real-time session decoded into a shared presentation state, fanned out to
//! subscribers as a snapshot followed by a compacted event stream and thinned video decoding reports.
//!
//! Runs in the service (`LocalSystem`, session 0); the pipe carries each subscriber's message sequence
//! to a client.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use autogamma_core::compact::Compactor;
use autogamma_core::decode::{Decoded, Provider, RawEvent, VideoEvent, decode};
use autogamma_core::protocol::ServerMessage;
use autogamma_core::video::VideoDecoders;
use autogamma_core::{MonoTime, Observation, PresentationState, Stamped};
use autogamma_etw::{Consumer, EtwError, EventRecord, Session, SessionStats};

use crate::logging::news;

/// Session name used by the service.
pub const SERVICE_SESSION: &str = "autogamma";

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
/// The compactor forgets objects not forwarded for this long. Only memory depends on how soon after
/// that it does: an object this old is forwarded again at its next event either way.
const COMPACTOR_MAX_AGE: Duration = Duration::from_mins(1);

/// Decoded state plus the subscribers that mirror it.
#[derive(Debug)]
pub struct Hub {
    inner: Mutex<HubInner>,
}

#[derive(Debug)]
struct HubInner {
    state: PresentationState,
    compactor: Compactor,
    video: VideoDecoders,
    subscribers: Vec<SyncSender<ServerMessage>>,
    /// `(provider, id, version)` layouts that failed to decode, each logged once.
    bad_layouts: HashSet<(Provider, u16, u8)>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HubInner {
                state: PresentationState::new(),
                compactor: Compactor::default(),
                video: VideoDecoders::new(),
                subscribers: Vec::new(),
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
    /// the hot path (presents, DWM heartbeats and decoded video frames).
    fn on_event(&self, record: &EventRecord<'_>) {
        if let Some(raw) = record.as_raw_event() {
            self.on_raw(&raw, record.time());
        }
    }

    fn on_raw(&self, raw: &RawEvent<'_>, time: MonoTime) {
        let decoded = decode(raw);
        let mut inner = self.lock();
        match decoded {
            Ok(Some(Decoded::Observation(observation))) => inner.ingest(Stamped::new(time, observation)),
            Ok(Some(Decoded::Video(event))) => inner.ingest_video(event, time),
            Ok(None) => {}
            Err(e) => {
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
        // The channel is empty, so this cannot fail.
        let _ = tx.try_send(ServerMessage::Snapshot(Box::new(inner.state.clone())));
        inner.subscribers.push(tx);
        rx
    }

    /// Prunes the compactor and the state, then tells every subscriber the service is alive.
    fn maintain(&self, now: MonoTime) {
        let mut inner = self.lock();
        inner.compactor.prune(now, COMPACTOR_MAX_AGE);
        inner.state.prune(now, SURFACE_MAX_AGE, |link| now.saturating_since(link.last_seen) <= LINK_MAX_AGE);
        inner.video.prune(now);
        inner.broadcast(&ServerMessage::Health);
    }
}

impl HubInner {
    fn ingest(&mut self, stamped: Stamped) {
        if let Observation::ProcessStarted { pid, .. } | Observation::ProcessExited { pid } =
            stamped.observation
        {
            self.video.forget_process(pid, stamped.time);
        }
        let effect = self.state.apply(&stamped);
        if self.compactor.admit(&stamped, effect) {
            self.broadcast(&ServerMessage::Event(stamped));
        }
    }

    fn ingest_video(&mut self, event: VideoEvent, time: MonoTime) {
        if let Some(report) = self.video.apply(event, time) {
            self.broadcast(&ServerMessage::Video(report));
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
    stop: Sender<()>,
    maintenance: Option<JoinHandle<()>>,
    consumer: Option<Consumer>,
    session: Option<Arc<Session>>,
}

impl Pump {
    /// Starts session `name`, enables the providers, attaches a consumer, and requests a rundown of
    /// swapchains that already exist. Needs administrator rights (or Performance Log Users).
    ///
    /// `on_failure` hears why, if events stop flowing while the pump runs (see [`Consumer::realtime`]).
    /// The hub then holds stale state while its health messages carry on, so the owner should stop.
    pub fn start(name: &str, on_failure: impl Fn(String) + Send + Sync + 'static) -> Result<Self, EtwError> {
        let session = Arc::new(Session::start(name)?);
        // Process lifetimes first, so a recycled PID's start is seen before its new swapchains.
        for provider in [Provider::KernelProcess, Provider::DwmCore, Provider::Dxgi, Provider::Direct3D11] {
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
        request_rundown(&session)?;
        tracing::info!(session = name, "ETW pump running");

        let (stop, stopped) = channel();
        let maintenance = {
            let (hub, session) = (Arc::clone(&hub), Arc::clone(&session));
            std::thread::Builder::new()
                .name("etw-maintenance".into())
                .spawn(move || maintenance_loop(&hub, &session, &stopped))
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
}

impl Drop for Pump {
    fn drop(&mut self) {
        let _ = self.stop.send(());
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

/// Asks the providers that can for what already exists: the swapchains, as rundown events.
fn request_rundown(session: &Session) -> Result<(), EtwError> {
    Provider::ALL.into_iter().try_for_each(|provider| session.capture_state(provider))
}

/// Wakes every [`HEALTH_INTERVAL`] to prune, ask for a rundown after lost events and send health, and
/// returns at once on a stop.
fn maintenance_loop(hub: &Hub, session: &Session, stopped: &Receiver<()>) {
    let mut lost = (0u64, 0u64);
    let mut rundown_error = None;
    every(HEALTH_INTERVAL, stopped, || {
        // A rundown describes only swapchains that exist, so it can restore what was lost with the
        // events and nothing else. A destroy among them stays lost: a swapchain the rundown leaves out
        // may be one whose process has yet to answer, and forgetting a live swapchain is worse than
        // keeping a dead one.
        if newly_lost(&mut lost, session.stats()) {
            let failed = request_rundown(session).err().map(|e| e.to_string());
            if news(&mut rundown_error, failed)
                && let Some(e) = &rundown_error
            {
                tracing::warn!("requesting a rundown after lost events: {e}");
            }
        }
        hub.maintain(autogamma_etw::now());
    });
}

/// Calls `tick` every `interval` until something is sent on `stopped` or its sender is gone, and returns
/// at once then.
fn every(interval: Duration, stopped: &Receiver<()>, mut tick: impl FnMut()) {
    while stopped.recv_timeout(interval) == Err(RecvTimeoutError::Timeout) {
        tick();
    }
}

/// Whether the session's counts of lost events and buffers went up since `lost`, which follows them.
fn newly_lost(lost: &mut (u64, u64), stats: Result<SessionStats, EtwError>) -> bool {
    let stats = match stats {
        Ok(stats) => stats,
        Err(e) => {
            tracing::warn!("querying ETW session: {e}");
            return false;
        }
    };
    let now_lost = (u64::from(stats.events_lost), u64::from(stats.realtime_buffers_lost));
    if now_lost == *lost {
        return false;
    }
    *lost = now_lost;
    tracing::warn!(
        events_lost = lost.0,
        buffers_lost = lost.1,
        "ETW is dropping events; asking for a rundown"
    );
    true
}

#[cfg(test)]
mod tests {
    use autogamma_core::decode::{OPCODE_START, OPCODE_STOP, PointerSize, d3d11, dwm};
    use autogamma_core::video::VideoDecoded;
    use autogamma_core::{Format, Hwnd, Pid, SurfaceLuid, SwapChainDesc, SwapChainKey};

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

        // Presents every 16 ms for 2.5 s: only the first and one per heartbeat get through.
        for i in 0..=156 {
            hub.lock().ingest(Stamped::new(at(i * 16), Observation::Presented { key }));
        }
        let forwarded = rx.try_iter().count();
        assert_eq!(forwarded, 3, "first present, then 1 s heartbeats");
    }

    #[test]
    fn dwm_events_in_an_unverified_layout_are_logged_once_per_version() {
        let hub = Hub::default();
        let mut flip = [0u8; 44];
        flip[..8].copy_from_slice(&0x30596u64.to_le_bytes());
        flip[36..].copy_from_slice(&0x0E63_3660u64.to_le_bytes());
        let event = |version| RawEvent {
            provider: Provider::DwmCore,
            id: dwm::WINDOWED_FLIP_CONSUMED,
            version,
            task: 0,
            opcode: 0,
            pid: Pid(1),
            tid: 1,
            pointer_size: PointerSize::Eight,
            data: &flip,
        };
        for version in [1, 1, 2, 1, 0] {
            hub.on_raw(&event(version), at(0));
        }
        let inner = hub.lock();
        let logged: HashSet<_> = [1, 2].map(|v| (Provider::DwmCore, dwm::WINDOWED_FLIP_CONSUMED, v)).into();
        assert_eq!(inner.bad_layouts, logged);
        assert!(
            inner.state.window_link(Hwnd(0x30596)).is_some_and(|l| l.surface == SurfaceLuid(0x0E63_3660))
        );
    }

    /// Feeds a Direct3D 11 event of process 20, thread 7, as the session delivers it.
    fn d3d11(hub: &Hub, id: u16, task: u16, opcode: u8, data: &[u8], ms: u64) {
        let raw = RawEvent {
            provider: Provider::Direct3D11,
            id,
            version: 0,
            task,
            opcode,
            pid: Pid(20),
            tid: 7,
            pointer_size: PointerSize::Eight,
            data,
        };
        hub.on_raw(&raw, at(ms));
    }

    /// A decoder at 0xD0 created at `from` ms with `output` (a DXGI format number), or with its creation
    /// missed, then decoding at 60 fps for 1.2 s.
    fn play(hub: &Hub, output: Option<u32>, from: u64) {
        if let Some(output) = output {
            let mut start = vec![0u8; 8 + 16 + 4 + 4];
            start.extend(output.to_le_bytes());
            start.extend([0u8; 8 + 8 + 8]); // the configuration and ppDecoder
            let mut stop = 0u32.to_le_bytes().to_vec();
            stop.extend(0xD0u64.to_le_bytes());
            let task = d3d11::TASK_CREATE_VIDEO_DECODER;
            d3d11(hub, d3d11::CREATE_VIDEO_DECODER_START, task, OPCODE_START, &start, from);
            d3d11(hub, d3d11::CREATE_VIDEO_DECODER_STOP, task, OPCODE_STOP, &stop, from + 2);
        }
        let mut frame = 0x1000u64.to_le_bytes().to_vec();
        frame.extend(0xD0u64.to_le_bytes());
        frame.extend([0u8; 8 + 4 + 8]); // the output view, ContentKeySize and pContentKey
        for i in 0..72 {
            let t = from + 10 + i * 17;
            d3d11(
                hub,
                d3d11::DECODER_BEGIN_FRAME_START,
                d3d11::TASK_DECODER_BEGIN_FRAME,
                OPCODE_START,
                &frame,
                t,
            );
        }
    }

    fn reports(rx: &Receiver<ServerMessage>) -> Vec<VideoDecoded> {
        rx.try_iter()
            .filter_map(|m| match m {
                ServerMessage::Video(report) => Some(report),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn possible_hdr_frames_are_reported_twice_a_second_and_8_bit_ones_not_at_all() {
        let hub = Hub::default();
        let rx = hub.subscribe();
        play(&hub, Some(104), 0); // P010
        let sent = reports(&rx);
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent.iter().all(|r| r.pid == Pid(20)), "{sent:?}");

        // The process exits; a new one under its ID decodes NV12 with a decoder at the same address.
        let restart = |ms| {
            hub.lock().ingest(Stamped::new(at(ms), Observation::ProcessExited { pid: Pid(20) }));
            hub.lock().ingest(Stamped::new(at(ms + 1_000), Observation::ProcessStarted { pid: Pid(20) }));
        };
        restart(5_000);
        play(&hub, Some(103), 6_000); // NV12
        let sent = reports(&rx);
        assert!(sent.is_empty(), "{sent:?}");

        // Its decoders go with it: the next one's, its creation missed, may be HDR.
        restart(8_000);
        play(&hub, None, 9_000);
        assert_eq!(reports(&rx).len(), 3);
    }

    #[test]
    fn maintenance_ticks_until_stopped_and_stops_at_once() {
        let run = |interval| {
            let (stop, stopped) = channel();
            let ticks = std::thread::spawn(move || {
                let mut ticks = 0;
                every(interval, &stopped, || ticks += 1);
                ticks
            });
            (stop, ticks)
        };
        let (stop, ticking) = run(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(50));
        stop.send(()).unwrap();
        assert!(ticking.join().unwrap() > 0);

        // A stop does not wait out the interval, whether the pump says so or is gone.
        let started = std::time::Instant::now();
        let (stop, told) = run(HEALTH_INTERVAL);
        stop.send(()).unwrap();
        let (stop, gone) = run(HEALTH_INTERVAL);
        drop(stop);
        assert_eq!((told.join().unwrap(), gone.join().unwrap()), (0, 0));
        assert!(started.elapsed() < HEALTH_INTERVAL / 2, "{:?}", started.elapsed());
    }

    #[test]
    fn a_failed_query_is_no_news_of_lost_events() {
        let mut lost = (0, 0);
        let stats = |events_lost, realtime_buffers_lost| {
            Ok(SessionStats { events_lost, realtime_buffers_lost, ..SessionStats::default() })
        };
        assert!(!newly_lost(&mut lost, stats(0, 0)));
        assert!(newly_lost(&mut lost, stats(3, 1)));
        assert!(!newly_lost(&mut lost, stats(3, 1)));
        assert!(!newly_lost(&mut lost, Err(EtwError::AccessDenied)));
        assert!(!newly_lost(&mut lost, stats(3, 1)), "the counts are where they were");
        assert!(newly_lost(&mut lost, stats(4, 1)));
    }

    #[test]
    fn dropped_receivers_unsubscribe() {
        let hub = Hub::default();
        drop(hub.subscribe());
        let _kept = hub.subscribe();
        hub.lock().ingest(Stamped::new(at(0), Observation::ProcessStarted { pid: Pid(1) }));
        hub.maintain(at(1));
        assert_eq!(hub.lock().subscribers.len(), 1);
    }
}
