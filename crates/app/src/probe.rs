//! `autogamma-cli probe`: the whole pipeline in one elevated console, printing every decision.
//!
//! Dry run by default. `--apply` also drives the gamma ramps, exactly as the tray would.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use autogamma_core::PresentationMode;
use autogamma_core::policy::{Correction, Reason};
use autogamma_core::protocol::ServerMessage;
use autogamma_core::resolve::Source;
use autogamma_display::{Display, DisplayId, active_displays};
use windows::Win32::Foundation::{FALSE, TRUE};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows::core::BOOL;

use crate::config::{Config, ConfigFile};
use crate::controller::{Assessment, Controller};
use crate::corrector::Corrector;
use crate::desktop::{Win32Desktop, window_owner};
use crate::live::LiveEnvironment;
use crate::pump::{PROBE_SESSION, Pump};
use crate::replica::{self, Replica};
use crate::win::{is_elevated, local_time};

#[derive(Clone, Copy, Debug)]
pub struct ProbeOptions {
    /// Drive the gamma ramps instead of only reporting.
    pub apply: bool,
    /// Print a health line this often.
    pub heartbeat: Duration,
}

const TICK: Duration = Duration::from_millis(100);
const DISPLAY_POLL: Duration = Duration::from_secs(3);
const RAMP_GUARD: Duration = Duration::from_secs(1);

pub fn run(opts: ProbeOptions) -> anyhow::Result<()> {
    if !is_elevated() {
        bail!(
            "the probe reads real-time ETW events, which needs administrator rights.\n\
             Run it from a terminal opened with \"Run as administrator\"."
        );
    }
    install_ctrl_handler()?;
    let mut probe = Probe::start(opts)?;
    let result = probe.run();
    probe.shutdown();
    ctrl_done();
    result
}

/// Everything the probe loop owns.
struct Probe {
    opts: ProbeOptions,
    config: Config,
    displays: Vec<Display>,
    managed: Vec<DisplayId>,
    pump: Pump,
    rx: Receiver<ServerMessage>,
    desktop: Win32Desktop,
    replica: Replica,
    controller: Controller<DisplayId>,
    corrector: Option<Corrector>,
    printed: HashMap<DisplayId, Key>,
    started: Instant,
}

impl Probe {
    fn start(opts: ProbeOptions) -> anyhow::Result<Self> {
        let config = load_config();
        let displays = active_displays().context("enumerating displays")?;
        let managed = config.managed_ids(&displays);
        println!(
            "autogamma probe ({}). Ctrl+C to stop.",
            if opts.apply { "APPLYING gamma corrections" } else { "dry run: pass --apply to drive gamma" }
        );
        print_displays(&displays, &managed);

        let pump = Pump::start(PROBE_SESSION, |failure| {
            eprintln!("ETW stopped delivering events ({failure}); restart the probe.");
        })
        .context("starting the ETW session")?;
        let rx = pump.subscribe();
        println!("ETW session '{PROBE_SESSION}' running; rundown requested.\n");
        Ok(Self {
            corrector: opts.apply.then(|| Corrector::new(config.gamma.into())),
            opts,
            config,
            displays,
            managed,
            pump,
            rx,
            desktop: Win32Desktop::new(),
            replica: Replica::new(),
            controller: Controller::default(),
            printed: HashMap::new(),
            started: Instant::now(),
        })
    }

