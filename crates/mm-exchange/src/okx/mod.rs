//! OKX connector.
//!
//! * Public data: REST (instruments, tickers, server time) and the public WebSocket (books +
//!   trades) with sequence handling and resync.
//! * Trading (Phase 2, demo first): `auth` (signing, credentials from the environment),
//!   `rest_private` (signed REST: key check, balances, positions, open orders, fees,
//!   cancel-all-after, batch cancel), `ws_trade` (order-entry sessions), `ws_private`
//!   (orders/positions/account feed) and the `trading` facade the engine wires to.
//!   See docs/10_OKX_TRADING.md.

pub mod auth;
pub mod convert;
pub mod errors;
pub mod instruments;
pub mod parse;
pub mod rest;
pub mod rest_private;
pub mod trading;
pub mod ws_private;
pub mod ws_public;
pub mod ws_trade;

pub use auth::{AuthError, Credentials};
pub use convert::InstTable;
pub use errors::OkxCode;
pub use rest::OkxRest;
pub use rest_private::{
    AccountConfig, Balance, CancelReport, CancelTarget, FeeRates, OkxPrivateRest, PendingOrder,
    Positions,
};
pub use trading::{
    CaaStatus, KillHandle, OkxTrading, OkxTradingCfg, SendError, SendFailure, TradeHandle,
    spawn_cancel_all_after_refresher,
};
pub use ws_private::{OkxPrivateProto, PrivateFeedCfg, PrivateHealth, PrivateSnapshot};
pub use ws_public::{OkxPublicCmd, OkxPublicProto};
pub use ws_trade::{OkxTradeProto, TradeCmd, TradeHealth, TradeSessionCfg};
