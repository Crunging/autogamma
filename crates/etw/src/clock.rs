use std::sync::OnceLock;

use autogamma_core::MonoTime;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// The QPC frequency in Hz. Fixed at boot, so it is read once.
#[must_use]
pub(crate) fn qpc_frequency() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: `f` is a valid out pointer; the call cannot fail on Windows XP and later.
        unsafe { QueryPerformanceFrequency(&raw mut f) }.expect("QueryPerformanceFrequency");
        u64::try_from(f).expect("positive QPC frequency")
    })
}

/// The current time on the clock ETW real-time sessions stamp events with (QPC).
#[must_use]
pub fn now() -> MonoTime {
    let mut counter = 0i64;
    // SAFETY: `counter` is a valid out pointer; the call cannot fail on Windows XP and later.
    unsafe { QueryPerformanceCounter(&raw mut counter) }.expect("QueryPerformanceCounter");
    MonoTime::from_qpc(counter.unsigned_abs(), qpc_frequency())
}