    fn run(&mut self) -> anyhow::Result<()> {
        let mut last = [self.started; 5];
        let [last_tick, last_poll, last_prune, last_guard, last_health] = &mut last;
        while !STOP.load(Ordering::Relaxed) {
            let mut dirty = match self.rx.recv_timeout(TICK) {
                Ok(message) => self.replica.apply(message, window_owner),
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => bail!("the ETW stream ended unexpectedly"),
            };
            for message in self.rx.try_iter() {
                dirty |= self.replica.apply(message, window_owner);
            }
            // Focus changes are not events here, so tick on a short period as well as on state changes.
            if !dirty && !due(last_tick, TICK) {
                continue;
            }
            if due(last_poll, DISPLAY_POLL) {
                self.poll_displays()?;
            }
            let now = autogamma_etw::now();
            if due(last_prune, replica::PRUNE_INTERVAL) {
                self.replica.prune(now, replica::live_window);
            }
            self.tick(now);
            if due(last_guard, RAMP_GUARD)
                && let Some(corrector) = &mut self.corrector
            {
                let restored = corrector.verify_and_restore(|_| false);
                if restored > 0 {
                    println!("{}  re-applied {restored} ramp(s) something else overwrote", local_time());
                }
            }
            if due(last_health, self.opts.heartbeat) {
                print_health(&self.replica, &self.pump, self.started);
            }
        }
        Ok(())
    }

    fn poll_displays(&mut self) -> anyhow::Result<()> {
        let fresh = active_displays().context("enumerating displays")?;
        if fresh != self.displays {
            println!("{}  displays changed", local_time());
            let managed = self.config.managed_ids(&fresh);
            if let Some(corrector) = &mut self.corrector {
                // Displays that stopped being managed (HDR turned off, unplugged) go back to identity.
                for gone in
                    self.displays.iter().filter(|d| self.managed.contains(&d.id) && !managed.contains(&d.id))
                {
                    if let Some(still_here) = fresh.iter().find(|f| f.id == gone.id) {
                        let _ = corrector.release(still_here);
                    }
                }
                corrector.update_displays(&fresh);
            }
            self.displays = fresh;
            self.managed = managed;
            print_displays(&self.displays, &self.managed);
            self.controller.reissue_all();
            self.printed.clear();
        }
        Ok(())
    }

    fn tick(&mut self, now: autogamma_core::MonoTime) {
        self.desktop.follow_replica(&self.replica);
        let env = LiveEnvironment { desktop: &self.desktop, displays: &self.displays };
        let assessments = self.controller.tick(
            &env,
            self.replica.state(),
            self.replica.video(),
            &self.config.policy,
            &self.managed,
            now,
        );
        for a in &assessments {
            let Some(display) = self.displays.iter().find(|d| d.id == a.display) else { continue };
            let mut applied = None;
            if a.changed
                && let (Some(corrector), Some(stable)) = (&mut self.corrector, &a.stable)
            {
                let result = corrector.apply(display, stable.decision.correction);
                if result.is_err() {
                    self.controller.reissue(&a.display);
                }
                applied = Some(result);
            }
            let key = Key::of(a);
            if self.printed.get(&a.display) != Some(&key) || applied.as_ref().is_some_and(Result::is_err) {
                print_assessment(display, a, &env, applied.as_ref(), self.opts.apply);
                self.printed.insert(a.display.clone(), key);
            }
        }
    }

    /// Restores identity on every display we corrected. Runs on success and on error alike.
    fn shutdown(&mut self) {
        println!("\nstopping…");
        if let Some(corrector) = &mut self.corrector {
            for (display, e) in corrector.release_all() {
                eprintln!("could not restore identity gamma on {display}: {e}");
            }
        }
    }
}

/// Whether `period` has passed since `*last`; if so, restarts the period.
fn due(last: &mut Instant, period: Duration) -> bool {
    let due = last.elapsed() >= period;
    if due {
        *last = Instant::now();
    }
    due
}

fn load_config() -> Config {
    let loaded = ConfigFile::user().map_err(anyhow::Error::from).and_then(|mut f| {
        let config = f.load()?;
        println!("config: {}", f.path().display());
        Ok(config)
    });
    loaded.unwrap_or_else(|e| {
        eprintln!("using default settings: {e:#}");
        Config::default()
    })
}

fn print_displays(displays: &[Display], managed: &[DisplayId]) {
    for d in displays {
        let state = if d.hdr { format!("HDR, SDR white {:.0} nits", d.sdr_white_nits) } else { "SDR".into() };
        let role = if managed.contains(&d.id) { "managed" } else { "left alone" };
        println!("  {:<24} {:<14} {state:<28} {role}", d.friendly_name, d.gdi_name);
    }
}

