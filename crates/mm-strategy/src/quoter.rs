//! Avellaneda–Stoikov quoter with fees in the minimum half-spread, inventory skew, layering and the
//! one-sided inventory pull (§1.3), in normalised units:
//!
//! ```text
//! q_n      = inventory USD / pair limit USD                (−1 … +1)
//! skew     = q_n · γ · σ² · τ                              (bps; σ in bps/√s, τ in s)
//! r        = fair_value · (1 − skew / 10⁴)
//! δ        = max(fee + min_edge, k_σ·σ + k_tox·toxicity + fee) × spread multiplier   (bps)
//! level i  : bid = r·(1 − (δ + i·spacing)/10⁴) rounded down, ask = r·(1 + …) rounded up
//! ```
//!
//! Every price is clamped so a post-only order cannot cross the local touch. Output is a
//! fixed-size [`QuoteSet`]: no allocation.

use mm_core::{Instrument, Px, Qty, Rounding};

pub const MAX_LEVELS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteLevel {
    pub px: Px,
    pub qty: Qty,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuoteSet {
    pub bids: [Option<QuoteLevel>; MAX_LEVELS],
    pub asks: [Option<QuoteLevel>; MAX_LEVELS],
    /// Final half-spread in bps (after multipliers).
    pub half_spread_bps: f64,
    pub reservation: f64,
    pub skew_bps: f64,
    /// Why a side is empty, for the dashboard note under the depth ladder.
    pub bid_note: &'static str,
    pub ask_note: &'static str,
}

/// Static quoting parameters (from `quoting` config, possibly overridden per pair).
#[derive(Clone, Debug, PartialEq)]
pub struct QuoteParams {
    pub gamma: f64,
    pub tau_secs: f64,
    pub k_sigma: f64,
    pub k_tox: f64,
    pub min_edge_bps: f64,
    pub levels: usize,
    pub level_spacing_bps: f64,
    pub size_ladder: [f64; MAX_LEVELS],
    pub quote_size_usd: f64,
    pub inventory_pull_frac: f64,
    /// Largest notional per order (the risk gate's limit); level sizes are capped to it.
    pub max_order_usd: f64,
}

impl QuoteParams {
    pub fn from_cfg(q: &mm_core::config::QuotingCfg) -> QuoteParams {
        let mut ladder = [1.0; MAX_LEVELS];
        for (d, s) in ladder.iter_mut().zip(q.size_ladder.iter()) {
            *d = *s;
        }
        QuoteParams {
            gamma: q.gamma,
            tau_secs: q.tau_secs,
            k_sigma: q.k_sigma,
            k_tox: q.k_tox,
            min_edge_bps: q.min_edge_bps,
            levels: q.levels.min(MAX_LEVELS),
            level_spacing_bps: q.level_spacing_bps,
            size_ladder: ladder,
            quote_size_usd: q.quote_size_usd,
            inventory_pull_frac: q.inventory_pull_frac,
            max_order_usd: f64::INFINITY,
        }
    }
}

/// Market and risk state for one pair at one instant.
#[derive(Clone, Copy, Debug)]
pub struct QuoteInputs {
    pub fair_value: f64,
    pub sigma_bps: f64,
    /// Recent markout loss rate (bps, ≥ 0).
    pub toxicity_bps: f64,
    /// Signed inventory in base units.
    pub inventory_base: f64,
    pub pair_limit_usd: f64,
    pub maker_fee_bps: f64,
    /// Product of regime, gross-inventory and no-reference multipliers (≥ 1).
    pub spread_mult: f64,
    /// Size multiplier (≤ 1: new listings, half-limit pilot weeks).
    pub size_mult: f64,
    pub best_bid: Option<Px>,
    pub best_ask: Option<Px>,
    /// Risk may forbid a side outright (e.g. leverage or net-delta cap on the adding side).
    pub allow_bid: bool,
    pub allow_ask: bool,
}

pub fn compute_quotes(inst: &Instrument, p: &QuoteParams, i: &QuoteInputs) -> QuoteSet {
    let mut out = QuoteSet::default();
    let fv = i.fair_value;
    if !(fv > 0.0 && fv.is_finite()) || i.pair_limit_usd <= 0.0 {
        out.bid_note = "no fair value";
        out.ask_note = "no fair value";
        return out;
    }
    let sigma = i.sigma_bps.max(0.0);
    let inv_usd = i.inventory_base * fv;
    let q_n = (inv_usd / i.pair_limit_usd).clamp(-1.5, 1.5);
    let skew = q_n * p.gamma * sigma * sigma * p.tau_secs;
    let r = fv * (1.0 - skew / 1e4);
    let floor = i.maker_fee_bps + p.min_edge_bps;
    let model = p.k_sigma * sigma + p.k_tox * i.toxicity_bps.max(0.0) + i.maker_fee_bps;
    let delta = floor.max(model) * i.spread_mult.max(1.0);
    out.half_spread_bps = delta;
    out.reservation = r;
    out.skew_bps = skew;

    let limit_base = i.pair_limit_usd / fv;
    let mut head_buy = (limit_base - i.inventory_base).max(0.0);
    let mut head_sell = (limit_base + i.inventory_base).max(0.0);
    let pull_bid = q_n >= p.inventory_pull_frac;
    let pull_ask = q_n <= -p.inventory_pull_frac;
    out.bid_note = if !i.allow_bid {
        "bid side blocked by risk"
    } else if pull_bid {
        "bid pulled: long inventory above pull threshold"
    } else {
        ""
    };
    out.ask_note = if !i.allow_ask {
        "ask side blocked by risk"
    } else if pull_ask {
        "ask pulled: short inventory above pull threshold"
    } else {
        ""
    };
    let bpl = inst.base_per_lot_f64();
    for lvl in 0..p.levels.min(MAX_LEVELS) {
        let off = (delta + lvl as f64 * p.level_spacing_bps) / 1e4;
        // Cap at 98% of the order limit: the ask's price sits above fair value.
        let usd = (p.quote_size_usd * p.size_ladder[lvl] * i.size_mult.max(0.0))
            .min(p.max_order_usd * 0.98);
        let want_base = usd / fv;
        if i.allow_bid && !pull_bid {
            let mut px = inst.px_from_f64(r * (1.0 - off), Rounding::Down).ok();
            if let (Some(p0), Some(ba)) = (px, i.best_ask) {
                px = Some(Px(p0.0.min(ba.0 - 1)));
            }
            if let Some(q) = size_level(inst, want_base.min(head_buy), want_base, bpl)
                && let Some(px) = px.filter(|p| p.0 > 0)
            {
                head_buy -= q.0 as f64 * bpl;
                out.bids[lvl] = Some(QuoteLevel { px, qty: q });
            }
        }
        if i.allow_ask && !pull_ask {
            let mut px = inst.px_from_f64(r * (1.0 + off), Rounding::Up).ok();
            if let (Some(p0), Some(bb)) = (px, i.best_bid) {
                px = Some(Px(p0.0.max(bb.0 + 1)));
            }
            if let Some(q) = size_level(inst, want_base.min(head_sell), want_base, bpl)
                && let Some(px) = px.filter(|p| p.0 > 0)
            {
                head_sell -= q.0 as f64 * bpl;
                out.asks[lvl] = Some(QuoteLevel { px, qty: q });
            }
        }
    }
    if out.bids.iter().all(Option::is_none) && out.bid_note.is_empty() {
        out.bid_note = "bid empty: no inventory headroom or below minimum size";
    }
    if out.asks.iter().all(Option::is_none) && out.ask_note.is_empty() {
        out.ask_note = "ask empty: no inventory headroom or below minimum size";
    }
    out
}

/// Round a level size down to lots, enforcing the minimum size. A level whose headroom-limited
/// size is below the minimum is dropped; the minimum is used when the configured size is
/// below it but within 2× (so tiny quote sizes on coarse-lot instruments still quote).
fn size_level(inst: &Instrument, base: f64, want_base: f64, bpl: f64) -> Option<Qty> {
    if base.is_nan() || base <= 0.0 || bpl <= 0.0 {
        return None;
    }
    let q = inst.qty_from_base_f64(base, Rounding::Down).ok()?;
    if q >= inst.min_size && q.0 > 0 {
        return Some(q);
    }
    let min_base = inst.min_size.0.max(1) as f64 * bpl;
    (min_base <= base + 1e-12 && min_base <= 2.0 * want_base).then_some(Qty(inst.min_size.0.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{Dec, Grid, InstrumentId, InstrumentKind, InstrumentState, Symbol, Venue};

    pub(crate) fn inst() -> Instrument {
        // Tick 0.0001, lot 1 contract of 1 base unit, min 1.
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

    fn params() -> QuoteParams {
        QuoteParams {
            gamma: 0.1,
            tau_secs: 30.0,
            k_sigma: 1.0,
            k_tox: 0.5,
            min_edge_bps: 2.0,
            levels: 3,
            level_spacing_bps: 3.0,
            size_ladder: [1.0, 1.5, 2.0, 1.0, 1.0],
            quote_size_usd: 125.0,
            inventory_pull_frac: 0.7,
            max_order_usd: 250.0,
        }
    }

    fn inputs() -> QuoteInputs {
        QuoteInputs {
            fair_value: 1.0,
            sigma_bps: 2.0,
            toxicity_bps: 0.0,
            inventory_base: 0.0,
            pair_limit_usd: 5000.0,
            maker_fee_bps: 0.8,
            spread_mult: 1.0,
            size_mult: 1.0,
            best_bid: Some(Px(9990)),
            best_ask: Some(Px(10010)),
            allow_bid: true,
            allow_ask: true,
        }
    }

    #[test]
    fn symmetric_when_flat() {
        let q = compute_quotes(&inst(), &params(), &inputs());
        // δ = max(2.8, 2 + 0.8) = 2.8 bps → bid 0.99972 → 9997 ticks (down), ask 10003 (up).
        assert!((q.half_spread_bps - 2.8).abs() < 1e-9);
        assert_eq!(q.bids[0].unwrap().px, Px(9997));
        assert_eq!(q.asks[0].unwrap().px, Px(10003));
        assert_eq!(q.bids[0].unwrap().qty, Qty(125));
        assert_eq!(q.bids[2].unwrap().qty, Qty(245)); // capped at 98% of the $250 max order
        assert!(q.bids[3].is_none());
        // Bid levels strictly descending, asks ascending.
        assert!(q.bids[1].unwrap().px < q.bids[0].unwrap().px);
        assert!(q.asks[1].unwrap().px > q.asks[0].unwrap().px);
    }

    #[test]
    fn long_inventory_skews_down_and_pulls_bid() {
        let mut i = inputs();
        i.inventory_base = 2000.0; // 40% of limit
        let q = compute_quotes(&inst(), &params(), &i);
        assert!(q.skew_bps > 0.0 && q.reservation < 1.0);
        let flat = compute_quotes(&inst(), &params(), &inputs());
        assert!(q.asks[0].unwrap().px <= flat.asks[0].unwrap().px);
        i.inventory_base = 3600.0; // 72% ≥ 70% pull
        let q = compute_quotes(&inst(), &params(), &i);
        assert!(q.bids.iter().all(Option::is_none));
        assert!(q.asks[0].is_some());
        assert!(q.bid_note.contains("pulled"));
    }

    #[test]
    fn never_crosses_touch_and_respects_headroom() {
        let mut i = inputs();
        i.best_bid = Some(Px(9999));
        i.best_ask = Some(Px(10000));
        i.inventory_base = -3000.0; // short: skew pushes bid up toward the ask
        i.sigma_bps = 6.0;
        let q = compute_quotes(&inst(), &params(), &i);
        for l in q.bids.iter().flatten() {
            assert!(l.px.0 < 10000, "{l:?}");
        }
        for l in q.asks.iter().flatten() {
            assert!(l.px.0 > 9999, "{l:?}");
        }
        // Headroom on the buy side = 5000 + 3000 base; sell side 2000 base.
        let mut i = inputs();
        i.inventory_base = -4900.0;
        i.pair_limit_usd = 5000.0;
        let q = compute_quotes(&inst(), &params(), &i);
        assert!(q.asks.iter().all(Option::is_none)); // pulled at 98% short
        let mut i = inputs();
        i.inventory_base = 4950.0;
        i.allow_bid = true;
        let mut p = params();
        p.inventory_pull_frac = 1.0;
        let q = compute_quotes(&inst(), &p, &i);
        let total: i64 = q.bids.iter().flatten().map(|l| l.qty.0).sum();
        assert!(total <= 50, "{total}");
    }

    #[test]
    fn multipliers_and_blocks() {
        let mut i = inputs();
        i.spread_mult = 2.0;
        i.toxicity_bps = 4.0;
        let q = compute_quotes(&inst(), &params(), &i);
        assert!((q.half_spread_bps - 2.0 * (2.0 + 2.0 + 0.8)).abs() < 1e-9);
        i.allow_ask = false;
        let q = compute_quotes(&inst(), &params(), &i);
        assert!(q.asks.iter().all(Option::is_none) && q.ask_note.contains("risk"));
        i.fair_value = f64::NAN;
        let q = compute_quotes(&inst(), &params(), &i);
        assert!(q.bids.iter().all(Option::is_none));
    }
}
