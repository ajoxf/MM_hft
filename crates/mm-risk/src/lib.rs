//! Risk: pre-trade gate on every order, net inventory per asset across venues, P&L / drawdown /
//! loss-budget tracking, kill switch and reconciliation (§5.7, §5.8).
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod gate;
pub mod kill_switch;
pub mod pnl;
pub mod positions;
pub mod reconcile;
