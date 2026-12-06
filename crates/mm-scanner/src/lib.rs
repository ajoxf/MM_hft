//! Pair scanner: the most important strategy component (§5.2). Scores every listed pair once a
//! minute on net edge and decides where we can win.
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod listings;
pub mod score;
pub mod universe;
