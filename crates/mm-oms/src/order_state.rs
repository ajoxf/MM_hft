//! Order state machine: PendingNew → Live → PartiallyFilled → PendingCancel/PendingAmend → Done
//! (§5.4). Illegal transitions are errors, never silently ignored.
