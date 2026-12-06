//! Lead-lag: how long the local book takes to follow a move on the lead venue. Used by the
//! scanner (§5.2: exclude books that reliably lag the lead by > 100 ms) and shown in the monitor.
//!
//! Method: each time the lead mid moves by at least `move_bps`, start a probe; the probe ends
//! when the local mid has moved half as far in the same direction (lag recorded) or after the
//! window (no response). Fixed-size buffers, no allocation per event.

use mm_core::Nanos;

const PROBES: usize = 8;
const SAMPLES: usize = 256;

#[derive(Clone, Copy, Debug, Default)]
struct Probe {
    start: Nanos,
    local_at_start: f64,
    target: f64,
    dir: f64,
    live: bool,
}

#[derive(Clone, Debug)]
pub struct LeadLag {
    move_bps: f64,
    window_ns: i64,
    last_lead: f64,
    probes: [Probe; PROBES],
    lags_ms: [f64; SAMPLES],
    n: usize,
    at: usize,
    misses: u64,
    hits: u64,
}

impl LeadLag {
    pub fn new(move_bps: f64, window_ms: i64) -> LeadLag {
        LeadLag {
            move_bps,
            window_ns: window_ms * 1_000_000,
            last_lead: 0.0,
            probes: [Probe::default(); PROBES],
            lags_ms: [0.0; SAMPLES],
            n: 0,
            at: 0,
            misses: 0,
            hits: 0,
        }
    }

    pub fn on_lead(&mut self, lead_mid: f64, local_mid: f64, now: Nanos) {
        if self.last_lead <= 0.0 {
            self.last_lead = lead_mid;
            return;
        }
        let mv = (lead_mid / self.last_lead - 1.0) * 1e4;
        if mv.abs() < self.move_bps || local_mid <= 0.0 {
            return;
        }
        self.last_lead = lead_mid;
        if let Some(p) = self.probes.iter_mut().find(|p| !p.live) {
            *p = Probe {
                start: now,
                local_at_start: local_mid,
                target: mv.abs() * 0.5,
                dir: mv.signum(),
                live: true,
            };
        }
    }

    pub fn on_local(&mut self, local_mid: f64, now: Nanos) {
        for i in 0..PROBES {
            let p = self.probes[i];
            if !p.live {
                continue;
            }
            let moved = (local_mid / p.local_at_start - 1.0) * 1e4 * p.dir;
            if moved >= p.target {
                self.record((now.0 - p.start.0) as f64 / 1e6);
                self.probes[i].live = false;
            } else if now.0 - p.start.0 > self.window_ns {
                self.misses += 1;
                self.probes[i].live = false;
            }
        }
    }

    fn record(&mut self, ms: f64) {
        self.hits += 1;
        self.lags_ms[self.at] = ms;
        self.at = (self.at + 1) % SAMPLES;
        self.n = (self.n + 1).min(SAMPLES);
    }

    /// Median lag (ms) of probes that got a response.
    pub fn median_lag_ms(&self) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        let mut v = self.lags_ms[..self.n].to_vec();
        v.sort_by(|a, b| a.total_cmp(b));
        Some(v[v.len() / 2])
    }

    /// Share of lead moves the local book followed within the window.
    pub fn follow_rate(&self) -> Option<f64> {
        let t = self.hits + self.misses;
        (t > 0).then(|| self.hits as f64 / t as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_lag() {
        let mut l = LeadLag::new(2.0, 1000);
        for k in 0..10 {
            let t0 = Nanos::from_secs(k * 2);
            let up = if k % 2 == 0 { 1.0 } else { -1.0 };
            let base = 100.0;
            l.on_lead(base, base, t0);
            l.on_lead(base * (1.0 + up * 5e-4), base, Nanos(t0.0 + 1));
            l.on_local(base * (1.0 + up * 4e-4), Nanos(t0.0 + 120_000_000));
        }
        let m = l.median_lag_ms().unwrap();
        assert!((m - 120.0).abs() < 1.0, "{m}");
        assert_eq!(l.follow_rate(), Some(1.0));
    }
}
