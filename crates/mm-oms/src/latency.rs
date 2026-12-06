//! Latency histograms (µs) for send→ack and cancel→ack, per venue, with a rolling one-minute
//! window for the dashboard (p50 / p99 / max per minute) and a since-start total.

use hdrhistogram::Histogram;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LatencySummary {
    pub count: u64,
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

#[derive(Clone, Debug)]
pub struct LatencyStats {
    current: Option<Histogram<u64>>,
    last_minute: Option<Histogram<u64>>,
    total: Option<Histogram<u64>>,
    minute: i64,
}

fn hist() -> Option<Histogram<u64>> {
    // 1 µs … 60 s, 3 significant digits.
    Histogram::new_with_bounds(1, 60_000_000, 3).ok()
}

fn summary(h: &Option<Histogram<u64>>) -> LatencySummary {
    match h {
        Some(h) if !h.is_empty() => LatencySummary {
            count: h.len(),
            p50_us: h.value_at_quantile(0.5),
            p99_us: h.value_at_quantile(0.99),
            max_us: h.max(),
        },
        _ => LatencySummary::default(),
    }
}

impl Default for LatencyStats {
    fn default() -> Self {
        LatencyStats {
            current: hist(),
            last_minute: hist(),
            total: hist(),
            minute: 0,
        }
    }
}

impl LatencyStats {
    /// Record one sample; `now_ns` decides the minute bucket.
    pub fn record(&mut self, us: u64, now_ns: i64) {
        let m = now_ns.div_euclid(60_000_000_000);
        if m != self.minute {
            if let (Some(c), Some(l)) = (self.current.as_mut(), self.last_minute.as_mut()) {
                l.reset();
                if m == self.minute + 1 {
                    // Ignore the (impossible) error: bounds are identical.
                    if l.add(&*c).is_err() {
                        l.reset();
                    }
                }
                c.reset();
            }
            self.minute = m;
        }
        let v = us.clamp(1, 60_000_000);
        for h in [&mut self.current, &mut self.total].into_iter().flatten() {
            h.saturating_record(v);
        }
    }

    /// The current partial minute merged view is not needed by the dashboard; it shows the last
    /// complete minute and the running minute separately.
    pub fn current_minute(&self) -> LatencySummary {
        summary(&self.current)
    }

    pub fn last_minute(&self) -> LatencySummary {
        summary(&self.last_minute)
    }

    pub fn total(&self) -> LatencySummary {
        summary(&self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        let mut l = LatencyStats::default();
        for i in 1..=100 {
            l.record(i * 100, 1_000_000_000);
        }
        let c = l.current_minute();
        assert_eq!(c.count, 100);
        assert!((9_900..=10_000).contains(&c.p99_us), "{c:?}");
        l.record(5, 61_000_000_000);
        assert_eq!(l.last_minute().count, 100);
        assert_eq!(l.current_minute().count, 1);
        assert_eq!(l.total().count, 101);
    }
}
