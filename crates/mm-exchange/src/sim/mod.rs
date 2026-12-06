//! `Sim` paper exchange: fills our resting orders against market data (live OKX, recorded, or
//! synthetic) with the backtester's queue-position model (§5.9):
//!
//! - **Queue ahead** at placement = displayed size at our price on our side.
//! - Trades at our price consume the queue ahead first; the excess fills us.
//! - Size leaving our level without a trade (cancels) shrinks the queue ahead pro rata.
//! - A trade through our price, or the opposite touch moving onto our price, fills us fully.
//! - Post-only orders that would cross are rejected; IOC / market orders walk the book as taker.
//! - Every action arrives `latency` after it is sent and every report arrives `latency` later.
//!
//! The paper exchange is a pure, deterministic state machine driven by explicit time, so the
//! same code serves the paper engine (wall clock) and the backtester (replay clock).

pub mod rng;
pub mod synthetic;

use mm_book::{BookSide, OrderBook, SeqRule};
use mm_core::{
    AccountState, ClOrdId, ExecEvent, Fill, Instrument, InstrumentId, Liquidity, MarketEvent,
    Nanos, OrdType, OrderAction, OrderRequest, Px, Qty, RejectReason, Side,
};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug)]
struct Resting {
    req: OrderRequest,
    px: Px,
    qty: Qty,
    filled: Qty,
    queue_ahead: f64,
    level_last: f64,
    traded_since_book: f64,
    exch_id: u64,
}

