//! What the engine asks a trading connector to do ([`OrderAction`]) and what comes back
//! ([`ExecEvent`]). The OKX connector, the paper exchange and the backtester all speak these
//! types, so the engine cannot tell them apart.

use crate::clock::Nanos;
use crate::instrument::InstrumentId;
use crate::num::{Px, Qty};
use crate::order::{ClOrdId, Fill, OrderRequest};
use serde::{Deserialize, Serialize};

/// One instruction to a trading connector.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum OrderAction {
    Place(OrderRequest),
    Cancel {
        inst: InstrumentId,
        cl_ord_id: ClOrdId,
    },
    /// Change price and/or size. Size-only decreases keep queue priority on OKX.
    Amend {
        inst: InstrumentId,
        cl_ord_id: ClOrdId,
        new_px: Option<Px>,
        new_qty: Option<Qty>,
    },
    /// Cancel every open order, on one instrument or (None) on the whole account.
    CancelAll {
        inst: Option<InstrumentId>,
    },
}

impl OrderAction {
    /// Cancels go out before anything else (brief §2A.1): a stale quote is the main risk.
    pub const fn priority(&self) -> u8 {
        match self {
            OrderAction::CancelAll { .. } => 0,
            OrderAction::Cancel { .. } => 1,
            OrderAction::Amend { .. } => 2,
            OrderAction::Place(_) => 3,
        }
    }

    pub const fn is_cancel(&self) -> bool {
        matches!(
            self,
            OrderAction::Cancel { .. } | OrderAction::CancelAll { .. }
        )
    }
}

/// Why the venue (or the connector) refused an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// A post-only order would have crossed. Expected in normal quoting, not an error.
    PostOnlyCross,
    RateLimited,
    InsufficientMargin,
    /// Bad size / price / instrument state: a bug on our side.
    InvalidOrder,
    /// Connector could not send (socket down, timeout).
    NotSent,
    Other,
}

impl RejectReason {
    /// Counts toward the "order error rate" kill switch (§5.8 excludes post-only rejects).
    pub const fn is_error(self) -> bool {
        !matches!(self, RejectReason::PostOnlyCross)
    }
}

/// Execution report from a trading connector.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExecEvent {
    Accepted {
        cl_ord_id: ClOrdId,
        exch_order_id: u64,
        ts: Nanos,
    },
    Rejected {
        cl_ord_id: ClOrdId,
        reason: RejectReason,
        /// Venue error code when there is one (OKX `sCode`), else 0.
        code: u32,
        ts: Nanos,
    },
    /// A fill. `leaves` is the size still open afterwards.
    Filled {
        fill: Fill,
        leaves: Qty,
    },
    Cancelled {
        cl_ord_id: ClOrdId,
        ts: Nanos,
    },
    Amended {
        cl_ord_id: ClOrdId,
        px: Px,
        qty: Qty,
        ts: Nanos,
    },
    /// The order was already gone (filled or cancelled) or the change was refused.
    AmendRejected {
        cl_ord_id: ClOrdId,
        code: u32,
        ts: Nanos,
    },
    CancelRejected {
        cl_ord_id: ClOrdId,
        code: u32,
        ts: Nanos,
    },
}

impl ExecEvent {
    pub fn cl_ord_id(&self) -> ClOrdId {
        match self {
            ExecEvent::Accepted { cl_ord_id, .. }
            | ExecEvent::Rejected { cl_ord_id, .. }
            | ExecEvent::Cancelled { cl_ord_id, .. }
            | ExecEvent::Amended { cl_ord_id, .. }
            | ExecEvent::AmendRejected { cl_ord_id, .. }
            | ExecEvent::CancelRejected { cl_ord_id, .. } => *cl_ord_id,
            ExecEvent::Filled { fill, .. } => fill.cl_ord_id,
        }
    }
}

/// Exchange-side view used by start-up and periodic reconciliation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountState {
    /// Open orders on the venue: (instrument, client id, side sign, price, leaves).
    pub open_orders: Vec<(InstrumentId, ClOrdId)>,
    /// Signed positions in lots of each instrument.
    pub positions: Vec<(InstrumentId, Qty)>,
    pub equity_usd: f64,
    pub available_usd: f64,
}
