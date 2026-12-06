//! One order's record and the state machine (§5.4):
//! `PendingNew → Live → (PartiallyFilled) → PendingCancel/PendingAmend → Done(...)`.

use mm_core::{ClOrdId, Nanos, OrderRequest, OrderState, Px, Qty, Side, TerminalState};
use mm_strategy::MAX_LEVELS;

/// Slot index used for a pair's hedge order (after the quote levels).
pub const HEDGE_LEVEL: u8 = MAX_LEVELS as u8;

/// Where an order lives in the working-order map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub pair: u16,
    pub side: Side,
    pub level: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct OrderRec {
    pub req: OrderRequest,
    pub state: OrderState,
    /// Current price on the venue (changes on amend).
    pub px: Option<Px>,
    pub orig_qty: Qty,
    pub filled: Qty,
    pub leaves: Qty,
    pub exch_id: u64,
    pub slot: Option<Slot>,
    pub sent_ts: Nanos,
    pub ack_ts: Option<Nanos>,
    pub cancel_sent_ts: Option<Nanos>,
    pub amend_sent_ts: Option<Nanos>,
    /// State to return to if an amend or cancel is refused.
    pub prev_state: OrderState,
}

impl OrderRec {
    pub fn new(req: OrderRequest, slot: Option<Slot>, now: Nanos) -> OrderRec {
        OrderRec {
            req,
            state: OrderState::PendingNew,
            px: req.px,
            orig_qty: req.qty,
            filled: Qty(0),
            leaves: req.qty,
            exch_id: 0,
            slot,
            sent_ts: now,
            ack_ts: None,
            cancel_sent_ts: None,
            amend_sent_ts: None,
            prev_state: OrderState::PendingNew,
        }
    }

    pub fn cl_ord_id(&self) -> ClOrdId {
        self.req.cl_ord_id
    }

    pub fn is_pending(&self) -> bool {
        matches!(
            self.state,
            OrderState::PendingNew | OrderState::PendingCancel | OrderState::PendingAmend
        )
    }

    pub fn is_done(&self) -> bool {
        self.state.is_done()
    }

    pub fn finish(&mut self, t: TerminalState) {
        self.state = OrderState::Done(t);
    }

    /// Apply a fill quantity; returns true when the order is now fully filled.
    pub fn apply_fill(&mut self, qty: Qty, leaves: Qty) -> bool {
        self.filled += qty;
        self.leaves = if leaves.0 >= 0 {
            leaves
        } else {
            Qty((self.orig_qty.0 - self.filled.0).max(0))
        };
        if self.leaves.0 <= 0 {
            self.finish(TerminalState::Filled);
            true
        } else {
            if matches!(self.state, OrderState::Live | OrderState::PendingNew) {
                self.state = OrderState::PartiallyFilled;
            }
            false
        }
    }
}
