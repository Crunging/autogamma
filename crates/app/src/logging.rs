//! Tracing setup. The filter comes from `AUTOGAMMA_LOG` (`debug`, `autogamma=trace`, ...), default `info`.

use std::path::Path;

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

const FILTER_ENV: &str = "AUTOGAMMA_LOG";
/// Lines queued for the background writer before new ones are dropped. We log a few lines a minute;
/// the library default (128,000) allocates about 4 MiB up front.
const BUFFERED_LINES: usize = 4096;

fn filter() -> EnvFilter {
    EnvFilter::try_from_env(FILTER_ENV).unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Logs to stderr (the CLI; stdout carries the probe's own output).
pub fn to_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .try_init();
}

/// Logs to daily files `<dir>/<prefix>.YYYY-MM-DD.log`, keeping a week. Keep the guard alive until
/// exit: dropping it flushes the background writer.
pub fn to_files(dir: &Path, prefix: &str) -> anyhow::Result<WorkerGuard> {
    std::fs::create_dir_all(dir)?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("log")
        .max_log_files(7)
        .build(dir)?;
    let (writer, guard) = NonBlockingBuilder::default().buffered_lines_limit(BUFFERED_LINES).finish(appender);
    tracing_subscriber::fmt().with_env_filter(filter()).with_writer(writer).with_ansi(false).try_init().ok();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    Ok(guard)
}
