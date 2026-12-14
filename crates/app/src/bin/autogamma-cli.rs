//! Terminal front end: diagnostics and setup with console output.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use autogamma::inspect::{self, InspectOptions};
use autogamma::probe::{self, ProbeOptions};
use autogamma_display::lut::RAMP_MATCH_TOLERANCE;
use autogamma_display::{GammaRamp, GammaTarget, active_displays, gamma_range_unlocked, read_ramp};
use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(name = "autogamma-cli", version, about = "autogamma diagnostics and setup")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Watch what each HDR display shows and what autogamma decides (needs an elevated terminal).
    Probe {
        /// Drive the gamma ramps too, exactly as the tray app would.
        #[arg(long)]
        apply: bool,
        /// Seconds between health lines.
        #[arg(long, default_value_t = 30)]
        heartbeat: u64,
    },
    /// Show what the running service sees for an app: its swapchains and the verdict, live.
    Inspect {
        /// Inspect this executable's visible windows (`brave.exe`) instead of the foreground window.
        #[arg(long)]
        exe: Option<String>,
        /// Stop after this many seconds.
        #[arg(long)]
        seconds: Option<u64>,
        /// Also save every message from the service to this file (the pipe's own framing), for replay.
        #[arg(long)]
        record: Option<PathBuf>,
    },
    /// List displays with their HDR state and SDR white level.
    Displays,
}

fn main() -> ExitCode {
    autogamma::win::restrict_dll_search();
    autogamma::logging::to_stderr();
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Probe { apply, heartbeat } => {
            probe::run(ProbeOptions { apply, heartbeat: Duration::from_secs(heartbeat.max(1)) })
        }
        Command::Inspect { exe, seconds, record } => {
            inspect::run(&InspectOptions { exe, duration: seconds.map(Duration::from_secs), record })
        }
        Command::Displays => list_displays(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn list_displays() -> anyhow::Result<()> {
    let envelope = !gamma_range_unlocked();
    for d in active_displays()? {
        let hdr =
            if d.hdr { format!("HDR on, SDR white {:.0} nits", d.sdr_white_nits) } else { "SDR".into() };
        let ramp = match read_ramp(&d.gdi_name) {
            Ok(ramp) => describe_ramp(&ramp, d.sdr_white_nits, envelope),
            Err(e) => format!("unreadable ({e})"),
        };
        println!(
            "{} ({})
    {hdr}; {}x{} at ({}, {})
    gamma ramp: {ramp}
    {}",
            d.friendly_name,
            d.gdi_name,
            d.rect.width(),
            d.rect.height(),
            d.rect.left,
            d.rect.top,
            d.id
        );
    }
    Ok(())
}

/// Names a ramp read back from hardware: identity, one of our corrections, or something else.
fn describe_ramp(ramp: &GammaRamp, white: f64, envelope: bool) -> String {
    if ramp.matches(&GammaRamp::IDENTITY, 0) {
        return "identity".into();
    }
    for target in [GammaTarget::Gamma22, GammaTarget::Gamma24] {
        let ours = GammaRamp::hdr_correction(target, white, envelope);
        if ramp.matches(&ours, RAMP_MATCH_TOLERANCE) {
            return format!(
                "SDR {target} correction at {white:.0} nits (max deviation {})",
                ramp.max_abs_diff(&ours)
            );
        }
    }
    format!("custom (differs from identity by up to {})", ramp.max_abs_diff(&GammaRamp::IDENTITY))
}
