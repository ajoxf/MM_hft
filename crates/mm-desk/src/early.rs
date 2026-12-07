//! Early warning (§ optional): detect that a side of our quotes is about to be run over.
//!
//! - [`LeaderTrack`]: the move of a leader (BTC/ETH) over a short window. The large caps move
//!   together and the leaders usually move first, so a fast leader move warns every pair.
//! - [`FlowTrack`]: one-sided aggressive trading in a pair far above its normal rate.
//!
//! Both are fixed-size and allocation-free: they run on every book update / trade print.

use mm_core::{Nanos, Side};

const RING: usize = 64;
/// At most one leader sample per this interval: 64 × 25 ms = 1.6 s of history.
const SAMPLE_NS: i64 = 25_000_000;
/// Normal trading rate: exponential average over 5 minutes.
const BASE_TAU_NS: f64 = 300e9;
/// A pair's flow needs this much history before a burst can be called.
const WARMUP_NS: i64 = 60_000_000_000;

/// Recent mids of one leader instrument.
pub struct LeaderTrack {
    ts: [i64; RING],
    mid: [f64; RING],
    head: usize,
    len: usize,
}

impl Default for LeaderTrack {
    fn default() -> Self {
        LeaderTrack {
            ts: [0; RING],
            mid: [0.0; RING],
            head: 0,
            len: 0,
        }
    }
}

impl LeaderTrack {
    /// Record `mid` and return the move in bps since the oldest sample inside `window`
    /// (0 without enough history).
    pub fn on_mid(&mut self, mid: f64, now: Nanos, window: Nanos) -> f64 {
        if mid.is_nan() || mid <= 0.0 {
            return 0.0;
        }
        let last = (self.head + RING - 1) % RING;
        if self.len > 0 && now.0 - self.ts[last] < SAMPLE_NS {
            self.mid[last] = mid;
        } else {
            self.ts[self.head] = now.0;
            self.mid[self.head] = mid;
            self.head = (self.head + 1) % RING;
            self.len = (self.len + 1).min(RING);
        }
        let cutoff = now.0 - window.0;
        let mut base = None;
        for k in (1..=self.len).rev() {
            let i = (self.head + RING - k) % RING;
            if self.ts[i] >= cutoff {
                base = Some(self.mid[i]);
                break;
            }
        }
        match base {
            Some(b) if b > 0.0 => (mid / b - 1.0) * 1e4,
            _ => 0.0,
        }
    }
}

/// Aggressive (taker) flow of one pair, by side, against its normal rate.
pub struct FlowTrack {
    start: i64,
    last: i64,
    buy: f64,
    sell: f64,
    base: f64,
}

impl Default for FlowTrack {
    fn default() -> Self {
        FlowTrack {
            start: i64::MIN,
            last: 0,
            buy: 0.0,
            sell: 0.0,
            base: 0.0,
        }
    }
}

/// Thresholds for [`FlowTrack::on_trade`].
#[derive(Clone, Copy)]
pub struct BurstRule {
    pub window: Nanos,
    pub mult: f64,
    pub min_usd: f64,
    pub side_share: f64,
}

