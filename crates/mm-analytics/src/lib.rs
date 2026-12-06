//! Analytics behind everything the monitor shows (§5.6): markouts, fill journal, round trips, P&L
//! attribution and session stats.
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod attribution;
pub mod fill_journal;
pub mod markouts;
pub mod round_trips;
pub mod session_stats;
