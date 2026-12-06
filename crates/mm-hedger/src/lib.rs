//! Hedger (§5.5), cheapest to most expensive:
//! 1. **Skew** (free): the quoter already leans prices against inventory.
//! 2. **Passive**: inventory above `passive_at_frac` of the limit → post-only, reduce-only order
//!    at the touch on the reducing side.
//! 3. **Aggressive**: above `aggressive_at_frac`, older than `max_inventory_age_secs`, or the
//!    pair is in the Extreme regime → IOC reduce-only across the spread (taker fee accepted).
//!
//! The pilot trades USDT perps only, so a pair's own perp is its most liquid hedge venue; the
//! portfolio-level net alt delta is hedged on the configured BTC perp ([`portfolio_hedge`]).

pub mod ladder;

pub use ladder::{HedgeDecision, HedgeInputs, decide, portfolio_hedge};
