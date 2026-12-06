//! Venue connectors. Connectors authenticate, stream, parse and normalise venue messages into
//! `mm-core` events; they never contain strategy logic (brief §5.1).
//!
//! * [`okx`]: the trading venue. Public data (books, trades, instruments, server time) and the
//!   trading connector (signed REST, order-entry and private WebSockets, REST kill path); see
//!   docs/10_OKX_TRADING.md.
//! * [`reference`]: Binance and Bybit **public** data only, used as a fair-value reference.
//!   No accounts, no keys, no order code exists for these venues by design.
//! * [`sim`]: the paper exchange (Phase 2).
//!
//! All connectors talk to consumers only through bounded `tokio::sync::mpsc` channels.

pub mod connector;
pub mod error;
pub mod http;
pub mod okx;
pub mod reference;
pub mod sim;
pub mod ws;

pub use error::ExchangeError;
