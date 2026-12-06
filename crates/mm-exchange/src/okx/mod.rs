//! OKX connector.
//!
//! Implemented now (Phase 0/1): public REST (instruments, tickers, server time) and the public
//! WebSocket (books + trades) with sequence handling and resync. Phase 2 adds `auth`,
//! `ws_private` and `ws_trade` against the demo environment first.

pub mod auth;
pub mod errors;
pub mod instruments;
pub mod parse;
pub mod rest;
pub mod ws_private;
pub mod ws_public;
pub mod ws_trade;

pub use errors::OkxCode;
pub use rest::OkxRest;
pub use ws_public::{OkxPublicCmd, OkxPublicProto};
