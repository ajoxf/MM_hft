//! Pre-trade gate (§5.7). Every order passes here before a connector sees it; a refusal is
//! final for that order. Reduce-only orders cannot add risk, so they skip the size, inventory,
//! leverage and halt checks (flattening must work exactly when everything else is refused).

use mm_core::{Instrument, OrderRequest, Side};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateReject {
    Policy(&'static str),
    BelowMinSize,
    MaxOrderNotional,
    PairInventory,
    NetAltDelta,
    Leverage,
    DeskHalted,
    PairDisabled,
    VenuePaused,
    ClockOffset,
    NoPrice,
}

impl GateReject {
    pub const fn as_str(self) -> &'static str {
        match self {
            GateReject::Policy(p) => p,
            GateReject::BelowMinSize => "below instrument minimum size",
            GateReject::MaxOrderNotional => "order notional above max_order_frac × capital",
            GateReject::PairInventory => "would exceed pair inventory limit",
            GateReject::NetAltDelta => "would exceed portfolio net alt delta cap",
            GateReject::Leverage => "would exceed max account leverage",
            GateReject::DeskHalted => "desk halted: only reduce-only orders allowed",
            GateReject::PairDisabled => "pair disabled: only reduce-only orders allowed",
            GateReject::VenuePaused => "venue paused",
            GateReject::ClockOffset => "clock offset above max_clock_offset_ms",
            GateReject::NoPrice => "no mark price for notional checks",
        }
    }
}

/// Configured limits, resolved to USD.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GateLimits {
    pub max_order_usd: f64,
    pub max_leverage: f64,
    pub net_alt_delta_usd: f64,
    pub max_clock_offset_ms: f64,
}

/// Live state for one order's check.
#[derive(Clone, Copy, Debug, Default)]
pub struct GateCtx {
    /// Mark used for notional (order price when it has one).
    pub mark_px: f64,
    /// Signed position in base units.
    pub position_base: f64,
    /// Open (resting + in-flight) base on the same side, excluding this order.
    pub open_same_side_base: f64,
    pub pair_limit_usd: f64,
    pub equity_usd: f64,
    /// Gross notional of all positions plus open adding orders, USD.
    pub gross_usd: f64,
    /// Current portfolio net alt delta (USD) and this pair's beta; `is_alt` false for the hedge
    /// instrument.
    pub net_alt_delta_usd: f64,
    pub beta: f64,
    pub is_alt: bool,
    pub clock_offset_ms: f64,
    pub desk_halted: bool,
    pub pair_disabled: bool,
    pub venue_paused: bool,
}

pub fn check_order(
    req: &OrderRequest,
    inst: &Instrument,
    lim: &GateLimits,
    ctx: &GateCtx,
) -> Result<(), GateReject> {
    if let Some(p) = req.policy_violation() {
        return Err(GateReject::Policy(p));
    }
    if ctx.clock_offset_ms.abs() > lim.max_clock_offset_ms {
        return Err(GateReject::ClockOffset);
    }
    if ctx.venue_paused {
        return Err(GateReject::VenuePaused);
    }
    if req.qty < inst.min_size {
        return Err(GateReject::BelowMinSize);
    }
    let px = req.px.map(|p| inst.px_f64(p)).unwrap_or(ctx.mark_px);
    if !(px > 0.0 && px.is_finite()) {
        return Err(GateReject::NoPrice);
    }
    let base = req.qty.0 as f64 * inst.base_per_lot_f64();
    let notional = base * px;
    if req.reduce_only {
        return Ok(());
    }
    if ctx.desk_halted {
        return Err(GateReject::DeskHalted);
    }
    if ctx.pair_disabled {
        return Err(GateReject::PairDisabled);
    }
    if notional > lim.max_order_usd {
        return Err(GateReject::MaxOrderNotional);
    }
    let signed = req.side.sign() as f64;
    let adds = ctx.position_base * signed >= 0.0;
    let worst_after = ctx.position_base + signed * (ctx.open_same_side_base + base);
    if adds && worst_after.abs() * px > ctx.pair_limit_usd {
        return Err(GateReject::PairInventory);
    }
    if ctx.is_alt {
        let delta_after = ctx.net_alt_delta_usd + signed * ctx.beta * notional;
        if delta_after.abs() > lim.net_alt_delta_usd
            && delta_after.abs() > ctx.net_alt_delta_usd.abs()
        {
            return Err(GateReject::NetAltDelta);
        }
    }
    if adds
        && ctx.equity_usd > 0.0
        && (ctx.gross_usd + notional) / ctx.equity_usd > lim.max_leverage
    {
        return Err(GateReject::Leverage);
    }
    Ok(())
}