/// What makes a probe line worth printing again.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Key {
    owner: Option<autogamma_core::arbiter::Owner>,
    raw: (PresentationMode, Source, Vec<(Source, PresentationMode)>),
    stable: Option<(PresentationMode, Correction, Reason)>,
}

impl Key {
    fn of(a: &Assessment<DisplayId>) -> Self {
        Self {
            owner: a.owner,
            raw: (a.verdict.mode, a.verdict.source, a.verdict.others.clone()),
            stable: a.stable.as_ref().map(|s| (s.mode, s.decision.correction, s.decision.reason)),
        }
    }
}

fn print_assessment(
    display: &Display,
    a: &Assessment<DisplayId>,
    env: &LiveEnvironment<'_>,
    applied: Option<&Result<(), autogamma_display::RampError>>,
    applying: bool,
) {
    use crate::controller::Environment as _;

    let mut line = format!("{}  {:<20}", local_time(), display.friendly_name);
    match a.owner {
        Some(o) => {
            let exe = env.exe_name(o.pid).unwrap_or_else(|| "?".into());
            let _ = write!(line, " {exe}[{}] {}", o.pid, o.window);
        }
        None => line.push_str(" (no window)"),
    }
    match &a.stable {
        None => line.push_str("  settling…"),
        Some(s) => {
            let _ =
                write!(line, "  {} → correction {} ({})", s.mode, s.decision.correction, s.decision.reason);
            // Unknown stabilizes to SDR, so only flag real differences.
            let raw = if a.verdict.mode == PresentationMode::Unknown {
                PresentationMode::Sdr
            } else {
                a.verdict.mode
            };
            if s.owner != a.owner || s.mode != raw {
                line.push_str(" [pending change]");
            }
        }
    }
    match applied {
        Some(Ok(())) => line.push_str("  ✓ applied"),
        Some(Err(e)) => {
            let _ = write!(line, "  ✗ apply failed: {e}");
        }
        None if !applying => line.push_str("  (dry run)"),
        None => {}
    }
    println!("{line}");
    println!("              raw {} via {}: {}", a.verdict.mode, a.verdict.source, a.verdict);
}

fn print_health(replica: &Replica, pump: &Pump, started: Instant) {
    let h = pump.hub().health();
    let (swapchains, surfaces, windows) = replica.state().counts();
    println!(
        "{}  -- up {}s: {} events ({} undecodable, {} lost, {} buffers lost), {} forwarded; \
         tracking {swapchains} swapchains, {surfaces} DWM surfaces, {windows} windows",
        local_time(),
        started.elapsed().as_secs(),
        h.events,
        h.decode_errors,
        h.events_lost,
        h.buffers_lost,
        h.forwarded,
    );
}

static STOP: AtomicBool = AtomicBool::new(false);
static DONE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

fn install_ctrl_handler() -> anyhow::Result<()> {
    // SAFETY: `on_ctrl` is a valid handler for the life of the process.
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), true) }.context("installing the Ctrl+C handler")
}

/// Ctrl+C and Ctrl+Break stop the loop. Closing the window, logoff and shutdown terminate the process
/// once the handler returns, so those wait (briefly) for the loop to restore gamma and stop the session.
unsafe extern "system" fn on_ctrl(kind: u32) -> BOOL {
    STOP.store(true, Ordering::Relaxed);
    if kind != CTRL_C_EVENT && kind != CTRL_BREAK_EVENT {
        let (done, signal) = &DONE;
        let guard = done.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = signal.wait_timeout_while(guard, Duration::from_secs(4), |done| !*done);
        return FALSE; // let the default handler terminate us
    }
    TRUE
}

fn ctrl_done() {
    let (done, signal) = &DONE;
    *done.lock().unwrap_or_else(PoisonError::into_inner) = true;
    signal.notify_all();
}
