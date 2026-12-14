//! A small, safe layer over Event Tracing for Windows, scoped to what autogamma needs.
//!
//! - [`Session`]: a private real-time (or `.etl` file) session. Providers are enabled with an event-ID
//!   allow list, so filtered events are dropped inside the provider and never cost a buffer.
//! - [`Consumer`]: delivers events on a dedicated thread as borrowed [`EventRecord`] views, with raw
//!   QPC timestamps converted to the core crate's [`MonoTime`](autogamma_core::MonoTime).
//!
//! Everything here is out-of-process observation: no process is opened, read or injected into.

mod clock;
mod consumer;
mod error;
mod event;
mod session;

pub use clock::{now, qpc_frequency};
pub use consumer::{Consumer, ConsumerFailure};
pub use error::EtwError;
pub use event::EventRecord;
pub use session::{Session, SessionConfig, SessionStats};
