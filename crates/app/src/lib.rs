//! autogamma: per-display SDR gamma correction that switches itself off for native HDR content.
//!
//! - [`pump`] turns ETW events into a presentation state and streams it to subscribers (service side).
//! - [`replica`], [`controller`], [`live`] and [`corrector`] decide and apply corrections (user side).
//! - [`inspect`] shows what the service sees.
//! - [`install`] and [`update`] set up the service and keep it current from signed releases.

#![cfg(windows)]

pub mod config;
pub mod controller;
pub mod corrector;
pub mod desktop;
mod fs;
pub mod http;
pub mod inspect;
pub mod install;
pub mod live;
pub mod logging;
pub mod pipe;
pub mod protected_dir;
pub mod pump;
pub mod replica;
#[cfg(test)]
mod scratch;
pub mod service;
#[cfg(test)]
mod test_support;
pub mod tray;
pub mod update;
pub mod win;

/// The version shown to users and exchanged with the service.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
