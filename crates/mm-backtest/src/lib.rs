//! Backtester: replays recorded L2 data through the same mm-strategy, mm-oms and mm-risk code as
//! live (§5.9). Never a re-implementation.
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod latency_model;
pub mod queue_model;
pub mod replay;
