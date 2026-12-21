//! `replay-fixture`: reduces an `autogamma-cli inspect --record` capture to a replay test fixture.
//!
//! A capture holds the whole service stream: every app's swapchains, windows and process ids. A fixture
//! keeps only what resolving one browser window needs (its GPU process's swapchains and video decoding,
//! and the window's DWM evidence), renames every id to a small synthetic one and counts time from the
//! capture's first event, so it can live in a public repository. The format is read by
//! `crates/core/tests/replay.rs`.
//!
//! Presents are thinned to one per [`PRESENT_SPACING_MS`] per swapchain. The last present before every
//! longer gap is kept, so when each swapchain went idle stays exact. A `SetColorSpace1` that repeats the
//! swapchain's current color space (Chromium sets it every frame) is dropped. The service forwards a
//! swapchain's color spaces in the order they were set, so a repeat only moves the time the one held was
//! set. That says whose it is where Auto HDR is attached, and a fixture does not say whether it is.
//!
//! A capture can go on after the window leaves the front, with other apps; `until` ends the fixture there.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use autogamma_core::protocol::{ProtocolError, ServerMessage, read_message};
use autogamma_core::state::History;
use autogamma_core::video::VideoDecoded;
use autogamma_core::{
    Hwnd, MonoTime, Observation, Pid, PresentationState, Stamped, SurfaceLuid, SwapChainKey,
};

/// Presents closer together than this (per swapchain) are dropped, except the last before a longer gap.
const PRESENT_SPACING_MS: i128 = 500;

pub(crate) struct Options<'a> {
    pub(crate) capture: &'a Path,
    pub(crate) window: Hwnd,
    pub(crate) gpu: Pid,
    pub(crate) size: (u32, u32),
    pub(crate) peers: &'a [(u32, u32)],
    /// Keep only what was recorded this long after the capture's first event.
    pub(crate) until: Option<Duration>,
    pub(crate) note: &'a str,
}

/// Synthetic ids, handed out in order of first appearance.
#[derive(Default)]
struct Ids {
    swapchains: BTreeMap<u64, usize>,
    surfaces: BTreeMap<u64, usize>,
}

impl Ids {
    fn swapchain(&mut self, key: SwapChainKey) -> usize {
        let next = self.swapchains.len() + 1;
        *self.swapchains.entry(key.ptr).or_insert(next)
    }

    fn surface(&mut self, luid: SurfaceLuid) -> usize {
        let next = self.surfaces.len() + 1;
        *self.surfaces.entry(luid.0).or_insert(next)
    }
}

pub(crate) fn run(opts: &Options<'_>) -> anyhow::Result<String> {
    let (snapshot, events, decoded) = read_capture(opts.capture)?;
    reduce(opts, &snapshot, events, decoded)
}

fn reduce(
    opts: &Options<'_>,
    snapshot: &PresentationState,
    mut events: Vec<Stamped>,
    mut decoded: Vec<VideoDecoded>,
) -> anyhow::Result<String> {
    let start = events.first().context("the capture has no events")?.time;
    if let Some(until) = opts.until {
        let end = start + until;
        events.retain(|e| e.time <= end);
        decoded.retain(|r| r.time <= end);
    }
    let mut writer =
        Writer { opts, start, out: String::new(), ids: Ids::default(), color_spaces: HashMap::new() };
    writer.header()?;
    writer.snapshot(snapshot)?;
    writer.events(&events, &decoded, snapshot.window_link(opts.window).map(|l| l.surface))?;
    Ok(writer.out)
}

/// The snapshot a capture starts with, every event after it, and every video decoding report.
fn read_capture(path: &Path) -> anyhow::Result<(PresentationState, Vec<Stamped>, Vec<VideoDecoded>)> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut snapshot: Option<PresentationState> = None;
    let mut events: Vec<Stamped> = Vec::new();
    let mut decoded: Vec<VideoDecoded> = Vec::new();
    loop {
        match read_message(&mut reader) {
            Ok(ServerMessage::Snapshot(state)) if snapshot.is_none() => snapshot = Some(*state),
            Ok(ServerMessage::Snapshot(_)) => bail!("the capture holds a second snapshot (a reconnect)"),
            Ok(ServerMessage::Event(event)) => events.push(event),
            Ok(ServerMessage::Video(report)) => decoded.push(report),
            Ok(_) => {}
            Err(ProtocolError::Closed) => break,
            Err(ProtocolError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e).context("reading the capture"),
        }
    }
    Ok((snapshot.context("the capture has no snapshot")?, events, decoded))
}

