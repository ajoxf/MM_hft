//! Regimes (§1.3): `Calm` (σ below its 80th percentile), `Elevated` (above: wider spreads, the
//! main profit window), `Extreme` (price gap > N σ, lead venue stale, or lead/local divergence
//! above the limit): pull all quotes, hedge to flat, cool off.

use mm_core::Nanos;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Regime {
    Calm,
    Elevated,
    Extreme,
}

impl Regime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Regime::Calm => "CALM",
            Regime::Elevated => "ELEVATED",
            Regime::Extreme => "EXTREME",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RegimeInputs {
    pub sigma_bps: f64,
    pub sigma_pctl: f64,
    /// Latest 1 s return (bps), checked against `extreme_gap_sigmas × σ`.
    pub last_return_bps: f64,
    pub ref_stale: bool,
    pub divergence: f64,
}

#[derive(Clone, Debug)]
pub struct RegimeTracker {
    gap_sigmas: f64,
    max_divergence: f64,
    cooloff_ns: i64,
    extreme_until: Nanos,
    regime: Regime,
    reason: &'static str,
}

impl RegimeTracker {
    pub fn new(gap_sigmas: f64, max_divergence: f64, cooloff_secs: u64) -> RegimeTracker {
        RegimeTracker {
            gap_sigmas,
            max_divergence,
            cooloff_ns: (cooloff_secs as i64).saturating_mul(1_000_000_000),
            extreme_until: Nanos(0),
            regime: Regime::Calm,
            reason: "",
        }
    }

    /// Returns the regime and whether it changed.
    pub fn update(&mut self, i: &RegimeInputs, now: Nanos) -> (Regime, bool) {
        let trigger = if i.ref_stale {
            Some("lead venue stale")
        } else if i.divergence > self.max_divergence {
            Some("lead vs local mid divergence")
        } else if i.sigma_bps > 0.0 && i.last_return_bps.abs() > self.gap_sigmas * i.sigma_bps {
            Some("price gap beyond extreme_gap_sigmas")
        } else {
            None
        };
        if let Some(r) = trigger {
            // Ref staleness and divergence hold the pair out only while they last, plus cool-off.
            self.extreme_until = Nanos(now.0.saturating_add(self.cooloff_ns));
            self.reason = r;
        }
        let next = if now < self.extreme_until {
            Regime::Extreme
        } else if i.sigma_bps > i.sigma_pctl {
            Regime::Elevated
        } else {
            Regime::Calm
        };
        let changed = next != self.regime;
        self.regime = next;
        (next, changed)
    }

    pub fn regime(&self) -> Regime {
        self.regime
    }

    /// Why the last Extreme was entered.
    pub fn reason(&self) -> &'static str {
        self.reason
    }

    pub fn extreme_until(&self) -> Nanos {
        self.extreme_until
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_and_cooloff() {
        let mut r = RegimeTracker::new(6.0, 0.02, 120);
        let base = RegimeInputs {
            sigma_bps: 2.0,
            sigma_pctl: 3.0,
            ..Default::default()
        };
        assert_eq!(r.update(&base, Nanos::from_secs(1)).0, Regime::Calm);
        let hot = RegimeInputs {
            sigma_bps: 4.0,
            ..base
        };
        assert_eq!(
            r.update(&hot, Nanos::from_secs(2)),
            (Regime::Elevated, true)
        );
        let gap = RegimeInputs {
            last_return_bps: -30.0,
            ..base
        };
        assert_eq!(r.update(&gap, Nanos::from_secs(3)).0, Regime::Extreme);
        assert_eq!(r.update(&base, Nanos::from_secs(100)).0, Regime::Extreme);
        assert_eq!(r.update(&base, Nanos::from_secs(124)).0, Regime::Calm);
        let stale = RegimeInputs {
            ref_stale: true,
            ..base
        };
        assert_eq!(r.update(&stale, Nanos::from_secs(200)).0, Regime::Extreme);
        assert_eq!(r.reason(), "lead venue stale");
    }
}
