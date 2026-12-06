//! Analytics (§5.6): the basis of everything the monitor shows. Live, paper and backtest all
//! produce the same records, so they compare directly.
//!
//! Definitions used everywhere:
//! - **edge** (spread captured) of a fill, bps: `sign × (mid_at_fill − px) / mid_at_fill`;
//!   positive for a maker fill inside the mid.
//! - **markout** at horizon h, bps: `sign × (mid_h / mid_at_fill − 1)`; + = good for us. It is
//!   pure adverse selection, separate from the edge.
//! - **markout ratio** (5 s): markout loss in USD ÷ spread income in USD.

pub mod attribution;
pub mod fill_journal;
pub mod markouts;
pub mod round_trips;
pub mod session_stats;

pub use attribution::Attribution;
pub use fill_journal::{FillRecord, exit_reason_for};
pub use markouts::{MarkoutResult, MarkoutStats, MarkoutTracker, N_HORIZONS};
pub use round_trips::{RoundTrip, RoundTripBuilder};
pub use session_stats::{PnlPoint, SessionStats};
