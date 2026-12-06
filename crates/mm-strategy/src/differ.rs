//! Quote differ: decides which working orders to keep, amend, cancel or place, applying the
//! requote rule (§1.3): replace only when the target price moved more than a fraction of the
//! half-spread, amend only when size changed by more than 25%. Keeps queue priority and saves
//! rate-limit budget (OKX fill-ratio rules).

use crate::quoter::{MAX_LEVELS, QuoteLevel};
use mm_core::{ClOrdId, Px, Qty, Side};

/// One of our resting orders as the OMS sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkingQuote {
    pub cl_ord_id: ClOrdId,
    pub px: Px,
    /// Open (unfilled) size.
    pub leaves: Qty,
    /// Waiting for an ack, cancel or amend: leave it alone until the venue answers.
    pub pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiffOp {
    Place {
        level: usize,
        px: Px,
        qty: Qty,
    },
    Cancel {
        level: usize,
        cl_ord_id: ClOrdId,
    },
    /// Size-only change: keeps queue priority on OKX.
    Amend {
        level: usize,
        cl_ord_id: ClOrdId,
        qty: Qty,
    },
    /// Price change via amend: one request instead of cancel + new (priority is lost either way).
    Reprice {
        level: usize,
        cl_ord_id: ClOrdId,
        px: Px,
        qty: Qty,
    },
}

/// A resting order that has become too aggressive (bid above target, ask below) is a stale
/// quote that faster traders can pick off: it is repriced at the tight threshold. One that has
/// become too passive only costs fill probability, so it waits for this multiple.
pub const SAFE_SIDE_MULT: i64 = 3;

/// Size change that justifies an amend.
pub const SIZE_CHANGE_FRAC: f64 = 0.25;

/// Diff one side. `thresholds[level]` = requote fraction × that level's distance from the
/// reservation price, in ticks (≥ 1). Calls `emit` for each op.
pub fn diff_side(
    working: &[Option<WorkingQuote>; MAX_LEVELS],
    target: &[Option<QuoteLevel>; MAX_LEVELS],
    side: Side,
    thresholds: &[i64; MAX_LEVELS],
    mut emit: impl FnMut(DiffOp),
) {
    for level in 0..MAX_LEVELS {
        let thr = thresholds[level].max(1);
        match (working[level], target[level]) {
            (Some(w), _) if w.pending => {}
            (None, None) => {}
            (None, Some(t)) => emit(DiffOp::Place {
                level,
                px: t.px,
                qty: t.qty,
            }),
            (Some(w), None) => emit(DiffOp::Cancel {
                level,
                cl_ord_id: w.cl_ord_id,
            }),
            (Some(w), Some(t)) => {
                // > 0: our order is more aggressive than the target (dangerous).
                let too_aggressive = side.sign() * (w.px.0 - t.px.0);
                let moved = if too_aggressive > 0 {
                    too_aggressive >= thr
                } else {
                    -too_aggressive >= thr * SAFE_SIDE_MULT
                };
                if moved {
                    emit(DiffOp::Reprice {
                        level,
                        cl_ord_id: w.cl_ord_id,
                        px: t.px,
                        qty: t.qty,
                    });
                } else if w.leaves.0 > 0
                    && ((t.qty.0 - w.leaves.0).abs() as f64 / w.leaves.0 as f64) > SIZE_CHANGE_FRAC
                {
                    emit(DiffOp::Amend {
                        level,
                        cl_ord_id: w.cl_ord_id,
                        qty: t.qty,
                    });
                }
            }
        }
    }
}

/// Requote threshold in ticks for a half-spread (bps) at a price.
pub fn px_threshold_ticks(frac: f64, half_spread_bps: f64, price: f64, tick: f64) -> i64 {
    if !(tick > 0.0 && price > 0.0) {
        return 1;
    }
    let t = frac * half_spread_bps / 1e4 * price / tick;
    if t.is_finite() {
        (t.floor() as i64).max(1)
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> ClOrdId {
        ClOrdId::build("t", 0, 0, n).unwrap()
    }

    fn run(
        w: [Option<WorkingQuote>; MAX_LEVELS],
        t: [Option<QuoteLevel>; MAX_LEVELS],
    ) -> Vec<DiffOp> {
        let mut v = Vec::new();
        diff_side(&w, &t, Side::Buy, &[3; MAX_LEVELS], |op| v.push(op));
        v
    }

    fn wq(n: u32, px: i64, q: i64) -> Option<WorkingQuote> {
        Some(WorkingQuote {
            cl_ord_id: id(n),
            px: Px(px),
            leaves: Qty(q),
            pending: false,
        })
    }

    fn tl(px: i64, q: i64) -> Option<QuoteLevel> {
        Some(QuoteLevel {
            px: Px(px),
            qty: Qty(q),
        })
    }

    #[test]
    fn requote_rule() {
        let none_w: [Option<WorkingQuote>; MAX_LEVELS] = [None; MAX_LEVELS];
        let none: [Option<QuoteLevel>; MAX_LEVELS] = [None; MAX_LEVELS];
        // Small move: keep queue position.
        let mut w = none_w;
        w[0] = wq(1, 100, 10);
        let mut t = none;
        t[0] = tl(102, 11);
        assert!(run(w, t).is_empty());
        // Target 3 ticks lower: our bid is too high (dangerous) → reprice.
        t[0] = tl(97, 10);
        assert!(matches!(run(w, t)[0], DiffOp::Reprice { px: Px(97), .. }));
        // Target 3 ticks higher: we are merely too passive → wait for 9.
        t[0] = tl(103, 10);
        assert!(run(w, t).is_empty());
        t[0] = tl(109, 10);
        assert_eq!(run(w, t).len(), 1);
        // Size −40%: amend.
        t[0] = tl(100, 6);
        assert!(matches!(run(w, t)[0], DiffOp::Amend { qty: Qty(6), .. }));
        // Pending: untouched.
        let mut wp = w;
        if let Some(x) = wp[0].as_mut() {
            x.pending = true;
        }
        assert!(run(wp, none).is_empty());
        // Gone from target: cancel; new level: place.
        let mut t2 = none;
        t2[1] = tl(97, 5);
        let ops = run(w, t2);
        assert!(matches!(ops[0], DiffOp::Cancel { level: 0, .. }));
        assert!(matches!(ops[1], DiffOp::Place { level: 1, .. }));
    }

    #[test]
    fn threshold() {
        // ¼ × 4 bps at price 1.0 with tick 0.0001 = 1 tick.
        assert_eq!(px_threshold_ticks(0.25, 4.0, 1.0, 0.0001), 1);
        assert_eq!(px_threshold_ticks(0.25, 40.0, 1.0, 0.0001), 10);
        assert_eq!(px_threshold_ticks(0.25, 4.0, 1.0, 0.0), 1);
    }
}