struct Writer<'a> {
    opts: &'a Options<'a>,
    /// The capture's first event, time zero.
    start: MonoTime,
    out: String,
    ids: Ids,
    /// Each kept swapchain's color space as the fixture has it so far, to drop repeats.
    color_spaces: HashMap<SwapChainKey, u32>,
}

impl Writer<'_> {
    fn ms(&self, t: MonoTime) -> i128 {
        (i128::from(t.ticks()) - i128::from(self.start.ticks()))
            / i128::from(MonoTime::TICKS_PER_SECOND / 1000)
    }

    fn ours(&self, key: SwapChainKey) -> bool {
        key.pid == self.opts.gpu
    }

    fn header(&mut self) -> std::fmt::Result {
        let out = &mut self.out;
        writeln!(out, "# {}", self.opts.note)?;
        writeln!(
            out,
            "# Reduced by `cargo xtask replay-fixture`; ids are synthetic, times in ms from the capture's first event."
        )?;
        writeln!(out, "window {}x{}", self.opts.size.0, self.opts.size.1)?;
        for (w, h) in self.opts.peers {
            writeln!(out, "peer {w}x{h}")?;
        }
        Ok(())
    }

    /// What existed when recording started, as the observations that rebuild it.
    fn snapshot(&mut self, snapshot: &PresentationState) -> std::fmt::Result {
        let mut existing: Vec<_> = snapshot.swapchains().filter(|s| self.ours(s.key)).collect();
        existing.sort_by_key(|s| (s.first_seen, s.key));
        for s in existing {
            let (t, id) = (self.ms(s.first_seen), self.ids.swapchain(s.key));
            let history = match s.history() {
                History::Complete => "complete",
                History::PreSession => "pre-session",
            };
            let d = &s.desc;
            let out = &mut self.out;
            writeln!(
                out,
                "{t} create {id} {} {}x{} flags={:#x} {history}",
                d.format.0, d.width, d.height, d.flags
            )?;
            if let Some(cs) = s.color_space {
                writeln!(out, "{t} color-space {id} {}", cs.0)?;
                self.color_spaces.insert(s.key, cs.0);
            }
            if let Some(last) = s.last_present {
                writeln!(self.out, "{} present {id}", self.ms(last))?;
            }
        }
        if let Some(link) = snapshot.window_link(self.opts.window)
            && let Some(surface) = snapshot.surface(link.surface)
        {
            let id = self.ids.surface(link.surface);
            let (seen, flipped) = (self.ms(surface.last_seen), self.ms(link.last_seen));
            writeln!(self.out, "{seen} surface {id} {} {}", surface.format.0, surface.color_space.0)?;
            writeln!(self.out, "{flipped} flip {id}")?;
        }
        Ok(())
    }

    /// The recorded stream: the GPU process's swapchains, with presents thinned and repeated color spaces
    /// dropped, its video decoding, and the window's DWM flips and the surfaces they flipped from.
    fn events(
        &mut self,
        events: &[Stamped],
        decoded: &[VideoDecoded],
        snapshot_surface: Option<SurfaceLuid>,
    ) -> std::fmt::Result {
        let window = self.opts.window;
        let mut linked: HashSet<SurfaceLuid> = events
            .iter()
            .filter_map(|e| match e.observation {
                Observation::DwmWindowFlip { hwnd, surface } if hwnd == window => Some(surface),
                _ => None,
            })
            .collect();
        linked.extend(snapshot_surface);
        let kept = thinned_presents(events, &|key| self.ours(key), &|t| self.ms(t));

        writeln!(self.out, "events")?;
        let mut reports = decoded.iter().filter(|r| r.pid == self.opts.gpu).peekable();
        for (index, event) in events.iter().enumerate() {
            while let Some(report) = reports.next_if(|r| r.time <= event.time) {
                self.decoded(report)?;
            }
            let t = self.ms(event.time);
            let ours = |key| self.ours(key);
            match event.observation {
                Observation::SwapChainCreated { key, desc, rundown } if ours(key) => {
                    self.color_spaces.remove(&key);
                    let history = if rundown { "pre-session" } else { "complete" };
                    let id = self.ids.swapchain(key);
                    let (format, width, height, flags) = (desc.format.0, desc.width, desc.height, desc.flags);
                    writeln!(
                        self.out,
                        "{t} create {id} {format} {width}x{height} flags={flags:#x} {history}"
                    )?;
                }
                Observation::SwapChainDestroyed { key } if ours(key) => {
                    self.color_spaces.remove(&key);
                    writeln!(self.out, "{t} destroy {}", self.ids.swapchain(key))?;
                }
                Observation::ColorSpaceSet { key, color_space } if ours(key) => {
                    if self.color_spaces.insert(key, color_space.0) != Some(color_space.0) {
                        writeln!(self.out, "{t} color-space {} {}", self.ids.swapchain(key), color_space.0)?;
                    }
                }
                Observation::BuffersResized { key, format, width, height, .. } if ours(key) => {
                    writeln!(
                        self.out,
                        "{t} resize {} {} {width}x{height}",
                        self.ids.swapchain(key),
                        format.0
                    )?;
                }
                Observation::Presented { key } if ours(key) && kept.contains(&index) => {
                    writeln!(self.out, "{t} present {}", self.ids.swapchain(key))?;
                }
                Observation::DwmSurface { surface, format, color_space } if linked.contains(&surface) => {
                    let id = self.ids.surface(surface);
                    writeln!(self.out, "{t} surface {id} {} {}", format.0, color_space.0)?;
                }
                Observation::DwmWindowFlip { hwnd, surface } if hwnd == window => {
                    writeln!(self.out, "{t} flip {}", self.ids.surface(surface))?;
                }
                _ => {}
            }
        }
        for report in reports {
            self.decoded(report)?;
        }
        Ok(())
    }

    fn decoded(&mut self, report: &VideoDecoded) -> std::fmt::Result {
        writeln!(self.out, "{} decode possible-hdr", self.ms(report.time))
    }
}

