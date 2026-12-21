//! `autogamma-cli inspect`: what the running service sees for an app, live, without elevation.
//!
//! Mirrors the service's state over its pipe, as the tray does, and prints the resolver's verdict for
//! the app's windows next to every swapchain of its process tree and the video it decodes, whenever any
//! of that changes.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use autogamma_core::protocol::write_message;
use autogamma_core::resolve::{Desktop as _, Evidence, Target, resolve};
use autogamma_core::state::{History, SwapChain};
use autogamma_core::video::{ProcessVideo, VideoActivity};
use autogamma_core::{MonoTime, Pid, PresentationState};

use crate::desktop::{
    Win32Desktop, foreground_window, top_level_windows, visible_monitor, window_class, window_owner,
};
use crate::pipe::Link;
use crate::replica::Replica;
use crate::win::local_time;

#[derive(Clone, Debug, Default)]
pub struct InspectOptions {
    /// Inspect this executable's visible windows; `None` follows the foreground window.
    pub exe: Option<String>,
    /// Stop after this long; `None` runs until Ctrl+C.
    pub duration: Option<Duration>,
    /// Save every message from the service here, in the pipe's framing (the greeting excepted).
    pub record: Option<PathBuf>,
}

/// How often the report is rebuilt (and printed, if it changed).
const TICK: Duration = Duration::from_millis(250);

