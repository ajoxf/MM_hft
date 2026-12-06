//! Short-horizon volatility: EWMA of squared 1-second log returns of fair value, in bps per
//! √second, plus a rolling one-hour history for the regime percentile.

use mm_core::Nanos;

const HISTORY: usize = 3600;
/// Samples before the estimate is trusted; until then the prior is used.
pub const WARMUP_SAMPLES: u32 = 30;

#[derive(Clone, Debug)]
pub struct Volatility {
    alpha: f64,
    var_bps2: f64,
    prior_bps: f64,
    samples: u32,
    last_px: f64,
    last_ts: Nanos,
    last_ret_bps: f64,
    history: Box<[f64; HISTORY]>,
    hist_len: usize,
    hist_at: usize,
    scratch: Vec<f64>,
    pctl_cache: f64,
}

impl Volatility {
    /// `half_life_secs` in samples of one second; `prior_bps` is used during warm-up.
    pub fn new(half_life_secs: f64, prior_bps: f64) -> Volatility {
        Volatility {
            alpha: 1.0 - (-std::f64::consts::LN_2 / half_life_secs.max(1.0)).exp(),
            var_bps2: prior_bps * prior_bps,
            prior_bps,
            samples: 0,
            last_px: 0.0,
            last_ts: Nanos(0),
            last_ret_bps: 0.0,
            history: Box::new([0.0; HISTORY]),
            hist_len: 0,
            hist_at: 0,
            scratch: Vec::with_capacity(HISTORY),
            pctl_cache: f64::INFINITY,
        }
    }

    /// Feed fair value once per second (the engine timer calls this on second boundaries).
    /// Returns the return just observed in bps, normalised to one second.
    pub fn sample(&mut self, px: f64, now: Nanos) -> Option<f64> {
        if !(px > 0.0 && px.is_finite()) {
            return None;
        }
        if self.last_px <= 0.0 {
            self.last_px = px;
            self.last_ts = now;
            return None;
        }
        let dt_s = ((now.0 - self.last_ts.0) as f64 / 1e9).max(1e-3);
        let r = (px / self.last_px).ln() * 1e4 / dt_s.sqrt();
        self.last_px = px;
        self.last_ts = now;
        self.last_ret_bps = r;
        self.var_bps2 += self.alpha * (r * r - self.var_bps2);
        self.samples = self.samples.saturating_add(1);
        self.history[self.hist_at] = self.sigma_bps();
        self.hist_at = (self.hist_at + 1) % HISTORY;
        self.hist_len = (self.hist_len + 1).min(HISTORY);
        Some(r)
    }

    /// σ in bps per √second. The prior until warmed up, and never below a quarter of it.
    pub fn sigma_bps(&self) -> f64 {
        if self.samples < WARMUP_SAMPLES {
            return self.prior_bps.max(self.var_bps2.sqrt());
        }
        self.var_bps2.sqrt().max(self.prior_bps * 0.25)
    }

    pub fn warmed_up(&self) -> bool {
        self.samples >= WARMUP_SAMPLES
    }

    pub fn last_return_bps(&self) -> f64 {
        self.last_ret_bps
    }

    /// Recompute the `p` percentile of σ over the history (call every few seconds, not per
    /// tick). Needs at least 5 minutes of history; until then returns +∞ (never Elevated).
    pub fn refresh_percentile(&mut self, p: f64) -> f64 {
        if self.hist_len < 300 {
            self.pctl_cache = f64::INFINITY;
            return self.pctl_cache;
        }
        self.scratch.clear();
        self.scratch
            .extend_from_slice(&self.history[..self.hist_len]);
        self.scratch.sort_by(|a, b| a.total_cmp(b));
        let idx = ((self.hist_len as f64 - 1.0) * p.clamp(0.0, 1.0)).round() as usize;
        self.pctl_cache = self.scratch[idx.min(self.hist_len - 1)];
        self.pctl_cache
    }

    pub fn percentile(&self) -> f64 {
        self.pctl_cache
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_known_vol() {
        let mut v = Volatility::new(30.0, 1.0);
        // Alternating ±5 bps moves each second → σ ≈ 5 bps/√s.
        let mut px = 100.0;
        for i in 0..400 {
            px *= if i % 2 == 0 { 1.0005 } else { 1.0 / 1.0005 };
            v.sample(px, Nanos::from_secs(i));
        }
        assert!((v.sigma_bps() - 5.0).abs() < 0.1, "{}", v.sigma_bps());
        let p = v.refresh_percentile(0.8);
        assert!((p - 5.0).abs() < 0.5, "{p}");
    }

    #[test]
    fn prior_during_warmup() {
        let mut v = Volatility::new(30.0, 2.0);
        v.sample(1.0, Nanos(0));
        v.sample(1.0, Nanos::from_secs(1));
        assert_eq!(v.sigma_bps(), 2.0);
        assert!(v.refresh_percentile(0.8).is_infinite());
    }
}
