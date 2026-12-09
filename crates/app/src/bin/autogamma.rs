//! The tray app, and the same binary's non-interactive roles: the Windows service (started by the
//! SCM with `service`) and the elevated setup helper (`install` / `uninstall`, started by the tray).
#![windows_subsystem = "windows"]

use std::process::ExitCode;

use autogamma::config::{service_log_dir, user_log_dir};
use autogamma::{install, logging, service, tray};

fn main() -> ExitCode {
    let role = std::env::args().nth(1);
    match role.as_deref() {
        None => run_tray(),
        Some("service") => run_service(),
        Some(verb @ ("install" | "uninstall")) => run_helper(verb),
        Some(other) => {
            eprintln!("unknown argument {other:?}; use autogamma-cli for command-line use");
            ExitCode::FAILURE
        }
    }
}

fn run_tray() -> ExitCode {
    let _log = user_log_dir().ok().and_then(|dir| logging::to_files(&dir, "tray").ok());
    match tray::run() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            tracing::error!("tray failed: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_service() -> ExitCode {
    let _log = service_log_dir().ok().and_then(|dir| logging::to_files(&dir, "service").ok());
    match service::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Not started by the SCM (e.g. run by hand): the dispatcher refuses.
            tracing::error!("service dispatcher: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_helper(verb: &str) -> ExitCode {
    let _log = service_log_dir().ok().and_then(|dir| logging::to_files(&dir, "setup").ok());
    tracing::info!(verb, version = autogamma::VERSION, "setup helper");
    let result = if verb == "install" { install::install().map(|_| ()) } else { install::uninstall() };
    if let Err(e) = &result {
        tracing::error!("{verb} failed: {e:#}");
    }
    install::record_helper_result(&result);
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
