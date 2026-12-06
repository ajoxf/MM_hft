//! Time: UTC nanoseconds since the Unix epoch, and a clock abstraction so the backtester can
//! drive the same code with replayed time.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Nanoseconds since the Unix epoch, UTC.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Nanos(pub i64);

impl Nanos {
    pub const ZERO: Nanos = Nanos(0);

    pub const fn from_millis(ms: i64) -> Nanos {
        Nanos(ms.saturating_mul(1_000_000))
    }

    pub const fn from_micros(us: i64) -> Nanos {
        Nanos(us.saturating_mul(1_000))
    }

    pub const fn from_secs(s: i64) -> Nanos {
        Nanos(s.saturating_mul(1_000_000_000))
    }

    pub const fn as_millis(self) -> i64 {
        self.0 / 1_000_000
    }

    pub const fn saturating_sub(self, other: Nanos) -> Nanos {
        Nanos(self.0.saturating_sub(other.0))
    }

    pub const fn saturating_add(self, other: Nanos) -> Nanos {
        Nanos(self.0.saturating_add(other.0))
    }

    /// `HH:MM:SS.mmm` in UTC, the format every screen and log line uses (§7.0).
    pub fn fmt_time_ms(self) -> String {
        chrono::DateTime::from_timestamp_nanos(self.0)
            .format("%H:%M:%S%.3f")
            .to_string()
    }

    /// `YYYY-MM-DD` in UTC.
    pub fn fmt_date(self) -> String {
        chrono::DateTime::from_timestamp_nanos(self.0)
            .format("%Y-%m-%d")
            .to_string()
    }
}

impl fmt::Display for Nanos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            chrono::DateTime::from_timestamp_nanos(self.0).format("%Y-%m-%dT%H:%M:%S%.3fZ")
        )
    }
}

/// Source of "now". Live code uses [`SystemClock`]; backtests and tests use [`ManualClock`].
pub trait Clock: Send + Sync {
    fn now(&self) -> Nanos;
}

/// Wall clock (UTC). Accuracy depends on chrony on the host (§2A.3); the engine also
/// measures its offset to each venue and refuses to trade beyond `max_clock_offset_ms`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Nanos {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => Nanos(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            // Clock before 1970: report zero so staleness checks trip rather than pass.
            Err(_) => Nanos::ZERO,
        }
    }
}

/// Convenience for code that is not generic over a clock (connectors stamping receive time).
pub fn now() -> Nanos {
    SystemClock.now()
}

/// Settable clock for deterministic tests and replay.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(start: Nanos) -> ManualClock {
        ManualClock(AtomicI64::new(start.0))
    }

    pub fn set(&self, t: Nanos) {
        self.0.store(t.0, Ordering::Release);
    }

    pub fn advance(&self, by: Nanos) {
        self.0.fetch_add(by.0, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Nanos {
        Nanos(self.0.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        let t = Nanos(1_796_576_691_218_000_000);
        assert_eq!(t.fmt_time_ms().len(), 12);
        assert!(t.to_string().ends_with('Z'));
        let c = ManualClock::new(Nanos::from_secs(10));
        c.advance(Nanos::from_millis(5));
        assert_eq!(c.now(), Nanos(10_005_000_000));
        assert!(SystemClock.now() > Nanos::from_secs(1_700_000_000));
    }
}