/// Which quoting sides the portfolio cap leaves open for an alt with this beta.
pub fn sides_allowed_by_delta(net_alt_delta_usd: f64, cap_usd: f64) -> (bool, bool) {
    // Above the cap long → no more bids anywhere; above the cap short → no more asks.
    (net_alt_delta_usd < cap_usd, net_alt_delta_usd > -cap_usd)
}

/// Sign helper for reporting.
pub fn adding_side(position_base: f64) -> Option<Side> {
    if position_base > 0.0 {
        Some(Side::Buy)
    } else if position_base < 0.0 {
        Some(Side::Sell)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{
        ClOrdId, Dec, Grid, InstrumentId, InstrumentKind, InstrumentState, OrdType, OrderReason,
        Px, Qty, Symbol, Venue,
    };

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
            contract_base: Dec::new(10, 0),
            state: InstrumentState::Live,
            list_time_ms: 0,
            fee_group: Some(1),
        }
    }

    fn req(side: Side, lots: i64) -> OrderRequest {
        OrderRequest {
            cl_ord_id: ClOrdId::parse("a1").unwrap(),
            inst: inst().id,
            side,
            ord_type: OrdType::PostOnly,
            px: Some(Px(10_000)), // 1.0
            qty: Qty(lots),
            reduce_only: false,
            reason: OrderReason::Quote,
        }
    }

    fn lim() -> GateLimits {
        GateLimits {
            max_order_usd: 250.0,
            max_leverage: 3.0,
            net_alt_delta_usd: 7500.0,
            max_clock_offset_ms: 1000.0,
        }
    }

    fn ctx() -> GateCtx {
        GateCtx {
            mark_px: 1.0,
            pair_limit_usd: 5000.0,
            equity_usd: 50_000.0,
            beta: 1.0,
            is_alt: true,
            ..Default::default()
        }
    }

    #[test]
    fn gate_rules() {
        let i = inst();
        assert_eq!(check_order(&req(Side::Buy, 12), &i, &lim(), &ctx()), Ok(()));
        // 30 lots × 10 base × 1.0 = $300 > $250.
        assert_eq!(
            check_order(&req(Side::Buy, 30), &i, &lim(), &ctx()),
            Err(GateReject::MaxOrderNotional)
        );
        let mut c = ctx();
        c.position_base = 4900.0;
        assert_eq!(
            check_order(&req(Side::Buy, 20), &i, &lim(), &c),
            Err(GateReject::PairInventory)
        );
        // Selling reduces: fine.
        assert_eq!(check_order(&req(Side::Sell, 20), &i, &lim(), &c), Ok(()));
        let mut c = ctx();
        c.net_alt_delta_usd = 7400.0;
        assert_eq!(
            check_order(&req(Side::Buy, 20), &i, &lim(), &c),
            Err(GateReject::NetAltDelta)
        );
        assert_eq!(check_order(&req(Side::Sell, 20), &i, &lim(), &c), Ok(()));
        let mut c = ctx();
        c.gross_usd = 149_900.0;
        assert_eq!(
            check_order(&req(Side::Buy, 20), &i, &lim(), &c),
            Err(GateReject::Leverage)
        );
        let mut c = ctx();
        c.desk_halted = true;
        assert_eq!(
            check_order(&req(Side::Buy, 1), &i, &lim(), &c),
            Err(GateReject::DeskHalted)
        );
        let mut r = req(Side::Sell, 500);
        r.reduce_only = true;
        r.ord_type = OrdType::Ioc;
        r.reason = OrderReason::KillSwitchFlatten;
        assert_eq!(check_order(&r, &i, &lim(), &c), Ok(()));
        c.clock_offset_ms = 1500.0;
        assert_eq!(
            check_order(&r, &i, &lim(), &c),
            Err(GateReject::ClockOffset)
        );
        let mut q = req(Side::Buy, 1);
        q.ord_type = OrdType::Ioc;
        assert!(matches!(
            check_order(&q, &i, &lim(), &ctx()),
            Err(GateReject::Policy(_))
        ));
        assert_eq!(sides_allowed_by_delta(8000.0, 7500.0), (false, true));
    }
}
