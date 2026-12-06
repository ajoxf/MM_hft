//! Token bucket matching OKX's "N requests per window" rules. The OMS refuses locally when a
//! bucket is empty (§6.4: never get rate-limited remotely).

use mm_core::Nanos;

#[derive(Clone, Copy, Debug)]
pub struct TokenBucket {
    capacity: f64,
    per_ns: f64,
    tokens: f64,
    last: Nanos,
}

impl TokenBucket {
    /// `requests` per `window_ms`, starting full. A safety margin keeps us under the venue's own
    /// count when clocks and windows do not line up: we use 90% of the stated limit.
    pub fn new(requests: u32, window_ms: u64) -> TokenBucket {
        let cap = (f64::from(requests) * 0.9).floor().max(1.0);
        TokenBucket {
            capacity: cap,
            per_ns: cap / (window_ms.max(1) as f64 * 1e6),
            tokens: cap,
            last: Nanos(0),
        }
    }

    fn refill(&mut self, now: Nanos) {
        if now > self.last {
            let dt = (now.0 - self.last.0) as f64;
            self.tokens = (self.tokens + dt * self.per_ns).min(self.capacity);
            self.last = now;
        }
    }

    pub fn try_take(&mut self, now: Nanos, n: f64) -> bool {
        self.refill(now);
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }

    pub fn available(&mut self, now: Nanos) -> f64 {
        self.refill(now);
        self.tokens
    }

    pub fn capacity(&self) -> f64 {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_when_empty_and_refills() {
        let mut b = TokenBucket::new(10, 2000); // 9 usable
        let t = Nanos::from_secs(10);
        for _ in 0..9 {
            assert!(b.try_take(t, 1.0));
        }
        assert!(!b.try_take(t, 1.0));
        assert!(b.try_take(Nanos(t.0 + 300_000_000), 1.0)); // 0.3 s → 1.35 tokens
        assert!(!b.try_take(Nanos(t.0 + 300_000_000), 1.0));
        assert!(b.available(Nanos::from_secs(100)) <= b.capacity());
    }
}