impl Resting {
    fn leaves(&self) -> i64 {
        self.qty.0 - self.filled.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimStats {
    pub placed: u64,
    pub post_only_rejects: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub cancels: u64,
}

pub struct SimExchange {
    latency: Nanos,
    maker_bps: f64,
    taker_bps: f64,
    insts: HashMap<InstrumentId, Instrument>,
    books: HashMap<InstrumentId, OrderBook>,
    inbox: VecDeque<(Nanos, OrderAction)>,
    outbox: VecDeque<(Nanos, ExecEvent)>,
    resting: Vec<Resting>,
    positions: HashMap<InstrumentId, i64>,
    next_exch_id: u64,
    next_trade_id: u64,
    pub stats: SimStats,
    /// When false (disconnect injection), actions are dropped and nothing is reported.
    pub connected: bool,
}

fn side_of(s: Side) -> BookSide {
    match s {
        Side::Buy => BookSide::Bid,
        Side::Sell => BookSide::Ask,
    }
}

impl SimExchange {
    pub fn new(latency_ms: f64, maker_bps: f64, taker_bps: f64) -> SimExchange {
        SimExchange {
            latency: Nanos((latency_ms.max(0.0) * 1e6) as i64),
            maker_bps,
            taker_bps,
            insts: HashMap::new(),
            books: HashMap::new(),
            inbox: VecDeque::with_capacity(1024),
            outbox: VecDeque::with_capacity(1024),
            resting: Vec::with_capacity(256),
            positions: HashMap::new(),
            next_exch_id: 1,
            next_trade_id: 1,
            stats: SimStats::default(),
            connected: true,
        }
    }

    pub fn add_instrument(&mut self, inst: Instrument) {
        self.books
            .entry(inst.id)
            .or_insert_with(|| OrderBook::new(inst.id, SeqRule::Unchecked));
        self.insts.insert(inst.id, inst);
    }

    /// Engine side: send an action. It reaches the exchange `latency` later.
    pub fn submit(&mut self, action: OrderAction, now: Nanos) {
        if self.connected {
            self.inbox
                .push_back((now.saturating_add(self.latency), action));
        }
    }

    /// Kill-switch path: cancel everything at once, bypassing the engine's queue (the kill
    /// switch holds its own handle). Reports still arrive with latency.
    pub fn cancel_all_now(&mut self, now: Nanos) {
        let at = now.saturating_add(self.latency);
        self.process(OrderAction::CancelAll { inst: None }, at);
    }

    /// Market data, in time order. Updates the mirror book and matches resting orders.
    pub fn on_market(&mut self, ev: &MarketEvent) {
        match ev {
            MarketEvent::Book(u) => {
                let Some(book) = self.books.get_mut(&u.inst) else {
                    return;
                };
                // Unchecked rule: replay keeps whatever the feed handed over.
                if book.apply(u).is_err() {
                    return;
                }
                self.after_book(u.inst, u.recv_ts);
            }
            MarketEvent::Trade(t) => self.on_trade(t.inst, t.taker_side, t.px, t.qty, t.recv_ts),
            _ => {}
        }
    }

    /// Process every action that has arrived by `now`.
    pub fn advance(&mut self, now: Nanos) {
        while let Some((at, _)) = self.inbox.front() {
            if *at > now {
                break;
            }
            if let Some((at, a)) = self.inbox.pop_front() {
                self.process(a, at);
            }
        }
    }

    /// Deliver every report due by `now`.
    pub fn poll(&mut self, now: Nanos, out: &mut Vec<ExecEvent>) {
        while let Some((at, _)) = self.outbox.front() {
            if *at > now {
                break;
            }
            if let Some((_, e)) = self.outbox.pop_front() {
                out.push(e);
            }
        }
    }

    /// Earliest time something is due (for event-driven replay).
    pub fn next_due(&self) -> Option<Nanos> {
        let a = self.inbox.front().map(|x| x.0);
        let b = self.outbox.front().map(|x| x.0);
        match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (x, None) | (None, x) => x,
        }
    }

    fn report(&mut self, at: Nanos, e: ExecEvent) {
        if self.connected {
            self.outbox.push_back((at.saturating_add(self.latency), e));
        }
    }

    fn process(&mut self, a: OrderAction, at: Nanos) {
        match a {
            OrderAction::Place(req) => self.place(req, at),
            OrderAction::Cancel { cl_ord_id, .. } => {
                if let Some(i) = self.find(cl_ord_id) {
                    self.resting.swap_remove(i);
                    self.stats.cancels += 1;
                    self.report(at, ExecEvent::Cancelled { cl_ord_id, ts: at });
                } else {
                    self.report(
                        at,
                        ExecEvent::CancelRejected {
                            cl_ord_id,
                            code: 51400,
                            ts: at,
                        },
                    );
                }
            }
            OrderAction::Amend {
                cl_ord_id,
                new_px,
                new_qty,
                ..
            } => self.amend(cl_ord_id, new_px, new_qty, at),
            OrderAction::CancelAll { inst } => {
                let mut i = 0;
                while i < self.resting.len() {
                    if inst.is_none_or(|x| x == self.resting[i].req.inst) {
                        let r = self.resting.swap_remove(i);
                        self.stats.cancels += 1;
                        self.report(
                            at,
                            ExecEvent::Cancelled {
                                cl_ord_id: r.req.cl_ord_id,
                                ts: at,
                            },
                        );
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }

    fn find(&self, id: ClOrdId) -> Option<usize> {
        self.resting.iter().position(|r| r.req.cl_ord_id == id)
    }

    fn reject(&mut self, req: &OrderRequest, reason: RejectReason, code: u32, at: Nanos) {
        if reason == RejectReason::PostOnlyCross {
            self.stats.post_only_rejects += 1;
        }
        self.report(
            at,
            ExecEvent::Rejected {
                cl_ord_id: req.cl_ord_id,
                reason,
                code,
                ts: at,
            },
        );
    }

    fn place(&mut self, req: OrderRequest, at: Nanos) {
        self.stats.placed += 1;
        let Some(inst) = self.insts.get(&req.inst) else {
            self.reject(&req, RejectReason::InvalidOrder, 51001, at);
            return;
        };
        if req.qty.0 <= 0 || req.qty < inst.min_size || self.find(req.cl_ord_id).is_some() {
            self.reject(&req, RejectReason::InvalidOrder, 51000, at);
            return;
        }
        let Some(book) = self.books.get(&req.inst) else {
            return;
        };
        let (bb, ba) = (book.best_bid(), book.best_ask());
        let pos = self.positions.get(&req.inst).copied().unwrap_or(0);
        if req.reduce_only {
            let reduces = (pos > 0 && req.side == Side::Sell) || (pos < 0 && req.side == Side::Buy);
            if !reduces || req.qty.0 > pos.abs() {
                self.reject(&req, RejectReason::InvalidOrder, 51169, at);
                return;
            }
        }
        let crosses = match (req.side, req.px) {
            (Side::Buy, Some(p)) => ba.is_some_and(|a| p >= a.px),
            (Side::Sell, Some(p)) => bb.is_some_and(|b| p <= b.px),
            (_, None) => true,
        };
        let exch_id = self.next_exch_id;
        self.next_exch_id += 1;
        match req.ord_type {
            OrdType::PostOnly if crosses => {
                self.reject(&req, RejectReason::PostOnlyCross, 51019, at);
                return;
            }
            OrdType::Ioc | OrdType::Market => {
                self.report(
                    at,
                    ExecEvent::Accepted {
                        cl_ord_id: req.cl_ord_id,
                        exch_order_id: exch_id,
                        ts: at,
                    },
                );
                let filled = self.take(&req, exch_id, at);
                if filled < req.qty.0 {
                    self.report(
                        at,
                        ExecEvent::Cancelled {
                            cl_ord_id: req.cl_ord_id,
                            ts: at,
                        },
                    );
                }
                return;
            }
            _ => {}
        }
        let Some(px) = req.px else {
            self.reject(&req, RejectReason::InvalidOrder, 51000, at);
            return;
        };
        self.report(
            at,
            ExecEvent::Accepted {
                cl_ord_id: req.cl_ord_id,
                exch_order_id: exch_id,
                ts: at,
            },
        );
        let mut r = Resting {
            req,
            px,
            qty: req.qty,
            filled: Qty(0),
            queue_ahead: 0.0,
            level_last: 0.0,
            traded_since_book: 0.0,
            exch_id,
        };
        if crosses {
            // Plain limit that crosses: take what is available, rest the remainder.
            let f = self.take(&req, exch_id, at);
            r.filled = Qty(f);
            if r.leaves() <= 0 {
                return;
            }
        }
        let lvl = self.level_qty(&req.inst, req.side, px);
        r.queue_ahead = lvl;
        r.level_last = lvl;
        self.resting.push(r);
    }

    fn level_qty(&self, inst: &InstrumentId, side: Side, px: Px) -> f64 {
        self.books
            .get(inst)
            .map(|b| {
                b.levels(side_of(side))
                    .iter()
                    .find(|l| l.px == px)
                    .map(|l| l.qty.0 as f64)
                    .unwrap_or(0.0)
            })
            .unwrap_or(0.0)
    }

    /// Walk the opposite side as a taker. Returns lots filled.
    fn take(&mut self, req: &OrderRequest, exch_id: u64, at: Nanos) -> i64 {
        let Some(book) = self.books.get(&req.inst) else {
            return 0;
        };
        let opp = match req.side {
            Side::Buy => BookSide::Ask,
            Side::Sell => BookSide::Bid,
        };
        let mut left = req.qty.0;
        let mut fills: Vec<(Px, i64)> = Vec::new();
        for l in book.levels(opp) {
            if left <= 0 {
                break;
            }
            let ok = match (req.side, req.px) {
                (_, None) => true,
                (Side::Buy, Some(p)) => l.px <= p,
                (Side::Sell, Some(p)) => l.px >= p,
            };
            if !ok {
                break;
            }
            let q = left.min(l.qty.0);
            fills.push((l.px, q));
            left -= q;
        }
        let mut done = 0;
        let mut acc = 0;
        let n = fills.len();
        for (k, (px, q)) in fills.into_iter().enumerate() {
            acc += q;
            let leaves = if k + 1 == n && left == 0 {
                0
            } else {
                req.qty.0 - acc
            };
            self.emit_fill(req, exch_id, px, q, Liquidity::Taker, leaves.max(0), at);
            done += q;
        }
        done
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fill(
        &mut self,
        req: &OrderRequest,
        exch_id: u64,
        px: Px,
        q: i64,
        liq: Liquidity,
        leaves: i64,
        at: Nanos,
    ) {
        let Some(inst) = self.insts.get(&req.inst) else {
            return;
        };
        let notional = inst.notional(px, Qty(q));
        let bps = match liq {
            Liquidity::Maker => self.maker_bps,
            Liquidity::Taker => self.taker_bps,
        };
        let fill = Fill {
            inst: req.inst,
            cl_ord_id: req.cl_ord_id,
            exch_order_id: exch_id,
            trade_id: self.next_trade_id,
            side: req.side,
            px,
            qty: Qty(q),
            liquidity: liq,
            fee: notional * bps / 1e4,
            exch_ts: at,
            recv_ts: at.saturating_add(self.latency),
        };
        self.next_trade_id += 1;
        *self.positions.entry(req.inst).or_insert(0) += req.side.sign() * q;
        match liq {
            Liquidity::Maker => self.stats.maker_fills += 1,
            Liquidity::Taker => self.stats.taker_fills += 1,
        }
        self.report(
            at,
            ExecEvent::Filled {
                fill,
                leaves: Qty(leaves),
            },
        );
    }

    fn amend(&mut self, id: ClOrdId, new_px: Option<Px>, new_qty: Option<Qty>, at: Nanos) {
        let Some(i) = self.find(id) else {
            self.report(
                at,
                ExecEvent::AmendRejected {
                    cl_ord_id: id,
                    code: 51503,
                    ts: at,
                },
            );
            return;
        };
        let r = self.resting[i];
        let qty = new_qty.unwrap_or(r.qty);
        if qty.0 <= r.filled.0 {
            self.report(
                at,
                ExecEvent::AmendRejected {
                    cl_ord_id: id,
                    code: 51503,
                    ts: at,
                },
            );
            return;
        }
        let px = new_px.unwrap_or(r.px);
        if px != r.px {
            // A new price loses priority and must still not cross (post-only).
            let book = self.books.get(&r.req.inst);
            let crosses = book.is_some_and(|b| match r.req.side {
                Side::Buy => b.best_ask().is_some_and(|a| px >= a.px),
                Side::Sell => b.best_bid().is_some_and(|b| px <= b.px),
            });
            if crosses {
                self.report(
                    at,
                    ExecEvent::AmendRejected {
                        cl_ord_id: id,
                        code: 51019,
                        ts: at,
                    },
                );
                return;
            }
            let lvl = self.level_qty(&r.req.inst, r.req.side, px);
            let m = &mut self.resting[i];
            m.queue_ahead = lvl;
            m.level_last = lvl;
            m.traded_since_book = 0.0;
        } else if qty > r.qty {
            // Size up loses priority on OKX: back of the queue.
            let lvl = self.level_qty(&r.req.inst, r.req.side, px);
            self.resting[i].queue_ahead = lvl;
        }
        let m = &mut self.resting[i];
        m.px = px;
        m.qty = qty;
        self.report(
            at,
            ExecEvent::Amended {
                cl_ord_id: id,
                px,
                qty,
                ts: at,
            },
        );
    }

    fn on_trade(&mut self, inst: InstrumentId, taker: Side, px: Px, qty: Qty, at: Nanos) {
        // A taker sell hits bids (our buys), a taker buy lifts asks (our sells).
        let ours = taker.opposite();
        let mut remaining = qty.0 as f64;
        let mut i = 0;
        let mut fills: Vec<(usize, i64)> = Vec::new();
        while i < self.resting.len() {
            let r = &mut self.resting[i];
            if r.req.inst != inst || r.req.side != ours {
                i += 1;
                continue;
            }
            let through = match ours {
                Side::Buy => px < r.px,
                Side::Sell => px > r.px,
            };
            if through {
                fills.push((i, r.leaves()));
            } else if px == r.px {
                r.traded_since_book += qty.0 as f64;
                let after = r.queue_ahead - remaining;
                if after < 0.0 {
                    let q = ((-after).floor() as i64).min(r.leaves());
                    if q > 0 {
                        fills.push((i, q));
                        remaining -= q as f64;
                    }
                    r.queue_ahead = 0.0;
                } else {
                    r.queue_ahead = after;
                }
            }
            i += 1;
        }
        self.apply_maker_fills(fills, at);
    }

    fn after_book(&mut self, inst: InstrumentId, at: Nanos) {
        let Some(book) = self.books.get(&inst) else {
            return;
        };
        let (bb, ba) = (book.best_bid(), book.best_ask());
        let mut fills: Vec<(usize, i64)> = Vec::new();
        for (i, r) in self.resting.iter_mut().enumerate() {
            if r.req.inst != inst {
                continue;
            }
            let crossed = match r.req.side {
                Side::Buy => ba.is_some_and(|a| a.px <= r.px),
                Side::Sell => bb.is_some_and(|b| b.px >= r.px),
            };
            if crossed {
                fills.push((i, r.leaves()));
                continue;
            }
            let lvl = book
                .levels(side_of(r.req.side))
                .iter()
                .find(|l| l.px == r.px)
                .map(|l| l.qty.0 as f64)
                .unwrap_or(0.0);
            if lvl < r.level_last && r.level_last > 0.0 {
                let cancelled = (r.level_last - lvl - r.traded_since_book).max(0.0);
                r.queue_ahead -= cancelled * (r.queue_ahead / r.level_last);
            }
            r.queue_ahead = r.queue_ahead.clamp(0.0, lvl.max(0.0));
            r.level_last = lvl;
            r.traded_since_book = 0.0;
        }
        self.apply_maker_fills(fills, at);
    }

    fn apply_maker_fills(&mut self, mut fills: Vec<(usize, i64)>, at: Nanos) {
        if fills.is_empty() {
            return;
        }
        // Remove from the back so indices stay valid.
        fills.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (i, q) in fills {
            if i >= self.resting.len() || q <= 0 {
                continue;
            }
            let r = self.resting[i];
            self.resting[i].filled += Qty(q);
            let leaves = self.resting[i].leaves();
            self.emit_fill(&r.req, r.exch_id, r.px, q, Liquidity::Maker, leaves, at);
            if leaves <= 0 {
                self.resting.swap_remove(i);
            }
        }
    }

    /// What the venue would report for reconciliation.
    pub fn account_state(&self) -> AccountState {
        AccountState {
            open_orders: self
                .resting
                .iter()
                .map(|r| (r.req.inst, r.req.cl_ord_id))
                .collect(),
            positions: self.positions.iter().map(|(k, v)| (*k, Qty(*v))).collect(),
            equity_usd: 0.0,
            available_usd: 0.0,
        }
    }

    pub fn resting_count(&self) -> usize {
        self.resting.len()
    }

    pub fn book(&self, inst: &InstrumentId) -> Option<&OrderBook> {
        self.books.get(inst)
    }

    /// Queue ahead of one of our orders (lots), for tests and the monitor.
    pub fn queue_ahead(&self, id: ClOrdId) -> Option<f64> {
        self.find(id).map(|i| self.resting[i].queue_ahead)
    }
}

#[cfg(test)]
mod tests;
