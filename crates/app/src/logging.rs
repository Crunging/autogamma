//! Tracing setup. The filter comes from `AUTOGAMMA_LOG` (`debug`, `autogamma=trace`, ...), default `info`.

use std::path::Path;

use tracing::Level;
use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const FILTER_ENV: &str = "AUTOGAMMA_LOG";
/// Lines queued for the background writer before new ones are dropped. We log a few lines a minute;
/// the library default (128,000) allocates about 4 MiB up front.
const BUFFERED_LINES: usize = 4096;

fn filter() -> Targets {
    targets(std::env::var(FILTER_ENV).ok().as_deref())
}

/// What `spec` asks to be logged: a level for everything (`debug`), levels by target
/// (`autogamma=trace,autogamma_etw=debug`), or both. `info` for everything without one, or with one
/// that does not parse.
fn targets(spec: Option<&str>) -> Targets {
    spec.and_then(|spec| spec.parse().ok()).unwrap_or_else(|| Targets::new().with_default(Level::INFO))
}

/// Logs to stderr (the CLI; stdout carries its own output).
pub fn to_stderr() {
    let lines = tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_target(false).compact();
    let _ = tracing_subscriber::registry().with(filter()).with(lines).try_init();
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
    let lines = tracing_subscriber::fmt::layer().with_writer(writer).with_ansi(false);
    tracing_subscriber::registry().with(filter()).with(lines).try_init().ok();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    Ok(guard)
}

/// Whether `now` is news after `last`, which it replaces: a failure's first occurrence, a different one,
/// and the first success after them are, not every check in between.
pub(crate) fn news<T: PartialEq>(last: &mut T, now: T) -> bool {
    std::mem::replace(last, now) != *last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_takes_a_level_for_everything_or_levels_by_target() {
        let unset = targets(None);
        assert!(unset.would_enable("autogamma::tray", &Level::INFO));
        assert!(!unset.would_enable("autogamma::tray", &Level::DEBUG));

        let debug = targets(Some("debug"));
        assert!(debug.would_enable("autogamma_display::controller", &Level::DEBUG));
        assert!(!debug.would_enable("autogamma_display::controller", &Level::TRACE));

        let by_target = targets(Some("warn,autogamma=trace,autogamma_etw=debug"));
        assert!(by_target.would_enable("autogamma::corrector", &Level::TRACE));
        assert!(by_target.would_enable("autogamma_etw::session", &Level::DEBUG));
        assert!(!by_target.would_enable("autogamma_etw::session", &Level::TRACE));
        // A target stands for every one that starts with it, so `autogamma` is all of our crates.
        assert!(by_target.would_enable("autogamma_core::resolve", &Level::TRACE));
        assert!(!by_target.would_enable("windows_service", &Level::INFO));
        assert!(by_target.would_enable("windows_service", &Level::WARN));

        let nonsense = targets(Some("autogamma=loud"));
        assert!(nonsense.would_enable("autogamma::tray", &Level::INFO));
        assert!(!nonsense.would_enable("autogamma::tray", &Level::DEBUG));
    }

    #[test]
    fn a_failure_is_news_when_it_starts_changes_and_ends() {
        let mut last = None;
        let failures = [None, Some("a"), Some("a"), Some("b"), None, None, Some("a")];
        let logged: Vec<bool> = failures.into_iter().map(|failure| news(&mut last, failure)).collect();
        assert_eq!(logged, [false, true, false, true, true, false, true]);
    }
}
