//! Order management: order state machine, working orders per pair/side/level, token-bucket rate
//! limiters keyed exactly as the venue counts, and ack-latency statistics (§5.4, §3.3).
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod latency;
pub mod order_state;
pub mod rate_limit;
pub mod working_orders;
