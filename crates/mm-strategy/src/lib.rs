//! Quoting model: fair value, volatility, lead-lag, regime detection, Avellaneda–Stoikov quoter and
//! the requote rule (brief §1.3). Pure computation; no I/O, so the live engine and the backtester
//! run identical code.
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod differ;
pub mod fair_value;
pub mod lead_lag;
pub mod quoter;
pub mod regime;
pub mod volatility;
