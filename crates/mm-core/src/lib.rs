//! Core types shared by every crate in the desk.
//!
//! This crate holds data types and pure conversions only: no I/O, no async, no strategy logic.
//! Prices and sizes on the order path are integer fixed-point ([`Px`] ticks, [`Qty`] lots) so
//! that rounding is explicit and direction-aware; `f64` is reserved for model maths.

pub mod clock;
pub mod config;
pub mod events;
pub mod exec;
pub mod instrument;
pub mod num;
pub mod order;
pub mod symbol;
pub mod venue;

pub use clock::{Clock, ManualClock, Nanos, SystemClock};
pub use events::{
    BookUpdate, BookUpdateKind, FeedState, FeedStatus, MarketEvent, RefQuote, RefTrade, TradePrint,
};
pub use exec::{AccountState, ExecEvent, OrderAction, RejectReason};
pub use instrument::{Instrument, InstrumentId, InstrumentKind, InstrumentState};
pub use num::{Dec, Grid, NumError, Px, Qty, Rounding};
pub use order::{
    ClOrdId, Fill, Liquidity, OrdType, OrderReason, OrderRequest, OrderState, Side, TerminalState,
};
pub use symbol::{Symbol, SymbolError};
pub use venue::Venue;
