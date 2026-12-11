use std::fmt;
use std::ops::{Add, Sub};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A monotonic timestamp in 100 ns ticks (QPC scaled to 10 MHz).
///
/// Real-time ETW sessions deliver raw QPC timestamps and the tray reads QPC for "now", so event ages
/// are measured on one machine-wide clock that never jumps with wall-clock adjustments.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default, Serialize, Deserialize)]
pub struct MonoTime(u64);

impl MonoTime {
    pub const TICKS_PER_SECOND: u64 = 10_000_000;

    #[must_use]
    pub const fn from_ticks(ticks: u64) -> Self {
        Self(ticks)
    }

    #[must_use]
    pub const fn ticks(self) -> u64 {
        self.0
    }

    /// Converts a raw `QueryPerformanceCounter` reading taken at `frequency` Hz.
    ///
    /// # Panics
    /// If `frequency` is zero.
    #[must_use]
    pub fn from_qpc(counter: u64, frequency: u64) -> Self {
        assert!(frequency != 0, "QPC frequency must be non-zero");
        // Windows 10 and later report a 10 MHz QPC almost everywhere: skip the 128-bit division that
        // would otherwise run for every ETW event.
        if frequency == Self::TICKS_PER_SECOND {
            return Self(counter);
        }
        let ticks = u128::from(counter) * u128::from(Self::TICKS_PER_SECOND) / u128::from(frequency);
        Self(u64::try_from(ticks).unwrap_or(u64::MAX))
    }

    /// Time elapsed since `earlier`, or zero if `earlier` is in the future.
    #[must_use]
    pub fn saturating_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0).saturating_mul(100))
    }
}

fn to_ticks(d: Duration) -> u64 {
    u64::try_from(d.as_nanos() / 100).unwrap_or(u64::MAX)
}

impl Add<Duration> for MonoTime {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        Self(self.0.saturating_add(to_ticks(rhs)))
    }
}

impl Sub<Duration> for MonoTime {
    type Output = Self;

    fn sub(self, rhs: Duration) -> Self {
        Self(self.0.saturating_sub(to_ticks(rhs)))
    }
}

impl fmt::Display for MonoTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0 / Self::TICKS_PER_SECOND;
        let millis = self.0 % Self::TICKS_PER_SECOND / 10_000;
        write!(f, "{secs}.{millis:03}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qpc_conversion_is_exact_at_common_frequencies() {
        assert_eq!(MonoTime::from_qpc(10_000_000, 10_000_000).ticks(), 10_000_000);
        assert_eq!(MonoTime::from_qpc(3_000_000, 3_000_000).ticks(), 10_000_000);
        assert_eq!(MonoTime::from_qpc(u64::MAX, 1).ticks(), u64::MAX);
        assert_eq!(MonoTime::from_qpc(u64::MAX, 10_000_000).ticks(), u64::MAX);
        assert_eq!(MonoTime::from_qpc(123_456_789, 24_000_000).ticks(), 51_440_328);
    }

    #[test]
    fn arithmetic_saturates() {
        let t = MonoTime::from_ticks(5);
        assert_eq!(t - Duration::from_secs(1), MonoTime::from_ticks(0));
        assert_eq!(t.saturating_since(MonoTime::from_ticks(10)), Duration::ZERO);
        assert_eq!((t + Duration::from_millis(1)).saturating_since(t), Duration::from_millis(1));
        assert_eq!(MonoTime::from_ticks(12_345_678).to_string(), "1.234s");
    }
}
