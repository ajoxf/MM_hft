//! Markouts: for every fill, the mid at +h for each horizon, signed so that + is good for us.
//! Pending fills sit in a ring sorted by time; the engine timer resolves them.

use mm_core::{Nanos, Side};
use serde::Serialize;
use std::collections::VecDeque;

pub const N_HORIZONS: usize = 5;
/// 5 s markout histogram: 3 bps buckets from −30 to +30 bps, plus two overflow buckets.
pub const HIST_BUCKETS: usize = 22;
const HIST_LO: f64 = -30.0;
const HIST_W: f64 = 3.0;

#[derive(Clone, Copy, Debug)]
struct Pending {
    fill_id: u64,
    pair: u16,
    sign: f64,
    mid0: f64,
    notional: f64,
    ts: Nanos,
    next: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkoutResult {
    pub fill_id: u64,
    pub pair: u16,
    pub horizon: usize,
    pub bps: f64,
    pub usd: f64,
}

/// Aggregates per pair (and desk).
#[derive(Clone, Debug, Default, Serialize)]
pub struct MarkoutStats {
    pub buy_sum: [f64; N_HORIZONS],
    pub buy_n: [u64; N_HORIZONS],
    pub sell_sum: [f64; N_HORIZONS],
    pub sell_n: [u64; N_HORIZONS],
    /// Σ markout USD at each horizon.
    pub usd: [f64; N_HORIZONS],
    pub hist5s: Vec<u64>,
    /// EWMA of 5 s markout loss (bps, ≥ 0): the quoter's toxicity input.
    pub toxicity_bps: f64,
}

impl MarkoutStats {
    fn new() -> MarkoutStats {
        MarkoutStats {
            hist5s: vec![0; HIST_BUCKETS],
            ..Default::default()
        }
    }

    pub fn avg(&self, h: usize) -> Option<f64> {
        let n = self.buy_n[h] + self.sell_n[h];
        (n > 0).then(|| (self.buy_sum[h] + self.sell_sum[h]) / n as f64)
    }
}

pub struct MarkoutTracker {
    horizons_ns: [i64; N_HORIZONS],
    headline: usize,
    pending: VecDeque<Pending>,
    pub per_pair: Vec<MarkoutStats>,
    pub desk: MarkoutStats,
    tox_alpha: f64,
}

impl MarkoutTracker {
    /// `horizons_ms` must have N_HORIZONS ascending entries (config validated); the 5 s
    /// horizon (or the middle one) is the headline.
    pub fn new(horizons_ms: &[u64]) -> MarkoutTracker {
        let mut h = [0i64; N_HORIZONS];
        for (i, v) in horizons_ms.iter().take(N_HORIZONS).enumerate() {
            h[i] = *v as i64 * 1_000_000;
        }
        for i in horizons_ms.len().min(N_HORIZONS)..N_HORIZONS {
            h[i] = if i == 0 { 1_000_000 } else { h[i - 1] * 2 };
        }
        let headline = horizons_ms
            .iter()
            .position(|v| *v == 5000)
            .unwrap_or(N_HORIZONS / 2)
            .min(N_HORIZONS - 1);
        MarkoutTracker {
            horizons_ns: h,
            headline,
            pending: VecDeque::with_capacity(4096),
            per_pair: Vec::new(),
            desk: MarkoutStats::new(),
            tox_alpha: 0.1,
        }
    }

    pub fn headline(&self) -> usize {
        self.headline
    }

    pub fn horizons_ms(&self) -> [i64; N_HORIZONS] {
        self.horizons_ns.map(|n| n / 1_000_000)
    }

    pub fn ensure_pairs(&mut self, n: usize) {
        while self.per_pair.len() < n {
            self.per_pair.push(MarkoutStats::new());
        }
    }

    pub fn toxicity(&self, pair: u16) -> f64 {
        self.per_pair
            .get(pair as usize)
            .map(|s| s.toxicity_bps)
            .unwrap_or(0.0)
    }