impl FlowTrack {
    /// Add a trade of `usd` notional whose aggressor was `taker`. Returns the aggressor side if
    /// this is a one-sided burst (our quotes on the other side are about to be run over).
    pub fn on_trade(&mut self, taker: Side, usd: f64, now: Nanos, r: BurstRule) -> Option<Side> {
        if usd.is_nan() || usd <= 0.0 || r.window.0 <= 0 {
            return None;
        }
        if self.start == i64::MIN {
            self.start = now.0;
            self.last = now.0;
        }
        let dt = (now.0 - self.last).max(0) as f64;
        self.last = now.0;
        let short = (-dt / r.window.0 as f64).exp();
        self.buy *= short;
        self.sell *= short;
        self.base *= (-dt / BASE_TAU_NS).exp();
        match taker {
            Side::Buy => self.buy += usd,
            Side::Sell => self.sell += usd,
        }
        self.base += usd;
        if now.0 - self.start < WARMUP_NS {
            return None;
        }
        // Rates in USD per second: an exponential sum of a steady rate after `elapsed` is
        // rate × tau × (1 − e^(−elapsed/tau)), so divide by that, not tau, while it fills up.
        let elapsed = (now.0 - self.start) as f64;
        let eff_tau_s = BASE_TAU_NS / 1e9 * (1.0 - (-elapsed / BASE_TAU_NS).exp());
        let base_rate = self.base / eff_tau_s;
        let win_s = r.window.0 as f64 / 1e9;
        let total = self.buy + self.sell;
        let (side, flow) = if self.sell >= self.buy {
            (Side::Sell, self.sell)
        } else {
            (Side::Buy, self.buy)
        };
        let burst = flow >= r.min_usd
            && flow / win_s >= r.mult * base_rate
            && total > 0.0
            && flow / total >= r.side_share;
        burst.then_some(side)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    #[test]
    fn leader_move_over_the_window() {
        let mut t = LeaderTrack::default();
        let w = Nanos(1000 * MS);
        let t0 = 1_000_000 * MS;
        // Flat for 2 s, then a 10 bps drop within 300 ms.
        for k in 0..80 {
            assert_eq!(t.on_mid(100.0, Nanos(t0 + k * 25 * MS), w), 0.0);
        }
        let now = t0 + 80 * 25 * MS;
        let r1 = t.on_mid(99.95, Nanos(now), w);
        let r2 = t.on_mid(99.90, Nanos(now + 300 * MS), w);
        assert!((r1 + 5.0).abs() < 1e-6, "{r1}");
        assert!((r2 + 10.0).abs() < 1e-6, "{r2}");
        // 2 s later the window holds only the new level.
        let r3 = t.on_mid(99.90, Nanos(now + 2300 * MS), w);
        assert!(r3.abs() < 1e-6, "{r3}");
    }

    #[test]
    fn burst_needs_warmup_rate_and_one_side() {
        let rule = BurstRule {
            window: Nanos(500 * MS),
            mult: 6.0,
            min_usd: 10_000.0,
            side_share: 0.75,
        };
        let mut f = FlowTrack::default();
        let t0 = 5_000_000 * MS;
        // Normal trading: $2k every second, both sides, for 2 minutes.
        for s in 0..120 {
            let side = if s % 2 == 0 { Side::Buy } else { Side::Sell };
            assert_eq!(
                f.on_trade(side, 2_000.0, Nanos(t0 + s * 1000 * MS), rule),
                None
            );
        }
        let now = t0 + 120 * 1000 * MS;
        // A wave of selling: 6 × $5k within 250 ms.
        let mut hit = None;
        for k in 0..6 {
            hit = hit.or(f.on_trade(Side::Sell, 5_000.0, Nanos(now + k * 50 * MS), rule));
        }
        assert_eq!(hit, Some(Side::Sell));
        // Same size but two-sided: no burst.
        let mut g = FlowTrack::default();
        for s in 0..120 {
            g.on_trade(Side::Buy, 2_000.0, Nanos(t0 + s * 1000 * MS), rule);
        }
        let mut hit = None;
        for k in 0..6 {
            let side = if k % 2 == 0 { Side::Buy } else { Side::Sell };
            hit = hit.or(g.on_trade(side, 5_000.0, Nanos(now + k * 50 * MS), rule));
        }
        assert_eq!(hit, None);
        // Steady one-sided flow just after warm-up is the normal rate, not a burst.
        let mut k = FlowTrack::default();
        let mut hit = None;
        for s in 0..90 {
            hit = hit.or(k.on_trade(Side::Sell, 20_000.0, Nanos(t0 + s * 1000 * MS), rule));
        }
        assert_eq!(hit, None, "steady flow called a burst");
        // During warm-up nothing fires.
        let mut h = FlowTrack::default();
        assert_eq!(h.on_trade(Side::Sell, 1e9, Nanos(t0), rule), None);
    }
}
