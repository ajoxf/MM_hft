//! Round trips: fills grouped per pair from first fill (position leaves flat) back to flat.
//! A fill that flips the position closes the trip with its closing part and opens a new trip
//! with the remainder.

use crate::fill_journal::exit_reason_for;
use mm_core::{Nanos, OrderReason, Side};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoundTrip {
    pub opened_ns: i64,
    pub closed_ns: i64,
    pub inst: String,
    /// Side of the opening fill.
    pub side: Side,
    /// Total base opened.
    pub qty_base: f64,
    pub entry_vwap: f64,
    pub exit_vwap: f64,
    pub hold_ms: f64,
    pub gross: f64,
    pub fees: f64,
    pub net: f64,
    pub net_bps: f64,
    pub exit_reason: String,
    pub fills: u32,
}

#[derive(Clone, Debug, Default)]
struct Open {
    side_sign: f64,
    opened: Nanos,
    pos: f64,
    entry_q: f64,
    entry_v: f64,
    exit_q: f64,
    exit_v: f64,
    fees: f64,
    fills: u32,
}

/// Per-pair FIFO-equivalent round-trip builder (VWAP based: same totals as FIFO matching).
#[derive(Clone, Debug, Default)]
pub struct RoundTripBuilder {
    open: Option<Open>,
}

impl RoundTripBuilder {
    // One call per fill on the hot path; a parameter struct would only add a copy.
    #[allow(clippy::too_many_arguments)]
    pub fn on_fill(
        &mut self,
        inst: &str,
        side: Side,
        px: f64,
        qty: f64,
        fee: f64,
        reason: OrderReason,
        ts: Nanos,
    ) -> Option<RoundTrip> {
        let s = side.sign() as f64;
        let Some(o) = self.open.as_mut() else {
            self.open = Some(Open {
                side_sign: s,
                opened: ts,
                pos: s * qty,
                entry_q: qty,
                entry_v: px * qty,
                fees: fee,
                fills: 1,
                ..Default::default()
            });
            return None;
        };
        o.fills += 1;
        if s == o.side_sign {
            o.pos += s * qty;
            o.entry_q += qty;
            o.entry_v += px * qty;
            o.fees += fee;
            return None;
        }
        let close = qty.min(o.pos.abs());
        let frac = if qty > 0.0 { close / qty } else { 1.0 };
        o.exit_q += close;
        o.exit_v += px * close;
        o.fees += fee * frac;
        o.pos += s * close;
        if o.pos.abs() > 1e-12 {
            return None;
        }
        let o = self.open.take()?;
        let entry = o.entry_v / o.entry_q.max(1e-18);
        let exit = o.exit_v / o.exit_q.max(1e-18);
        let gross = o.side_sign * (exit - entry) * o.entry_q;
        let net = gross - o.fees;
        let rt = RoundTrip {
            opened_ns: o.opened.0,
            closed_ns: ts.0,
            inst: inst.to_owned(),
            side: if o.side_sign > 0.0 {
                Side::Buy
            } else {
                Side::Sell
            },
            qty_base: o.entry_q,
            entry_vwap: entry,
            exit_vwap: exit,
            hold_ms: (ts.0 - o.opened.0) as f64 / 1e6,
            gross,
            fees: o.fees,
            net,
            net_bps: if o.entry_v > 0.0 {
                net / o.entry_v * 1e4
            } else {
                0.0
            },
            exit_reason: exit_reason_for(reason).to_owned(),
            fills: o.fills,
        };
        let rest = qty - close;
        if rest > 1e-12 {
            self.open = Some(Open {
                side_sign: s,
                opened: ts,
                pos: s * rest,
                entry_q: rest,
                entry_v: px * rest,
                fees: fee * (1.0 - frac),
                fills: 1,
                ..Default::default()
            });
        }
        Some(rt)
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips() {
        let mut b = RoundTripBuilder::default();
        let q = OrderReason::Quote;
        assert!(
            b.on_fill("X", Side::Buy, 1.0, 100.0, 0.1, q, Nanos(0))
                .is_none()
        );
        assert!(
            b.on_fill("X", Side::Buy, 1.2, 100.0, 0.1, q, Nanos(1))
                .is_none()
        );
        assert!(
            b.on_fill("X", Side::Sell, 1.3, 50.0, 0.1, q, Nanos(2))
                .is_none()
        );
        // Closes 150 and flips 50 short.
        let rt = b
            .on_fill(
                "X",
                Side::Sell,
                1.4,
                200.0,
                0.4,
                OrderReason::AggressiveHedge,
                Nanos::from_millis(3000),
            )
            .unwrap();
        assert!((rt.entry_vwap - 1.1).abs() < 1e-12);
        assert!((rt.exit_vwap - (1.3 * 50.0 + 1.4 * 150.0) / 200.0).abs() < 1e-12);
        assert!((rt.gross - (1.375 - 1.1) * 200.0).abs() < 1e-9);
        assert!((rt.fees - 0.6).abs() < 1e-12);
        assert_eq!(rt.exit_reason, "AGGRESSIVE_HEDGE");
        assert_eq!(rt.hold_ms, 3000.0);
        assert!(b.is_open());
        let rt = b
            .on_fill("X", Side::Buy, 1.3, 50.0, 0.0, q, Nanos::from_millis(4000))
            .unwrap();
        assert_eq!(rt.side, Side::Sell);
        assert!((rt.gross - 5.0).abs() < 1e-9 && (rt.fees - 0.1).abs() < 1e-12);
        assert!(!b.is_open());
    }
}
