//! Order management: order state machine, working orders per pair/side/level, token-bucket rate
//! limiters keyed the way the venue counts, and ack-latency statistics (§5.4, §3.3).
//!
//! The OMS never talks to a venue. The engine asks it to admit an action (rate limit, state
//! checks), sends what it admits, and feeds every execution report back through
//! [`Oms::on_exec`].

pub mod latency;
pub mod order_state;
pub mod rate_limit;
pub mod working_orders;

pub use latency::{LatencyStats, LatencySummary};
pub use order_state::{HEDGE_LEVEL, OrderRec, Slot};
pub use rate_limit::TokenBucket;
pub use working_orders::{ExecOutcome, Oms, OmsReject, ReconcileDiff};
