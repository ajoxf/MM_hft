//! `Sim` paper exchange (Phase 2a): consumes real live public data and fills our resting orders
//! with the backtester's queue-position model; also a fully synthetic mode (random-walk mid,
//! Poisson taker flow, configurable informed-trader fraction) so the whole stack and the
//! monitor can run with no network.
