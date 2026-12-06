//! Quoting model: fair value, volatility, lead-lag, regime detection, Avellaneda–Stoikov quoter and
//! the requote rule (brief §1.3). Pure computation; no I/O, so the live engine, the paper
//! exchange and the backtester run identical code.
//!
//! Units: model maths is `f64` in price units or basis points; only the quoter's output is
//! snapped onto the instrument grid (bids down, asks up, sizes down).

pub mod differ;
pub mod ewma;
pub mod fair_value;
pub mod lead_lag;
pub mod quoter;
pub mod regime;
pub mod volatility;

pub use differ::{DiffOp, WorkingQuote, diff_side, px_threshold_ticks};
pub use fair_value::{FairValue, FvOutput, RefSource};
pub use quoter::{MAX_LEVELS, QuoteInputs, QuoteLevel, QuoteParams, QuoteSet, compute_quotes};
pub use regime::{Regime, RegimeInputs, RegimeTracker};
pub use volatility::Volatility;
