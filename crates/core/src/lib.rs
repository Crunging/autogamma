//! Platform-independent model of what each app presents on an HDR desktop.
//!
//! Data flows one way:
//!
//! 1. ETW payloads are [`decode`]d into [`Observation`]s (hand-written decoders, no TDH).
//! 2. Observations fold into a [`PresentationState`] (swapchains, DWM surfaces, window links).
//! 3. [`resolve`] answers "what is this window presenting?" with a [`Verdict`](resolve::Verdict), told
//!    by [`video`] which browser processes show HDR video rather than wide-gamut pages.
//! 4. A per-display [`Arbiter`](arbiter::Arbiter) picks which window owns each display, a
//!    [`Stabilizer`](stabilizer::Stabilizer) debounces verdicts, and a [`Policy`](policy::Policy)
//!    turns the stable mode into a gamma-correction decision.
//!
//! Nothing here touches the OS: window and process queries come in through small traits so the
//! whole pipeline is unit-testable and replayable from recorded traces.

#![forbid(unsafe_code)]

pub mod arbiter;
pub mod compact;
pub mod decode;
pub mod dxgi;
mod ids;
pub mod observation;
pub mod policy;
pub mod protocol;
pub mod resolve;
pub mod stabilizer;
pub mod state;
mod time;
pub mod video;

pub use dxgi::{ColorSpace, Format, FormatKind, PresentationMode};
pub use ids::{Hwnd, Pid, SurfaceLuid, SwapChainKey};
pub use observation::{Observation, Stamped, SwapChainDesc};
pub use state::PresentationState;
pub use time::MonoTime;
