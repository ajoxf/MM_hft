//! L2 order book for one instrument.
//!
//! Applies venue snapshots and deltas with sequence checks, and exposes the quantities the
//! strategy and scanner need: best bid/ask, mid, microprice, imbalance, spread and depth
//! within N bps. Prices are integer ticks ([`Px`]) and sizes integer lots ([`Qty`]); the
//! derived metrics are returned in tick units as `f64`, which is scale-free for ratios (bps).
//!
//! Safety rules (brief §4.1):
//! * A sequence gap, a crossed book or a malformed level drops the whole book to
//!   [`BookStatus::NeedsSnapshot`] and empties it. Accessors on a non-live book return `None`,
//!   so nothing can quote off a book that failed a check.
//! * Invariant on a live book: bids strictly descending, asks strictly ascending, no zero or
//!   negative sizes, best bid < best ask. Property tests drive random delta streams to prove it.
//!
//! Levels live in two pre-allocated `Vec`s kept sorted best-first; updates are a binary search
//! plus an in-place insert/remove. With ≤ 512 levels this beats tree maps on cache behaviour
//! and never allocates after construction.

use mm_core::{BookUpdate, BookUpdateKind, InstrumentId, Nanos, Px, Qty};

/// Default maximum levels kept per side (OKX `books` sends 400).
pub const DEFAULT_DEPTH_CAP: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level {
    pub px: Px,
    pub qty: Qty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookSide {
    Bid,
    Ask,
}

/// How a venue's update ids chain together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqRule {
    /// The update's `prev_seq` must equal our last `seq` (OKX `prevSeqId`, Binance `pu`).
    /// OKX may reset seqId to a smaller value after maintenance; that is legal as long as
    /// `prev_seq` still chains, so we never require monotonicity.
    PrevEquals,
    /// `seq` must be exactly last + 1 (Bybit `u`).
    Consecutive,
    /// `seq` must increase; older messages are dropped as out-of-order (BBO streams).
    Increasing,
    /// No check (synthetic data).
    Unchecked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookStatus {
    NeedsSnapshot,
    Live,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BookError {
    #[error("delta received while the book is waiting for a snapshot")]
    NotLive,
    #[error("sequence gap: book at {have}, update chains from {got:?} (seq {seq})")]
    Gap {
        have: i64,
        got: Option<i64>,
        seq: i64,
    },
    #[error("out-of-order update {seq} ≤ {have}; ignored")]
    OutOfOrder { have: i64, seq: i64 },
    #[error("crossed book: best bid {bid} ≥ best ask {ask}")]
    Crossed { bid: Px, ask: Px },
    #[error("malformed level: px {px} qty {qty}")]
    BadLevel { px: Px, qty: Qty },
}

impl BookError {
    /// Fatal errors have already dropped the book; the caller must request a fresh snapshot.
    pub fn is_fatal(&self) -> bool {
        !matches!(self, BookError::OutOfOrder { .. })
    }
}

/// Counters the recorder and the monitor report per book.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BookStats {
    pub snapshots: u64,
    pub deltas: u64,
    pub gaps: u64,
    pub crossed: u64,
    pub bad_levels: u64,
    pub out_of_order: u64,
    /// Deletes for prices we did not hold (harmless, but a rising count hints at a bug).
    pub unknown_deletes: u64,
    /// Levels dropped because the side was at `depth_cap`.
    pub overflow_drops: u64,
}

#[derive(Clone, Debug)]
pub struct OrderBook {
    inst: InstrumentId,
    rule: SeqRule,
    cap: usize,
    bids: Vec<Level>,
    asks: Vec<Level>,
    seq: i64,
    status: BookStatus,
    last_recv: Nanos,
    last_exch: Nanos,
    stats: BookStats,
}

impl OrderBook {
    pub fn new(inst: InstrumentId, rule: SeqRule) -> OrderBook {
        OrderBook::with_capacity(inst, rule, DEFAULT_DEPTH_CAP)
    }

    pub fn with_capacity(inst: InstrumentId, rule: SeqRule, cap: usize) -> OrderBook {
        let cap = cap.max(1);
        OrderBook {
            inst,
            rule,
            cap,
            // +1 so an insert at a full side never reallocates before the overflow pop.
            bids: Vec::with_capacity(cap + 1),
            asks: Vec::with_capacity(cap + 1),
            seq: 0,
            status: BookStatus::NeedsSnapshot,
            last_recv: Nanos::ZERO,
            last_exch: Nanos::ZERO,
            stats: BookStats::default(),
        }
    }

    pub fn inst(&self) -> InstrumentId {
        self.inst
    }
    pub fn status(&self) -> BookStatus {
        self.status
    }
    pub fn is_live(&self) -> bool {
        self.status == BookStatus::Live
    }
    pub fn seq(&self) -> i64 {
        self.seq
    }
    pub fn stats(&self) -> BookStats {
        self.stats
    }
    pub fn last_recv(&self) -> Nanos {
        self.last_recv
    }
    pub fn last_exch(&self) -> Nanos {
        self.last_exch
    }

    /// Drop everything and wait for a snapshot. Called on any fatal error and on disconnect.
    pub fn invalidate(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.status = BookStatus::NeedsSnapshot;
    }

    /// Apply a normalised connector update.
    pub fn apply(&mut self, u: &BookUpdate) -> Result<(), BookError> {
        if u.inst != self.inst {
            // Routing bug upstream; treat as malformed rather than corrupt this book.
            self.stats.bad_levels += 1;
            self.invalidate();
            return Err(BookError::BadLevel {
                px: Px::ZERO,
                qty: Qty::ZERO,
            });
        }
        match u.kind {
            BookUpdateKind::Snapshot => {
                self.apply_snapshot(&u.bids, &u.asks, u.seq, u.exch_ts, u.recv_ts)
            }
            BookUpdateKind::Delta => {
                self.apply_delta(u.prev_seq, u.seq, &u.bids, &u.asks, u.exch_ts, u.recv_ts)
            }
        }
    }

    pub fn apply_snapshot(
        &mut self,
        bids: &[(Px, Qty)],
        asks: &[(Px, Qty)],
        seq: i64,
        exch_ts: Nanos,
        recv_ts: Nanos,
    ) -> Result<(), BookError> {
        self.bids.clear();
        self.asks.clear();
        self.status = BookStatus::NeedsSnapshot;
        for &(px, qty) in bids {
            self.set_level(BookSide::Bid, px, qty)?;
        }
        for &(px, qty) in asks {
            self.set_level(BookSide::Ask, px, qty)?;
        }
        self.seq = seq;
        self.last_exch = exch_ts;
        self.last_recv = recv_ts;
        self.stats.snapshots += 1;
        self.check_crossed()?;
        self.status = BookStatus::Live;
        Ok(())
    }

    pub fn apply_delta(
        &mut self,
        prev_seq: Option<i64>,
        seq: i64,
        bids: &[(Px, Qty)],
        asks: &[(Px, Qty)],
        exch_ts: Nanos,
        recv_ts: Nanos,
    ) -> Result<(), BookError> {
        if self.status != BookStatus::Live {
            return Err(BookError::NotLive);
        }
        let chained = match self.rule {
            SeqRule::PrevEquals => prev_seq == Some(self.seq),
            SeqRule::Consecutive => self.seq.checked_add(1) == Some(seq),
            SeqRule::Increasing => {
                if seq <= self.seq {
                    self.stats.out_of_order += 1;
                    return Err(BookError::OutOfOrder {
                        have: self.seq,
                        seq,
                    });
                }
                true
            }
            SeqRule::Unchecked => true,
        };
        if !chained {
            self.stats.gaps += 1;
            let have = self.seq;
            self.invalidate();
            return Err(BookError::Gap {
                have,
                got: prev_seq,
                seq,
            });
        }
        for &(px, qty) in bids {
            self.set_level(BookSide::Bid, px, qty)?;
        }
        for &(px, qty) in asks {
            self.set_level(BookSide::Ask, px, qty)?;
        }
        self.seq = seq;
        self.last_exch = exch_ts;
        self.last_recv = recv_ts;
        self.stats.deltas += 1;
        self.check_crossed()
    }

    /// Insert, replace or (qty == 0) delete one level. Negative size or non-positive price
    /// is malformed and drops the book.
    fn set_level(&mut self, side: BookSide, px: Px, qty: Qty) -> Result<(), BookError> {
        if qty.0 < 0 || px.0 <= 0 {
            self.stats.bad_levels += 1;
            self.invalidate();
            return Err(BookError::BadLevel { px, qty });
        }
        let cap = self.cap;
        let levels = match side {
            BookSide::Bid => &mut self.bids,
            BookSide::Ask => &mut self.asks,
        };
        let found = match side {
            BookSide::Bid => levels.binary_search_by(|l| px.cmp(&l.px)),
            BookSide::Ask => levels.binary_search_by(|l| l.px.cmp(&px)),
        };
        match (found, qty.is_zero()) {
            (Ok(i), true) => {
                levels.remove(i);
            }
            (Ok(i), false) => levels[i].qty = qty,
            (Err(_), true) => self.stats.unknown_deletes += 1,
            (Err(i), false) => {
                if i >= cap {
                    self.stats.overflow_drops += 1;
                } else {
                    levels.insert(i, Level { px, qty });
                    if levels.len() > cap {
                        levels.pop();
                        self.stats.overflow_drops += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn check_crossed(&mut self) -> Result<(), BookError> {
        if let (Some(b), Some(a)) = (self.bids.first(), self.asks.first())
            && b.px >= a.px
        {
            let (bid, ask) = (b.px, a.px);
            self.stats.crossed += 1;
            self.invalidate();
            return Err(BookError::Crossed { bid, ask });
        }
        Ok(())
    }

    // ------------------------------------------------------------ read side

    /// Levels best-first. Empty unless the book is live.
    pub fn levels(&self, side: BookSide) -> &[Level] {
        match side {
            BookSide::Bid => &self.bids,
            BookSide::Ask => &self.asks,
        }
    }

    pub fn best_bid(&self) -> Option<Level> {
        self.live_then(|| self.bids.first().copied())
    }

    pub fn best_ask(&self) -> Option<Level> {
        self.live_then(|| self.asks.first().copied())
    }

    fn live_then<T>(&self, f: impl FnOnce() -> Option<T>) -> Option<T> {
        if self.is_live() { f() } else { None }
    }

    fn top(&self) -> Option<(Level, Level)> {
        Some((self.best_bid()?, self.best_ask()?))
    }

    /// Mid price in ticks.
    pub fn mid_ticks(&self) -> Option<f64> {
        self.top()
            .map(|(b, a)| 0.5 * (b.px.0 as f64 + a.px.0 as f64))
    }

    /// Spread in ticks.
    pub fn spread_ticks(&self) -> Option<i64> {
        self.top().map(|(b, a)| a.px.0 - b.px.0)
    }

    /// Spread in basis points of mid.
    pub fn spread_bps(&self) -> Option<f64> {
        let (b, a) = self.top()?;
        let mid = 0.5 * (b.px.0 as f64 + a.px.0 as f64);
        Some((a.px.0 - b.px.0) as f64 / mid * 1e4)
    }

    /// Size-weighted mid: leans toward the side with less resting size, which is where the
    /// price is more likely to move next.
    pub fn microprice_ticks(&self) -> Option<f64> {
        let (b, a) = self.top()?;
        let (bq, aq) = (b.qty.0 as f64, a.qty.0 as f64);
        if bq + aq <= 0.0 {
            return None;
        }
        Some((b.px.0 as f64 * aq + a.px.0 as f64 * bq) / (bq + aq))
    }

    /// Top-of-book imbalance in [−1, 1]; positive = more bid size.
    pub fn imbalance(&self) -> Option<f64> {
        let (b, a) = self.top()?;
        let (bq, aq) = (b.qty.0 as f64, a.qty.0 as f64);
        if bq + aq <= 0.0 {
            return None;
        }
        Some((bq - aq) / (bq + aq))
    }

    /// Total size on `side` within `bps` of mid (inclusive).
    pub fn depth_within_bps(&self, side: BookSide, bps: f64) -> Option<Qty> {
        let mid = self.mid_ticks()?;
        let band = mid * bps / 1e4;
        let mut total = Qty::ZERO;
        for l in self.levels(side) {
            if (l.px.0 as f64 - mid).abs() > band + 1e-9 {
                break;
            }
            total += l.qty;
        }
        Some(total)
    }

    /// Sum of px × qty (in tick·lot units) within `bps` of mid; multiply by
    /// tick_size × base_per_lot for quote-currency notional.
    pub fn notional_within_bps(&self, side: BookSide, bps: f64) -> Option<f64> {
        let mid = self.mid_ticks()?;
        let band = mid * bps / 1e4;
        let mut total = 0.0;
        for l in self.levels(side) {
            if (l.px.0 as f64 - mid).abs() > band + 1e-9 {
                break;
            }
            total += l.px.0 as f64 * l.qty.0 as f64;
        }
        Some(total)
    }

    /// True if the book cannot be trusted at `now`: not live, or no update for `max_age`.
    pub fn is_stale(&self, now: Nanos, max_age: Nanos) -> bool {
        !self.is_live() || now.saturating_sub(self.last_recv) > max_age
    }

    /// Full invariant check, for tests and debug assertions.
    pub fn check_invariants(&self) -> Result<(), String> {
        if !self.is_live() {
            if self.bids.is_empty() && self.asks.is_empty() {
                return Ok(());
            }
            return Err("non-live book holds levels".into());
        }
        if self.bids.len() > self.cap || self.asks.len() > self.cap {
            return Err("side exceeds depth cap".into());
        }
        if self.bids.windows(2).any(|w| w[0].px <= w[1].px) {
            return Err("bids not strictly descending".into());
        }
        if self.asks.windows(2).any(|w| w[0].px >= w[1].px) {
            return Err("asks not strictly ascending".into());
        }
        if self.bids.iter().chain(&self.asks).any(|l| l.qty.0 <= 0) {
            return Err("non-positive size on a level".into());
        }
        if let (Some(b), Some(a)) = (self.bids.first(), self.asks.first())
            && b.px >= a.px
        {
            return Err("crossed".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{Symbol, Venue};

    fn inst() -> InstrumentId {
        InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap())
    }
    fn lv(v: &[(i64, i64)]) -> Vec<(Px, Qty)> {
        v.iter().map(|&(p, q)| (Px(p), Qty(q))).collect()
    }
    fn t(n: i64) -> Nanos {
        Nanos(n)
    }

    #[test]
    fn snapshot_delta_and_metrics() {
        let mut b = OrderBook::new(inst(), SeqRule::PrevEquals);
        assert_eq!(b.best_bid(), None);
        b.apply_snapshot(
            &lv(&[(99, 10), (100, 30), (98, 5)]),
            &lv(&[(102, 10), (101, 10)]),
            7,
            t(1),
            t(2),
        )
        .unwrap();
        assert_eq!(b.best_bid().unwrap().px, Px(100));
        assert_eq!(b.best_ask().unwrap().px, Px(101));
        assert_eq!(b.spread_ticks(), Some(1));
        assert_eq!(b.mid_ticks(), Some(100.5));
        // More bid size → microprice above mid.
        assert!(b.microprice_ticks().unwrap() > 100.5);
        assert!((b.imbalance().unwrap() - 0.5).abs() < 1e-12);
        b.apply_delta(
            Some(7),
            8,
            &lv(&[(100, 0), (99, 12)]),
            &lv(&[(101, 4)]),
            t(3),
            t(4),
        )
        .unwrap();
        assert_eq!(
            b.best_bid().unwrap(),
            Level {
                px: Px(99),
                qty: Qty(12)
            }
        );
        assert_eq!(b.best_ask().unwrap().qty, Qty(4));
        // 100 bps of a ~100 mid = 1 tick either side.
        assert_eq!(b.depth_within_bps(BookSide::Bid, 100.0), Some(Qty(12)));
        assert_eq!(b.depth_within_bps(BookSide::Ask, 250.0), Some(Qty(14)));
        assert_eq!(b.seq(), 8);
        b.check_invariants().unwrap();
    }

    #[test]
    fn gap_drops_book_and_needs_snapshot() {
        let mut b = OrderBook::new(inst(), SeqRule::PrevEquals);
        b.apply_snapshot(&lv(&[(100, 1)]), &lv(&[(101, 1)]), 10, t(0), t(0))
            .unwrap();
        let e = b
            .apply_delta(Some(9), 11, &lv(&[(100, 2)]), &[], t(0), t(0))
            .unwrap_err();
        assert!(matches!(e, BookError::Gap { have: 10, .. }) && e.is_fatal());
        assert!(!b.is_live() && b.best_bid().is_none());
        assert_eq!(
            b.apply_delta(Some(11), 12, &[], &[], t(0), t(0)),
            Err(BookError::NotLive)
        );
        assert_eq!(b.stats().gaps, 1);
    }

    #[test]
    fn okx_seq_reset_and_heartbeat_are_legal() {
        let mut b = OrderBook::new(inst(), SeqRule::PrevEquals);
        b.apply_snapshot(&lv(&[(100, 1)]), &lv(&[(101, 1)]), 500, t(0), t(0))
            .unwrap();
        // Heartbeat: no changes, seq == prev.
        b.apply_delta(Some(500), 500, &[], &[], t(0), t(0)).unwrap();
        // Reset after maintenance: seq smaller than prev but chains.
        b.apply_delta(Some(500), 3, &lv(&[(100, 2)]), &[], t(0), t(0))
            .unwrap();
        b.apply_delta(Some(3), 4, &[], &[], t(0), t(0)).unwrap();
        assert!(b.is_live());
    }

    #[test]
    fn crossing_delta_drops_book() {
        let mut b = OrderBook::new(inst(), SeqRule::Consecutive);
        b.apply_snapshot(&lv(&[(100, 1)]), &lv(&[(101, 1)]), 1, t(0), t(0))
            .unwrap();
        let e = b
            .apply_delta(None, 2, &lv(&[(101, 3)]), &[], t(0), t(0))
            .unwrap_err();
        assert!(matches!(e, BookError::Crossed { .. }));
        assert!(!b.is_live());
        // A crossed snapshot is refused too.
        assert!(
            b.apply_snapshot(&lv(&[(105, 1)]), &lv(&[(101, 1)]), 5, t(0), t(0))
                .is_err()
        );
        b.check_invariants().unwrap();
    }

    #[test]
    fn increasing_rule_ignores_old_without_dropping() {
        let mut b = OrderBook::new(inst(), SeqRule::Increasing);
        b.apply_snapshot(&lv(&[(100, 1)]), &lv(&[(101, 1)]), 10, t(0), t(0))
            .unwrap();
        let e = b
            .apply_delta(None, 9, &lv(&[(100, 5)]), &[], t(0), t(0))
            .unwrap_err();
        assert!(!e.is_fatal());
        assert!(b.is_live());
        assert_eq!(b.best_bid().unwrap().qty, Qty(1));
        b.apply_delta(None, 15, &lv(&[(100, 5)]), &[], t(0), t(0))
            .unwrap();
        assert_eq!(b.best_bid().unwrap().qty, Qty(5));
    }

    #[test]
    fn depth_cap_keeps_best_levels() {
        let mut b = OrderBook::with_capacity(inst(), SeqRule::Unchecked, 3);
        b.apply_snapshot(
            &lv(&[(10, 1), (9, 1), (8, 1), (7, 1)]),
            &lv(&[(20, 1)]),
            0,
            t(0),
            t(0),
        )
        .unwrap();
        let px: Vec<i64> = b.levels(BookSide::Bid).iter().map(|l| l.px.0).collect();
        assert_eq!(px, vec![10, 9, 8]);
        b.apply_delta(None, 1, &lv(&[(11, 1)]), &[], t(0), t(0))
            .unwrap();
        let px: Vec<i64> = b.levels(BookSide::Bid).iter().map(|l| l.px.0).collect();
        assert_eq!(px, vec![11, 10, 9]);
        assert_eq!(b.stats().overflow_drops, 2);
    }

    #[test]
    fn stale_detection() {
        let mut b = OrderBook::new(inst(), SeqRule::Unchecked);
        assert!(b.is_stale(t(0), Nanos::from_millis(500)));
        b.apply_snapshot(
            &lv(&[(100, 1)]),
            &lv(&[(101, 1)]),
            0,
            t(0),
            Nanos::from_millis(1000),
        )
        .unwrap();
        assert!(!b.is_stale(Nanos::from_millis(1400), Nanos::from_millis(500)));
        assert!(b.is_stale(Nanos::from_millis(1501), Nanos::from_millis(500)));
    }

    #[test]
    fn negative_size_is_malformed() {
        let mut b = OrderBook::new(inst(), SeqRule::Unchecked);
        assert!(matches!(
            b.apply_snapshot(&lv(&[(100, -1)]), &[], 0, t(0), t(0)),
            Err(BookError::BadLevel { .. })
        ));
        assert!(!b.is_live());
    }
}