pub fn run(opts: &InspectOptions) -> anyhow::Result<()> {
    let mut link = Link::connect().context("connecting to the autogamma service")?;
    println!("connected to the autogamma service {}. Ctrl+C to stop.", link.service_version);
    let mut record =
        opts.record.as_deref().map(|path| start_recording(path, &mut io::stderr())).transpose()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("service-link".into()).spawn(move || {
        while let Ok(message) = link.receive() {
            // Unbuffered, so stopping with Ctrl+C loses nothing.
            if let Some(file) = &mut record
                && let Err(e) = write_message(file, &message)
            {
                eprintln!("recording stopped: {e}");
                record = None;
            }
            if tx.send(message).is_err() {
                return;
            }
        }
    })?;

    let desktop = Win32Desktop::new();
    let mut replica = Replica::new();
    let mut shown: Option<String> = None;
    let started = Instant::now();
    let mut next_report = started;
    while opts.duration.is_none_or(|d| started.elapsed() < d) {
        match rx.recv_timeout(TICK) {
            Ok(message) => {
                replica.apply(message, window_owner);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the service closed the connection"),
        }
        for message in rx.try_iter() {
            replica.apply(message, window_owner);
        }
        if !replica.synced() || Instant::now() < next_report {
            continue;
        }
        next_report = Instant::now() + TICK;
        desktop.follow_replica(&replica);
        let report = Report::take(
            replica.state(),
            replica.video(),
            &desktop,
            opts.exe.as_deref(),
            autogamma_etw::now(),
        )?;
        if shown.as_ref() != Some(&report.key) {
            println!("\n[{}]\n{}", local_time(), report.text);
            shown = Some(report.key);
        }
    }
    Ok(())
}

/// One rendering of the target: `text` for people, `key` for change detection (no ages or counters).
struct Report {
    key: String,
    text: String,
}

impl Report {
    fn take(
        state: &PresentationState,
        video: &VideoActivity,
        desktop: &Win32Desktop,
        exe: Option<&str>,
        now: MonoTime,
    ) -> anyhow::Result<Self> {
        let owned = |window| Some(Target { window, pid: window_owner(window)? });
        let (targets, roots): (Vec<Target>, Vec<Pid>) = if let Some(exe) = exe {
            let pids = desktop.processes_named(exe).context("listing processes")?;
            let targets = top_level_windows()
                .into_iter()
                .filter_map(owned)
                .filter(|t| pids.contains(&t.pid) && visible_monitor(t.window).is_some())
                .collect();
            (targets, pids)
        } else {
            let target = foreground_window().and_then(owned);
            if let Some(target) = target {
                desktop.front_window(target.window, target.pid);
            }
            (target.into_iter().collect(), target.map(|t| t.pid).into_iter().collect())
        };

        let mut report = Self { key: String::new(), text: String::new() };
        let mut chosen = BTreeSet::new();
        if targets.is_empty() {
            report.line("no visible window", "none");
        }
        for target in &targets {
            let verdict = resolve(state, video, *target, now, desktop);
            let name = desktop.exe_name(target.pid).unwrap_or_else(|| format!("pid {}", target.pid));
            let class = window_class(target.window).unwrap_or_default();
            let mut key = format!("{}|{}|{}", target.window, verdict.mode, verdict.source);
            if let Evidence::Dxgi { swapchain, matched_by, .. } = &verdict.evidence {
                chosen.insert(swapchain.key);
                let _ = write!(key, "|{}|{matched_by}", swapchain.key);
            }
            report.line(
                &format!(
                    "{name} window {} ({class}): {} from {}\n  {verdict}",
                    target.window, verdict.mode, verdict.source
                ),
                &key,
            );
            for (source, mode) in &verdict.others {
                report.line(&format!("  also {source}: {mode}"), &format!("{source}={mode}"));
            }
        }

        let tree = process_tree(desktop, &roots);
        let mut swapchains: Vec<&SwapChain> =
            state.swapchains().filter(|s| tree.contains(&s.key.pid)).collect();
        swapchains.sort_unstable_by_key(|s| (s.key.pid, s.first_seen, s.key.ptr));
        report.line(&format!("swapchains of the process tree ({}):", swapchains.len()), "sc");
        for sc in swapchains {
            report.swapchain(sc, chosen.contains(&sc.key), desktop, now);
        }

        // Only what was decoded since inspect connected: the service reports possible-HDR frames, not
        // decoders.
        let decoding: Vec<(Pid, &ProcessVideo)> =
            tree.iter().filter_map(|&pid| Some((pid, video.process(pid)?))).collect();
        if decoding.is_empty() {
            report.line("possible-HDR video decoded by the process tree: none", "video");
        } else {
            report.line("possible-HDR video decoded by the process tree:", "video");
        }
        for (pid, decoded) in decoding {
            report.decoding(pid, decoded, desktop, now);
        }
        Ok(report)
    }

    fn line(&mut self, text: &str, key: &str) {
        self.text.push_str(text);
        self.text.push('\n');
        self.key.push_str(key);
        self.key.push('\n');
    }

    fn swapchain(&mut self, sc: &SwapChain, chosen: bool, desktop: &Win32Desktop, now: MonoTime) {
        let mode = match sc.definitive_mode() {
            Some(mode) => mode.to_string(),
            None => format!("{} (guessed from the format)", sc.tentative_mode()),
        };
        let history = match sc.history {
            History::Complete => "created while watched",
            History::PreSession => "pre-session",
        };
        let presenting = sc.presenting_at(now);
        let activity = match sc.last_present {
            Some(t) => {
                let age = now.saturating_since(t).as_secs_f64();
                let state = if presenting { "presenting" } else { "idle" };
                format!("{state}, last present {age:.1}s ago, {} presents", sc.presents)
            }
            None => "never presented".to_owned(),
        };
        let exe = desktop.exe_name(sc.key.pid).unwrap_or_default();
        let mark = if chosen { '*' } else { ' ' };
        self.line(
            &format!("{mark} {exe} {sc}\n      -> {mode}; {history}; {activity}"),
            &format!("{chosen}|{sc}|{mode}|{history}|{presenting}"),
        );
    }

    fn decoding(&mut self, pid: Pid, decoded: &ProcessVideo, desktop: &Win32Desktop, now: MonoTime) {
        let age = now.saturating_since(decoded.possibly_hdr).as_secs_f64();
        let hdr_video = decoded.hdr_video(now);
        let verdict = if hdr_video {
            "shows HDR video: its HDR pages are browser HDR"
        } else {
            "no HDR video: its HDR pages are wide color"
        };
        let exe = desktop.exe_name(pid).unwrap_or_default();
        self.line(
            &format!("  {exe} pid {pid}: last frame {age:.1}s ago\n      -> {verdict}"),
            &format!("{pid}|{hdr_video}"),
        );
    }
}

/// `roots` and all their descendants.
fn process_tree(desktop: &Win32Desktop, roots: &[Pid]) -> BTreeSet<Pid> {
    let mut tree: BTreeSet<Pid> = roots.iter().copied().collect();
    let mut pending: Vec<Pid> = roots.to_vec();
    while let Some(pid) = pending.pop() {
        for child in desktop.children_of(pid) {
            if tree.insert(child) {
                pending.push(child);
            }
        }
    }
    tree
}

/// Creates the recording at `path`, and tells `out` what it will hold.
fn start_recording(path: &Path, out: &mut impl io::Write) -> anyhow::Result<File> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    writeln!(
        out,
        "recording to {}. --exe only filters what is printed: the recording holds every app's swapchains, \
         windows and process ids, so don't post it publicly.",
        path.display()
    )?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use autogamma_core::protocol::ServerMessage;

    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn a_recording_says_it_holds_every_app_and_holds_only_the_stream() {
        let dir = Scratch::new("inspect-record");
        let path = dir.0.join("session.bin");
        let mut stderr = Vec::new();
        let mut file = start_recording(&path, &mut stderr).unwrap();
        let warning = String::from_utf8(stderr).unwrap();
        assert!(warning.contains("every app's swapchains, windows and process ids"), "{warning}");
        assert!(warning.contains("--exe"), "{warning}");

        write_message(&mut file, &ServerMessage::Health).unwrap();
        drop(file);
        let mut framed = Vec::new();
        write_message(&mut framed, &ServerMessage::Health).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), framed);
    }
}
