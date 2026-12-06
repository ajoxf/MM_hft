//! SQLite (WAL) journals: fills, orders with `pending` write-intent rows persisted before
//! send (guardrail §8.6), round trips, risk events, config history. Arrives in Phase 2.
