//! The skew → passive → aggressive ladder as a pure decision function.

use mm_core::config::HedgingCfg;
use mm_core::{Instrument, Px, Qty, Rounding, Side};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HedgeDecision {
    None,
    /// Post-only reduce-only at `px` (the touch on the reducing side).
    Passive {
        side: Side,
        px: Px,
        qty: Qty,
    },
    /// IOC reduce-only with a protective limit `px`.
    Aggressive {
        side: Side,
        px: Px,
        qty: Qty,
        why: &'static str,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct HedgeInputs {
    /// Signed position in lots and base units.
    pub position_lots: i64,
    pub position_base: f64,
    pub mark: f64,
    pub limit_usd: f64,
    pub age_secs: f64,
    pub extreme: bool,
    /// Flatten everything now (kill switch / desk flatten).
    pub flatten: bool,
    pub best_bid: Option<Px>,
    pub best_ask: Option<Px>,
    /// Largest single hedge order (USD); bigger positions are worked in chunks.
    pub max_chunk_usd: f64,
    /// Protective band for IOC limits, bps beyond the touch.
    pub ioc_band_bps: f64,
}

pub fn decide(inst: &Instrument, cfg: &HedgingCfg, i: &HedgeInputs) -> HedgeDecision {
    if i.position_lots == 0 || i.mark.is_nan() || i.mark <= 0.0 || i.limit_usd <= 0.0 {
        return HedgeDecision::None;
    }
    let side = if i.position_lots > 0 {
        Side::Sell
    } else {
        Side::Buy
    };
    let frac = (i.position_base * i.mark).abs() / i.limit_usd;
    let bpl = inst.base_per_lot_f64();
    let chunk_lots = if bpl > 0.0 {
        ((i.max_chunk_usd / i.mark / bpl).floor() as i64).max(inst.min_size.0.max(1))
    } else {
        return HedgeDecision::None;
    };
    let lots_to = |target_frac: f64| -> i64 {
        let target_base = target_frac * i.limit_usd / i.mark;
        let excess = i.position_base.abs() - target_base;
        let lots = inst
            .qty_from_base_f64(excess.max(0.0), Rounding::Up)
            .map(|q| q.0)
            .unwrap_or(0);
        lots.min(i.position_lots.abs()).min(chunk_lots)
    };
    let too_old = i.age_secs > cfg.max_inventory_age_secs as f64;
    let aggressive_why = if i.flatten {
        Some("flatten")
    } else if i.extreme {
        Some("extreme regime")
    } else if too_old {
        Some("inventory older than max_inventory_age_secs")
    } else if frac >= cfg.aggressive_at_frac {
        Some("inventory above aggressive_at_frac")
    } else {
        None
    };
    if let Some(why) = aggressive_why {
        let full = i.flatten || i.extreme || too_old;
        let lots = if full {
            i.position_lots.abs().min(chunk_lots)
        } else {
            lots_to(cfg.passive_at_frac)
        };
        let touch = match side {
            Side::Sell => i.best_bid,
            Side::Buy => i.best_ask,
        };
        let Some(touch) = touch else {
            return HedgeDecision::None;
        };
        let tp = inst.px_f64(touch);
        let (lim, rnd) = match side {
            Side::Sell => (tp * (1.0 - i.ioc_band_bps / 1e4), Rounding::Down),
            Side::Buy => (tp * (1.0 + i.ioc_band_bps / 1e4), Rounding::Up),
        };
        return match inst.px_from_f64(lim, rnd) {
            Ok(px) if lots > 0 && px.0 > 0 => HedgeDecision::Aggressive {
                side,
                px,
                qty: Qty(lots),
                why,
            },
            _ => HedgeDecision::None,
        };
    }
    if frac >= cfg.passive_at_frac {
        let lots = lots_to(cfg.passive_at_frac * 0.5);
        // Join the touch on our side: selling joins the best ask, buying the best bid.
        let px = match side {
            Side::Sell => i.best_ask,
            Side::Buy => i.best_bid,
        };
        if let Some(px) = px
            && lots > 0
        {
            return HedgeDecision::Passive {
                side,
                px,
                qty: Qty(lots),
            };
        }
    }
    HedgeDecision::None
}

/// Portfolio hedge on the BTC perp. Returns the signed USD notional to trade on the hedge
/// instrument (+ buy) and whether it must be aggressive. Above the cap: bring net delta back
/// to 80% of the cap (aggressive above 120%). Below half the cap with a hedge on: unwind it
/// passively toward zero.
pub fn portfolio_hedge(net_delta_usd: f64, cap_usd: f64, hedge_notional_usd: f64) -> (f64, bool) {
    if cap_usd <= 0.0 {
        return (0.0, false);
    }
    let a = net_delta_usd.abs();
    if a > cap_usd {
        let target = net_delta_usd.signum() * 0.8 * cap_usd;
        return (target - net_delta_usd, a > 1.2 * cap_usd);
    }
    if a < 0.5 * cap_usd && hedge_notional_usd.abs() > 0.0 {
        // Unwind only as far as keeps the net inside half the cap.
        let room = 0.5 * cap_usd - a;
        let unwind = (-hedge_notional_usd).clamp(-room, room);
        return (unwind, false);
    }
    (0.0, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{Dec, Grid, InstrumentId, InstrumentKind, InstrumentState, Symbol, Venue};

    fn inst() -> Instrument {
        Instrument {
            id: InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap()),
            kind: InstrumentKind::Swap,
            base: Symbol::new("ARB").unwrap(),
            quote: Symbol::new("USDT").unwrap(),
            settle: None,
            tick: Grid::parse("0.0001").unwrap(),
            lot: Grid::parse("1").unwrap(),
            min_size: Qty(1),
            contract_base: Dec::new(1, 0),
            state: InstrumentState::Live,
            list_time_ms: 0,
            fee_group: Some(1),
        }
    }

    fn cfg() -> HedgingCfg {
        HedgingCfg {
            passive_at_frac: 0.4,
            aggressive_at_frac: 0.8,
            max_inventory_age_secs: 600,
        }
    }

    fn inputs(lots: i64) -> HedgeInputs {
        HedgeInputs {
            position_lots: lots,
            position_base: lots as f64,
            mark: 1.0,
            limit_usd: 5000.0,
            age_secs: 10.0,
            extreme: false,
            flatten: false,
            best_bid: Some(Px(9999)),
            best_ask: Some(Px(10001)),
            max_chunk_usd: 1000.0,
            ioc_band_bps: 10.0,
        }
    }

    #[test]
    fn ladder() {
        let i = inst();
        assert_eq!(decide(&i, &cfg(), &inputs(1000)), HedgeDecision::None);
        // 50%: passive sell down to 20% (1500 lots → chunk 1000).
        match decide(&i, &cfg(), &inputs(2500)) {
            HedgeDecision::Passive { side, px, qty } => {
                assert_eq!((side, px, qty), (Side::Sell, Px(10001), Qty(1000)));
            }
            d => panic!("{d:?}"),
        }
        // Short 45%: passive buy at the bid.
        assert!(matches!(
            decide(&i, &cfg(), &inputs(-2250)),
            HedgeDecision::Passive {
                side: Side::Buy,
                px: Px(9999),
                ..
            }
        ));
        // 90%: aggressive sell, limit 10 bps under the bid.
        match decide(&i, &cfg(), &inputs(4500)) {
            HedgeDecision::Aggressive { side, px, qty, .. } => {
                assert_eq!(side, Side::Sell);
                assert_eq!(px, Px(9989));
                assert_eq!(qty, Qty(1000));
            }
            d => panic!("{d:?}"),
        }
        // Old small inventory: flatten fully.
        let mut old = inputs(300);
        old.age_secs = 700.0;
        assert!(matches!(
            decide(&i, &cfg(), &old),
            HedgeDecision::Aggressive { qty: Qty(300), .. }
        ));
    }

    #[test]
    fn portfolio() {
        let (d, aggr) = portfolio_hedge(9000.0, 7500.0, 0.0);
        assert!((d + 3000.0).abs() < 1e-9 && !aggr);
        let (_, aggr) = portfolio_hedge(-10000.0, 7500.0, 0.0);
        assert!(aggr);
        // Net 2000 (< 3750) with a −4000 hedge: unwind up to 1750.
        let (d, _) = portfolio_hedge(2000.0, 7500.0, -4000.0);
        assert!((d - 1750.0).abs() < 1e-9);
        assert_eq!(portfolio_hedge(5000.0, 7500.0, 0.0), (0.0, false));
    }
}
