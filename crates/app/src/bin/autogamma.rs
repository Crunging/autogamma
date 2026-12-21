//! The tray app, and the same binary's other roles: the Windows service (started by the SCM with
//! `service`), the elevated setup helper (`install` / `uninstall --elevated` / `update <folder>`,
//! started by the tray), and `uninstall [--quiet]`, which Settings > Apps > Installed apps runs.
#![windows_subsystem = "windows"]

use std::path::Path;
use std::process::ExitCode;

use autogamma::config::{secure_service_log_dir, user_log_dir};
use autogamma::{install, logging, service, tray, update};

fn main() -> ExitCode {
    autogamma::win::restrict_dll_search();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => run_tray(false),
        // Started by the previous version once it installed this one.
        ["--updated"] => run_tray(true),
        ["service"] => run_service(),
        ["install"] => run_helper("install", || install::install().map(|_| ())),
        ["uninstall", "--elevated"] => run_helper("uninstall", install::uninstall),
        ["update", dir] => run_helper("update", || update::install_staged(Path::new(dir)).map(|_| ())),
        // Started without administrator rights: it asks for them, and runs `uninstall --elevated`.
        ["uninstall"] => run_uninstall(false),
        ["uninstall", "--quiet"] => run_uninstall(true),
        other => {
            eprintln!("unknown arguments {other:?}; use autogamma-cli for command-line use");
            ExitCode::FAILURE
        }
    }
}

fn run_tray(after_update: bool) -> ExitCode {
    let _log = user_log_dir().ok().and_then(|dir| logging::to_files(&dir, "tray").ok());
    match tray::run(after_update) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            tracing::error!("tray failed: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_uninstall(quiet: bool) -> ExitCode {
    let _log = user_log_dir().ok().and_then(|dir| logging::to_files(&dir, "uninstall").ok());
    if tray::uninstall(quiet) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn run_service() -> ExitCode {
    let _log = secure_service_log_dir().ok().and_then(|dir| logging::to_files(&dir, "service").ok());
    match service::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Not started by the SCM (e.g. run by hand): the dispatcher refuses.
            tracing::error!("service dispatcher: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_helper(verb: &str, task: impl FnOnce() -> anyhow::Result<()>) -> ExitCode {
    // A log folder that cannot be trusted gets nothing, not even the error file.
    let logs = secure_service_log_dir().ok();
    let _log = logs.as_deref().and_then(|dir| logging::to_files(dir, "setup").ok());
    tracing::info!(verb, version = autogamma::VERSION, "setup helper");
    // Nothing has failed yet: a failure an earlier run left is not this one's, and a run that ends
    // before it can say why (a panic) would pass it off as its own.
    if let Some(logs) = &logs {
        install::record_helper_result(logs, &Ok(()));
    }
    let result = task();
    if let Err(e) = &result {
        tracing::error!("{verb} failed: {e:#}");
    }
    if let Some(logs) = &logs {
        install::record_helper_result(logs, &result);
    }
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
