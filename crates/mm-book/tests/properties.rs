//! Property tests: random snapshot/delta streams must never leave a live book crossed,
//! unsorted, or holding a non-positive level; and on non-crossing streams the book must
//! match a simple reference model exactly.

// Test-only helpers panic on bad fixtures by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use mm_book::{BookError, BookSide, OrderBook, SeqRule};
use mm_core::{InstrumentId, Nanos, Px, Qty, Symbol, Venue};
use proptest::prelude::*;
use std::collections::BTreeMap;

fn inst() -> InstrumentId {
    InstrumentId::new(Venue::Okx, Symbol::new("TEST-USDT-SWAP").unwrap())
}

#[derive(Debug, Clone)]
enum Op {
    Snapshot(Vec<(i64, i64)>, Vec<(i64, i64)>),
    /// (chain correctly?, bid changes, ask changes)
    Delta(bool, Vec<(i64, i64)>, Vec<(i64, i64)>),
}

fn levels(px: std::ops::Range<i64>) -> impl Strategy<Value = Vec<(i64, i64)>> {
    // Sizes include 0 (delete) and occasionally negative (malformed).
    prop::collection::vec(
        (
            px,
            prop_oneof![8 => 0i64..50, 1 => Just(0i64), 1 => -3i64..0],
        ),
        0..12,
    )
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        1 => (levels(1..200), levels(1..200)).prop_map(|(b, a)| Op::Snapshot(b, a)),
        6 => (prop::bool::weighted(0.9), levels(1..200), levels(1..200))
            .prop_map(|(c, b, a)| Op::Delta(c, b, a)),
    ]
}

fn conv(v: &[(i64, i64)]) -> Vec<(Px, Qty)> {
    v.iter().map(|&(p, q)| (Px(p), Qty(q))).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn random_streams_never_corrupt_a_live_book(
        ops in prop::collection::vec(op(), 1..60),
        cap in 1usize..40,
    ) {
        let mut book = OrderBook::with_capacity(inst(), SeqRule::PrevEquals, cap);
        let mut seq = 0i64;
        for op in ops {
            let res = match op {
                Op::Snapshot(b, a) => {
                    seq += 1;
                    book.apply_snapshot(&conv(&b), &conv(&a), seq, Nanos(0), Nanos(0))
                }
                Op::Delta(chain, b, a) => {
                    let prev = if chain { book.seq() } else { book.seq() - 1 };
                    seq += 1;
                    book.apply_delta(Some(prev), seq, &conv(&b), &conv(&a), Nanos(0), Nanos(0))
                }
            };
            prop_assert!(book.check_invariants().is_ok(), "{:?}", book.check_invariants());
            if let Err(e) = res
                && e.is_fatal()
                && e != BookError::NotLive
            {
                prop_assert!(!book.is_live(), "fatal error {e} left the book live");
            }
            if book.is_live() {
                if let (Some(b), Some(a)) = (book.best_bid(), book.best_ask()) {
                    prop_assert!(b.px < a.px);
                    prop_assert!(book.spread_bps().unwrap() > 0.0);
                    let m = book.microprice_ticks().unwrap();
                    prop_assert!(m >= b.px.0 as f64 && m <= a.px.0 as f64);
                }
            } else {
                prop_assert!(book.best_bid().is_none() && book.best_ask().is_none());
            }
        }
    }

    #[test]
    fn matches_reference_model_when_not_crossing(
        snap_b in prop::collection::vec((1i64..100, 1i64..50), 0..20),
        snap_a in prop::collection::vec((101i64..200, 1i64..50), 0..20),
        deltas in prop::collection::vec(
            (prop::collection::vec((1i64..100, 0i64..50), 0..8),
             prop::collection::vec((101i64..200, 0i64..50), 0..8)),
            0..40),
    ) {
        let mut book = OrderBook::with_capacity(inst(), SeqRule::Consecutive, 1000);
        let mut mb: BTreeMap<i64, i64> = BTreeMap::new();
        let mut ma: BTreeMap<i64, i64> = BTreeMap::new();
        book.apply_snapshot(&conv(&snap_b), &conv(&snap_a), 1, Nanos(0), Nanos(0)).unwrap();
        for &(p, q) in &snap_b { mb.insert(p, q); }
        for &(p, q) in &snap_a { ma.insert(p, q); }
        let mut seq = 1;
        for (db, da) in deltas {
            seq += 1;
            book.apply_delta(None, seq, &conv(&db), &conv(&da), Nanos(0), Nanos(0)).unwrap();
            for (p, q) in db { if q == 0 { mb.remove(&p); } else { mb.insert(p, q); } }
            for (p, q) in da { if q == 0 { ma.remove(&p); } else { ma.insert(p, q); } }
        }
        let got_b: Vec<(i64, i64)> = book.levels(BookSide::Bid).iter().map(|l| (l.px.0, l.qty.0)).collect();
        let got_a: Vec<(i64, i64)> = book.levels(BookSide::Ask).iter().map(|l| (l.px.0, l.qty.0)).collect();
        let want_b: Vec<(i64, i64)> = mb.into_iter().rev().collect();
        let want_a: Vec<(i64, i64)> = ma.into_iter().collect();
        prop_assert_eq!(got_b, want_b);
        prop_assert_eq!(got_a, want_a);
    }

    #[test]
    fn gap_detected_iff_chain_breaks(prev_offset in -3i64..3) {
        let mut book = OrderBook::new(inst(), SeqRule::PrevEquals);
        book.apply_snapshot(&conv(&[(10, 1)]), &conv(&[(11, 1)]), 100, Nanos(0), Nanos(0)).unwrap();
        let r = book.apply_delta(Some(100 + prev_offset), 200, &[], &[], Nanos(0), Nanos(0));
        prop_assert_eq!(r.is_ok(), prev_offset == 0);
        prop_assert_eq!(book.is_live(), prev_offset == 0);
    }
}