    pub fn on_fill(
        &mut self,
        fill_id: u64,
        pair: u16,
        side: Side,
        mid0: f64,
        notional: f64,
        ts: Nanos,
    ) {
        if mid0 > 0.0 {
            self.pending.push_back(Pending {
                fill_id,
                pair,
                sign: side.sign() as f64,
                mid0,
                notional,
                ts,
                next: 0,
            });
        }
    }

    /// Resolve every horizon that has elapsed, using `mid(pair)` now. Results go to `out`.
    pub fn resolve(
        &mut self,
        now: Nanos,
        mid: impl Fn(u16) -> Option<f64>,
        out: &mut Vec<MarkoutResult>,
    ) {
        self.ensure_pairs(
            self.pending
                .iter()
                .map(|p| p.pair as usize + 1)
                .max()
                .unwrap_or(0),
        );
        let n = self.pending.len();
        for _ in 0..n {
            let Some(mut p) = self.pending.pop_front() else {
                break;
            };
            while p.next < N_HORIZONS && now.0 - p.ts.0 >= self.horizons_ns[p.next] {
                if let Some(m) = mid(p.pair).filter(|m| *m > 0.0) {
                    let bps = p.sign * (m / p.mid0 - 1.0) * 1e4;
                    let usd = bps * p.notional / 1e4;
                    self.record(p.pair, p.sign, p.next, bps, usd);
                    out.push(MarkoutResult {
                        fill_id: p.fill_id,
                        pair: p.pair,
                        horizon: p.next,
                        bps,
                        usd,
                    });
                }
                p.next += 1;
            }
            if p.next < N_HORIZONS {
                self.pending.push_back(p);
            }
        }
    }

    fn record(&mut self, pair: u16, sign: f64, h: usize, bps: f64, usd: f64) {
        let headline = self.headline;
        let alpha = self.tox_alpha;
        for s in [&mut self.desk]
            .into_iter()
            .chain(self.per_pair.get_mut(pair as usize))
        {
            if sign > 0.0 {
                s.buy_sum[h] += bps;
                s.buy_n[h] += 1;
            } else {
                s.sell_sum[h] += bps;
                s.sell_n[h] += 1;
            }
            s.usd[h] += usd;
            if h == headline {
                let b = ((bps - HIST_LO) / HIST_W).floor() + 1.0;
                let idx = (b.max(0.0) as usize).min(HIST_BUCKETS - 1);
                s.hist5s[idx] += 1;
                s.toxicity_bps += alpha * ((-bps).max(0.0) - s.toxicity_bps);
            }
        }
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

/// Bucket labels for the 5 s histogram (lower edges; first and last are overflow).
pub fn hist_edges() -> Vec<f64> {
    (0..HIST_BUCKETS)
        .map(|i| HIST_LO + (i as f64 - 1.0) * HIST_W)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_horizons_signed() {
        let mut t = MarkoutTracker::new(&[100, 1000, 5000, 30000, 60000]);
        assert_eq!(t.headline(), 2);
        t.on_fill(1, 0, Side::Buy, 100.0, 1000.0, Nanos(0));
        t.on_fill(2, 0, Side::Sell, 100.0, 1000.0, Nanos(0));
        let mut out = Vec::new();
        // Mid falls 10 bps: bad for the buy, good for the sell.
        t.resolve(Nanos::from_millis(5000), |_| Some(99.9), &mut out);
        assert_eq!(out.len(), 6);
        let buy5 = out
            .iter()
            .find(|r| r.fill_id == 1 && r.horizon == 2)
            .unwrap();
        assert!((buy5.bps + 10.0).abs() < 1e-6 && (buy5.usd + 1.0).abs() < 1e-6);
        let sell5 = out
            .iter()
            .find(|r| r.fill_id == 2 && r.horizon == 2)
            .unwrap();
        assert!((sell5.bps - 10.0).abs() < 1e-6);
        assert_eq!(t.pending(), 2);
        assert!(t.toxicity(0) > 0.0);
        assert_eq!(t.per_pair[0].hist5s.iter().sum::<u64>(), 2);
        out.clear();
        t.resolve(Nanos::from_millis(60_000), |_| Some(100.0), &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(t.pending(), 0);
        assert_eq!(t.desk.avg(2), Some(0.0));
        assert_eq!(hist_edges().len(), HIST_BUCKETS);
    }
}
