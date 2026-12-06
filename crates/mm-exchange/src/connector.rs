//! The `Connector` trait for trading venues (OKX, Sim) arrives with the order path in Phase 2:
//! place / cancel / amend (single and batch), cancel-all-after (dead man's switch), open
//! orders, positions, balances, fee rates and key-permission checks.
//!
//! It is deliberately not declared yet: a trait with no implementation invites placeholder
//! code on the order path, and the order path must be built against OKX's current docs and
//! the demo environment in one piece (brief §6 Phase 2b).
