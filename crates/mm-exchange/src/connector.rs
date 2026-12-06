//! Trading connectors.
//!
//! The OKX trading connector is [`crate::okx::trading`]: the engine sends
//! [`mm_core::OrderAction`] batches through [`crate::okx::TradeHandle::send`] and receives
//! [`mm_core::ExecEvent`]s on one bounded channel; [`crate::okx::KillHandle`] cancels
//! everything over REST independently of the sockets; [`crate::okx::OkxPrivateRest`] provides
//! reconciliation (`account_state`), key-permission checks, balances, positions, fee rates and
//! cancel-all-after. See docs/10_OKX_TRADING.md.
//!
//! A shared `Connector` trait (OKX + the paper exchange) is still deliberately not declared:
//! the paper exchange does not exist yet, and a trait with a single implementation would only
//! freeze OKX's shape. When `sim` lands it should mirror the facade's surface:
//! `send(Vec<OrderAction>)`, an `ExecEvent` receiver, a cancel-all path and `account_state()`.
