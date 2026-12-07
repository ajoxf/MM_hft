//! Inputs, outputs and the monitor snapshot of the desk.

use mm_analytics::{Attribution, FillRecord, PnlPoint, RoundTrip};
use mm_oms::LatencySummary;
use mm_risk::{RiskEvent, Severity, StressReport};
use serde::Serialize;

/// Operator commands (dashboard, Telegram, order tests).
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Pull all, flatten inventory, stop. Needs `Resume`.
    Kill,
    /// Cancel every order; quoting continues on the next cycle unless switched off.
    CancelAll,
    /// Flatten every position (quoting off until resume).
    FlattenAll,
    FlattenPair(String),
    SetQuoting(bool),
    PausePair(String),
    ResumePair(String),
    /// Leave Halted/Flatten. Refused while the loss budget is breached.
    Resume,
}

/// Records for the journal writer (SQLite). Order intents are written by the engine itself,
/// synchronously, before each action is sent.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalEntry {
    Fill(FillRecord),
    Markout {
        fill_id: u64,
        horizon: usize,
        bps: f64,
    },
    RoundTrip(RoundTrip),
    Risk(RiskEvent),
}

#[derive(Clone, Debug, Serialize)]
pub struct LogLine {
    pub ts_ms: i64,
    pub severity: Severity,
    pub source: String,
    pub message: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AccountView {
    pub capital: f64,
    pub equity: f64,
    pub peak_equity: f64,
    pub day_pnl: f64,
    pub realized: f64,
    pub unrealized: f64,
    pub fees: f64,
    pub funding: f64,
    pub volume_usd: f64,
    pub drawdown: f64,
    pub drawdown_frac: f64,
    pub loss_budget_left: f64,
    pub gross_inventory: f64,
    pub net_delta: f64,
    pub leverage: f64,
    pub fill_ratio: f64,
    pub maker_share: f64,
    pub markout_ratio: f64,
    pub spread_income: f64,
    pub fills: u64,
    pub orders_sent: u64,
    pub open_orders: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct LimitRow {
    pub name: &'static str,
    pub value: f64,
    pub limit: f64,
    pub util: f64,
    pub status: &'static str,
    pub unit: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct RegisterRow {
    pub risk: &'static str,
    pub control: &'static str,
    pub metric: String,
    pub status: &'static str,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PairRow {
    pub inst: String,
    pub regime: &'static str,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub fair_value: Option<f64>,
    pub lead: Option<&'static str>,
    pub our_bid: Option<f64>,
    pub bid_qty: f64,
    pub our_ask: Option<f64>,
    pub ask_qty: f64,
    pub spread_bps: Option<f64>,
    pub half_spread_bps: f64,
    pub sigma_bps: f64,
    pub toxicity_bps: f64,
    pub position_base: f64,
    pub position_usd: f64,
    pub inv_pct: f64,
    pub markout5_bps: Option<f64>,
    pub fills: u64,
    pub pnl_day: f64,
    pub pnl_net: f64,
    pub state: &'static str,
    pub note: String,
    pub lag_ms: Option<f64>,
    pub tick_decimals: u32,
    pub hedge: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LadderRow {
    pub px: f64,
    pub bid_qty: Option<f64>,
    pub ask_qty: Option<f64>,
    pub our_bid: Option<f64>,
    pub our_ask: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Ladder {
    pub inst: String,
    pub rows: Vec<LadderRow>,
    pub note: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LatencyView {
    pub ack_last_min: LatencySummary,
    pub ack_cur_min: LatencySummary,
    pub cancel_last_min: LatencySummary,
    pub ack_total: LatencySummary,
    pub decision_p99_us: u64,
    pub orders_per_s: f64,
    pub clock_offset_ms: f64,
    pub trading_link_up: bool,
    pub last_reconcile_ms: i64,
    pub reconcile_clean: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MarkoutView {
    pub horizons_ms: Vec<i64>,
    pub buy_avg: Vec<Option<f64>>,
    pub sell_avg: Vec<Option<f64>>,
    pub all_avg: Vec<Option<f64>>,
    pub hist5s: Vec<u64>,
    pub hist_edges: Vec<f64>,
    pub avg_edge_bps: f64,
}

/// Early-warning activity (all zero when the feature is off).
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct EarlyWarningView {
    pub enabled: bool,
    /// Leader (BTC/ETH) fast moves that pulled one side of every pair.
    pub leader_alerts: u64,
    /// One-sided trade bursts that pulled one side of a pair.
    pub burst_alerts: u64,
    /// Pairs with a side pulled by the early warning right now.
    pub pairs_pulled_now: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DeskSnapshot {
    pub ts_ms: i64,
    pub mode: String,
    pub source: String,
    pub desk_state: &'static str,
    pub desk_reason: String,
    pub quoting_on: bool,
    pub account: AccountView,
    pub limits: Vec<LimitRow>,
    pub register: Vec<RegisterRow>,
    pub stress: StressReport,
    pub pairs: Vec<PairRow>,
    pub ladders: Vec<Ladder>,
    pub executions: Vec<FillRecord>,
    pub pnl_series: Vec<PnlPoint>,
    pub events: Vec<LogLine>,
    pub latency: LatencyView,
    pub markouts: MarkoutView,
    pub attribution: Attribution,
    pub round_trips: Vec<RoundTrip>,
    pub avg_hold_ms: f64,
    pub post_only_rejects: u64,
    pub other_rejects: u64,
    pub early_warning: EarlyWarningView,
}