/// The indexes of the present events worth keeping: the first, then one per [`PRESENT_SPACING_MS`],
/// and every one followed by a longer gap (or by none).
fn thinned_presents(
    events: &[Stamped],
    ours: &impl Fn(SwapChainKey) -> bool,
    ms: &impl Fn(MonoTime) -> i128,
) -> HashSet<usize> {
    let mut by_swapchain: HashMap<SwapChainKey, Vec<(usize, i128)>> = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Observation::Presented { key } = event.observation
            && ours(key)
        {
            by_swapchain.entry(key).or_default().push((index, ms(event.time)));
        }
    }
    let mut kept = HashSet::new();
    for presents in by_swapchain.values() {
        let mut last_kept: Option<i128> = None;
        for (i, &(index, t)) in presents.iter().enumerate() {
            let next = presents.get(i + 1).map(|&(_, next)| next);
            let spaced = last_kept.is_none_or(|last| t - last >= PRESENT_SPACING_MS);
            let before_gap = next.is_none_or(|next| next - t > PRESENT_SPACING_MS);
            if spaced || before_gap {
                kept.insert(index);
                last_kept = Some(t);
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use autogamma_core::{Format, SwapChainDesc};

    use super::*;

    const GPU: Pid = Pid(20);
    const T0: MonoTime = MonoTime::from_ticks(MonoTime::TICKS_PER_SECOND * 1000);

    fn at(secs: u64) -> MonoTime {
        T0 + Duration::from_secs(secs)
    }

    /// The window's page, presenting, then destroyed while another app is in front; a decoding report
    /// either side of the cut.
    fn reduced(until: Option<u64>) -> Vec<String> {
        let key = SwapChainKey::new(GPU.0, 0xA);
        let desc = SwapChainDesc {
            format: Format::B8G8R8A8_UNORM,
            width: 1930,
            height: 1187,
            ..SwapChainDesc::UNKNOWN
        };
        let events = vec![
            Stamped::new(at(0), Observation::SwapChainCreated { key, desc, rundown: false }),
            Stamped::new(at(1), Observation::Presented { key }),
            Stamped::new(at(10), Observation::Presented { key }),
            Stamped::new(at(11), Observation::SwapChainDestroyed { key }),
        ];
        let decoded = [2, 12].map(|s| VideoDecoded { time: at(s), pid: GPU }).to_vec();
        let opts = Options {
            capture: Path::new("session.rec"),
            window: Hwnd(0x100),
            gpu: GPU,
            size: (1930, 1187),
            peers: &[],
            until: until.map(Duration::from_secs),
            note: "a test",
        };
        let fixture = reduce(&opts, &PresentationState::new(), events, decoded).expect("reduced");
        fixture.lines().skip_while(|l| *l != "events").skip(1).map(str::to_owned).collect()
    }

    #[test]
    fn until_ends_the_fixture_that_long_into_the_capture() {
        let kept =
            ["0 create 1 87 1930x1187 flags=0x0 complete", "1000 present 1", "2000 decode possible-hdr"];
        let later = ["10000 present 1", "11000 destroy 1", "12000 decode possible-hdr"];
        assert_eq!(reduced(None), [kept, later].concat());
        assert_eq!(reduced(Some(10)), [&kept[..], &later[..1]].concat());
        assert_eq!(reduced(Some(5)), kept);
    }
}
