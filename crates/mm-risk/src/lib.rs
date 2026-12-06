//! Risk: positions and P&L, the pre-trade gate every order passes (§5.7), automatic kill-switch
//! state (§5.8), the portfolio net-alt-delta cap with its crash stress test, and position
//! reconciliation. Pure state machines; the engine feeds them and acts on what they return.

pub mod gate;
pub mod kill_switch;
pub mod pnl;
pub mod portfolio;
pub mod positions;
pub mod reconcile;

pub use gate::{GateCtx, GateLimits, GateReject, check_order, sides_allowed_by_delta};
pub use kill_switch::{DeskState, ErrorRateWindow, RiskEvent, Severity};
pub use pnl::{DailyCheck, PnlBook};
pub use portfolio::{Exposure, StressReport, net_alt_delta, stress_test};
pub use positions::Position;
pub use reconcile::position_mismatch;
