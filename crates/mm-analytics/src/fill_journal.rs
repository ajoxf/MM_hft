//! The fill journal row (the market-making equivalent of a trade journal).

use mm_core::{Liquidity, OrderReason, Side};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FillRecord {
    pub id: u64,
    /// Receive time, ns since epoch.
    pub ts_ns: i64,
    pub exch_ts_ns: i64,
    pub source: String,
    pub venue: String,
    pub inst: String,
    pub side: Side,
    pub px: f64,
    pub qty_base: f64,
    pub notional: f64,
    pub liquidity: Liquidity,
    pub fee: f64,
    pub reason: OrderReason,
    pub mid_at_fill: f64,
    pub fair_value: f64,
    pub edge_bps: f64,
    pub edge_fv_bps: f64,
    pub inv_before: f64,
    pub inv_after: f64,
    pub regime: String,
    pub quote_age_ms: f64,
    pub ack_latency_us: Option<u64>,
    pub cl_ord_id: String,
    /// Markouts (bps) at each configured horizon, filled in as they resolve.
    pub markouts: Vec<Option<f64>>,
}

impl FillRecord {
    pub fn edge_usd(&self) -> f64 {
        self.edge_bps * self.notional / 1e4
    }
}

/// Round-trip exit reason for the fill that closed it (§5.6).
pub fn exit_reason_for(reason: OrderReason) -> &'static str {
    match reason {
        OrderReason::Quote => "OFFSET_FILL",
        OrderReason::PassiveHedge => "PASSIVE_HEDGE",
        OrderReason::AggressiveHedge => "AGGRESSIVE_HEDGE",
        OrderReason::KillSwitchFlatten => "KILL_SWITCH",
        OrderReason::Manual | OrderReason::OrderTest => "MANUAL",
    }
}

/// `sign × (mid − px) / mid` in bps.
pub fn edge_bps(side: Side, px: f64, reference: f64) -> f64 {
    if reference > 0.0 {
        side.sign() as f64 * (reference - px) / reference * 1e4
    } else {
        0.0
    }
}
