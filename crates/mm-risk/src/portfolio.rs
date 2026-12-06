//! Portfolio-level alt exposure. Alts crash together, so per-pair limits alone allow a large
//! loss in a market-wide dump. We cap the **beta-weighted net alt delta** (hedged with a BTC
//! perp beyond the cap) and show a stress test on the dashboard:
//!
//! - all alts move −m (and +m) together, each by β × m: P&L = m × net delta;
//! - the largest single position gaps by `single_gap` on its own (hack, delisting).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exposure {
    /// Signed notional in USD.
    pub notional: f64,
    pub beta: f64,
}

/// Σ β·notional over the alt pairs plus the hedge instrument's signed notional (β = 1).
pub fn net_alt_delta(alts: &[Exposure], hedge_notional: f64) -> f64 {
    alts.iter().map(|e| e.beta * e.notional).sum::<f64>() + hedge_notional
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct StressReport {
    pub net_delta_usd: f64,
    pub gross_usd: f64,
    /// Loss (≥ 0) if every alt falls by the stress move.
    pub all_down_loss: f64,
    pub all_up_loss: f64,
    /// Loss if the largest position gaps against us.
    pub single_gap_loss: f64,
    pub worst_loss: f64,
    pub worst_frac_of_capital: f64,
    pub warn: bool,
}

pub fn stress_test(
    alts: &[Exposure],
    hedge_notional: f64,
    capital: f64,
    move_frac: f64,
    single_gap_frac: f64,
    warn_frac: f64,
) -> StressReport {
    let net = net_alt_delta(alts, hedge_notional);
    let gross = alts.iter().map(|e| e.notional.abs()).sum::<f64>() + hedge_notional.abs();
    let all_down_loss = (net * move_frac).max(0.0);
    let all_up_loss = (-net * move_frac).max(0.0);
    let single_gap_loss = alts
        .iter()
        .map(|e| e.notional.abs() * single_gap_frac)
        .fold(0.0, f64::max);
    let worst = all_down_loss.max(all_up_loss).max(single_gap_loss);
    let frac = if capital > 0.0 { worst / capital } else { 0.0 };
    StressReport {
        net_delta_usd: net,
        gross_usd: gross,
        all_down_loss,
        all_up_loss,
        single_gap_loss,
        worst_loss: worst,
        worst_frac_of_capital: frac,
        warn: frac > warn_frac,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stress() {
        let alts = [
            Exposure {
                notional: 4000.0,
                beta: 1.5,
            },
            Exposure {
                notional: -1000.0,
                beta: 1.0,
            },
        ];
        // Net = 6000 − 1000 = 5000; hedged −2000 on BTC → 3000.
        let r = stress_test(&alts, -2000.0, 50_000.0, 0.3, 0.4, 0.03);
        assert!((r.net_delta_usd - 3000.0).abs() < 1e-9);
        assert!((r.all_down_loss - 900.0).abs() < 1e-9);
        assert_eq!(r.all_up_loss, 0.0);
        assert!((r.single_gap_loss - 1600.0).abs() < 1e-9);
        assert!((r.worst_loss - 1600.0).abs() < 1e-9);
        assert!(r.worst_frac_of_capital > 0.03 && r.warn);
    }
}
