//! The OMS proper: every order we have sent and not yet seen finish, the working-order map
//! keyed by pair/side/level, the rate-limit buckets and latency statistics.
//!
//! Allocation: the order map is pre-sized; steady-state quoting reuses its capacity.

use crate::latency::LatencyStats;
use crate::order_state::{HEDGE_LEVEL, OrderRec, Slot};
use crate::rate_limit::TokenBucket;
use mm_core::config::OkxRateLimits;
use mm_core::{
    ClOrdId, ExecEvent, Fill, InstrumentId, Nanos, OrderRequest, OrderState, Px, Qty, RejectReason,
    Side, TerminalState,
};
use mm_strategy::{MAX_LEVELS, WorkingQuote};
use std::collections::HashMap;

const SLOTS: usize = MAX_LEVELS + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OmsReject {
    /// A local token bucket is empty; the venue would have refused it.
    RateLimited,
    UnknownOrder,
    /// Already finished, or a cancel/amend is in flight.
    NotWorking,
    /// The working slot already holds an order.
    SlotBusy,
    UnknownPair,
}

/// What an execution report meant, for the engine to act on.
#[derive(Clone, Copy, Debug)]
pub enum ExecOutcome {
    /// Duplicate or irrelevant report.
    Ignored,
    Acked {
        rec: OrderRec,
        ack_us: u64,
    },
    Filled {
        fill: Fill,
        rec: OrderRec,
        done: bool,
    },
    Rejected {
        rec: OrderRec,
        reason: RejectReason,
    },
    Cancelled {
        rec: OrderRec,
        cancel_us: Option<u64>,
    },
    Amended {
        rec: OrderRec,
    },
    /// An amend or cancel was refused: usually the order had just filled or been cancelled.
    ChangeRefused {
        rec: OrderRec,
    },
    /// A report for an order we do not know. Fills still change the position: the engine must
    /// book them and alert (reconciliation).
    Unknown {
        fill: Option<Fill>,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReconcileDiff {
    /// We think it is open; the venue does not list it.
    pub local_only: Vec<ClOrdId>,
    /// The venue lists it; we do not know it (orphan).
    pub venue_only: Vec<ClOrdId>,
}

impl ReconcileDiff {
    pub fn is_clean(&self) -> bool {
        self.local_only.is_empty() && self.venue_only.is_empty()
    }
}

struct PairBuckets {
    place: TokenBucket,
    cancel: TokenBucket,
    amend: TokenBucket,
}

pub struct Oms {
    strategy: String,
    epoch_ms: u64,
    seq: u32,
    orders: HashMap<ClOrdId, OrderRec>,
    slots: Vec<[[Option<ClOrdId>; SLOTS]; 2]>,
    pair_ids: Vec<InstrumentId>,
    buckets: Vec<PairBuckets>,
    account: TokenBucket,
    limits: OkxRateLimits,
    pub ack_latency: LatencyStats,
    pub cancel_latency: LatencyStats,
    pub sent_orders: u64,
    pub sent_cancels: u64,
    pub sent_amends: u64,
    pub local_rate_refusals: u64,
    timed_out: Vec<ClOrdId>,
}

fn side_idx(s: Side) -> usize {
    match s {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

impl Oms {
    /// `epoch_ms` goes into every client id, so ids are unique across restarts.
    pub fn new(strategy: &str, epoch_ms: u64, limits: &OkxRateLimits) -> Oms {
        Oms {
            strategy: strategy.to_owned(),
            epoch_ms,
            seq: 0,
            orders: HashMap::with_capacity(4096),
            slots: Vec::new(),
            pair_ids: Vec::new(),
            buckets: Vec::new(),
            account: TokenBucket::new(
                limits.subaccount_orders.requests,
                limits.subaccount_orders.window_ms,
            ),
            limits: limits.clone(),
            ack_latency: LatencyStats::default(),
            cancel_latency: LatencyStats::default(),
            sent_orders: 0,
            sent_cancels: 0,
            sent_amends: 0,
            local_rate_refusals: 0,
            timed_out: Vec::with_capacity(64),
        }
    }

    /// Register a pair; returns its index (used in client ids and slots).
    pub fn add_pair(&mut self, inst: InstrumentId) -> u16 {
        if let Some(i) = self.pair_ids.iter().position(|p| *p == inst) {
            return i as u16;
        }
        let r = &self.limits.order_per_inst;
        self.pair_ids.push(inst);
        self.slots.push([[None; SLOTS]; 2]);
        self.buckets.push(PairBuckets {
            place: TokenBucket::new(r.requests, r.window_ms),
            cancel: TokenBucket::new(r.requests, r.window_ms),
            amend: TokenBucket::new(r.requests, r.window_ms),
        });
        (self.pair_ids.len() - 1) as u16
    }

    pub fn pair_index(&self, inst: &InstrumentId) -> Option<u16> {
        self.pair_ids
            .iter()
            .position(|p| p == inst)
            .map(|i| i as u16)
    }

    pub fn next_id(&mut self, pair: u16) -> Option<ClOrdId> {
        self.seq = self.seq.wrapping_add(1);
        ClOrdId::build(&self.strategy, pair, self.epoch_ms, self.seq).ok()
    }

    /// Admit a new order: slot free, rate buckets available. On success the order is recorded
    /// as `PendingNew` and the caller must send it.
    pub fn admit_place(
        &mut self,
        req: OrderRequest,
        slot: Option<Slot>,
        now: Nanos,
    ) -> Result<(), OmsReject> {
        let pair = match slot {
            Some(s) => s.pair as usize,
            None => self.pair_index(&req.inst).ok_or(OmsReject::UnknownPair)? as usize,
        };
        if pair >= self.slots.len() {
            return Err(OmsReject::UnknownPair);
        }
        if let Some(s) = slot
            && self.slots[pair][side_idx(s.side)][s.level as usize % SLOTS].is_some()
        {
            return Err(OmsReject::SlotBusy);
        }
        if self.account.available(now) < 1.0 || !self.buckets[pair].place.try_take(now, 1.0) {
            self.local_rate_refusals += 1;
            return Err(OmsReject::RateLimited);
        }
        if !self.account.try_take(now, 1.0) {
            self.local_rate_refusals += 1;
            return Err(OmsReject::RateLimited);
        }
        if let Some(s) = slot {
            self.slots[pair][side_idx(s.side)][s.level as usize % SLOTS] = Some(req.cl_ord_id);
        }
        self.orders
            .insert(req.cl_ord_id, OrderRec::new(req, slot, now));
        self.sent_orders += 1;
        Ok(())
    }

    /// Admit a cancel. Frees the order's slot at once so the quoter can refill the level; the
    /// order stays tracked (PendingCancel) until the venue confirms.
    pub fn admit_cancel(&mut self, id: ClOrdId, now: Nanos) -> Result<InstrumentId, OmsReject> {
        let rec = self.orders.get(&id).ok_or(OmsReject::UnknownOrder)?;
        if rec.is_done() || rec.state == OrderState::PendingCancel {
            return Err(OmsReject::NotWorking);
        }
        let pair = self
            .pair_index(&rec.req.inst)
            .ok_or(OmsReject::UnknownPair)? as usize;
        if !self.buckets[pair].cancel.try_take(now, 1.0) {
            self.local_rate_refusals += 1;
            return Err(OmsReject::RateLimited);
        }
        let slot = rec.slot;
        if let Some(r) = self.orders.get_mut(&id) {
            r.prev_state = r.state;
            r.state = OrderState::PendingCancel;
            r.cancel_sent_ts = Some(now);
            r.slot = None;
        }
        self.clear_slot(slot, id);
        self.sent_cancels += 1;
        Ok(self.pair_ids[pair])
    }

    /// Admit an amend of size and/or price.
    pub fn admit_amend(&mut self, id: ClOrdId, now: Nanos) -> Result<InstrumentId, OmsReject> {
        let rec = self.orders.get(&id).ok_or(OmsReject::UnknownOrder)?;
        if !matches!(rec.state, OrderState::Live | OrderState::PartiallyFilled) {
            return Err(OmsReject::NotWorking);
        }
        let pair = self
            .pair_index(&rec.req.inst)
            .ok_or(OmsReject::UnknownPair)? as usize;
        if self.account.available(now) < 1.0 || !self.buckets[pair].amend.try_take(now, 1.0) {
            self.local_rate_refusals += 1;
            return Err(OmsReject::RateLimited);
        }
        if !self.account.try_take(now, 1.0) {
            self.local_rate_refusals += 1;
            return Err(OmsReject::RateLimited);
        }
        if let Some(r) = self.orders.get_mut(&id) {
            r.prev_state = r.state;
            r.state = OrderState::PendingAmend;
            r.amend_sent_ts = Some(now);
        }
        self.sent_amends += 1;
        Ok(self.pair_ids[pair])
    }

    /// Kill switch / cancel-all: one request covers every order, so no per-order tokens.
    /// Marks every working order PendingCancel and frees all slots.
    pub fn mark_cancel_all(&mut self, inst: Option<InstrumentId>, now: Nanos) -> usize {
        let mut n = 0;
        for r in self.orders.values_mut() {
            if r.is_done() || inst.is_some_and(|i| i != r.req.inst) {
                continue;
            }
            if r.state != OrderState::PendingCancel {
                r.prev_state = r.state;
                r.state = OrderState::PendingCancel;
                r.cancel_sent_ts = Some(now);
                n += 1;
            }
            r.slot = None;
        }
        for (p, s) in self.slots.iter_mut().enumerate() {
            if inst.is_none_or(|i| self.pair_ids.get(p) == Some(&i)) {
                *s = [[None; SLOTS]; 2];
            }
        }
        n
    }

    fn clear_slot(&mut self, slot: Option<Slot>, id: ClOrdId) {
        if let Some(s) = slot
            && let Some(row) = self.slots.get_mut(s.pair as usize)
        {
            let cell = &mut row[side_idx(s.side)][s.level as usize % SLOTS];
            if *cell == Some(id) {
                *cell = None;
            }
        }
    }

    fn finish(&mut self, id: ClOrdId, t: TerminalState) -> Option<OrderRec> {
        let mut rec = self.orders.remove(&id)?;
        rec.finish(t);
        self.clear_slot(rec.slot, id);
        Some(rec)
    }

    pub fn on_exec(&mut self, ev: &ExecEvent, now: Nanos) -> ExecOutcome {
        let id = ev.cl_ord_id();
        let Some(rec) = self.orders.get_mut(&id) else {
            return ExecOutcome::Unknown {
                fill: match ev {
                    ExecEvent::Filled { fill, .. } => Some(*fill),
                    _ => None,
                },
            };
        };
        match *ev {
            ExecEvent::Accepted {
                exch_order_id, ts, ..
            } => {
                if rec.ack_ts.is_some() {
                    return ExecOutcome::Ignored;
                }
                rec.exch_id = exch_order_id;
                rec.ack_ts = Some(ts);
                if rec.state == OrderState::PendingNew {
                    rec.state = OrderState::Live;
                }
                if rec.prev_state == OrderState::PendingNew {
                    rec.prev_state = OrderState::Live;
                }
                let ack_us = ((now.0 - rec.sent_ts.0).max(0) / 1000) as u64;
                self.ack_latency.record(ack_us, now.0);
                ExecOutcome::Acked { rec: *rec, ack_us }
            }
            ExecEvent::Rejected { reason, .. } => match self.finish(id, TerminalState::Rejected) {
                Some(rec) => ExecOutcome::Rejected { rec, reason },
                None => ExecOutcome::Ignored,
            },
            ExecEvent::Filled { fill, leaves } => {
                if rec.ack_ts.is_none() {
                    rec.ack_ts = Some(fill.recv_ts);
                }
                let done = rec.apply_fill(fill.qty, leaves);
                if done {
                    match self.finish(id, TerminalState::Filled) {
                        Some(rec) => ExecOutcome::Filled {
                            fill,
                            rec,
                            done: true,
                        },
                        None => ExecOutcome::Ignored,
                    }
                } else {
                    ExecOutcome::Filled {
                        fill,
                        rec: *rec,
                        done: false,
                    }
                }
            }
            ExecEvent::Cancelled { .. } => {
                let cancel_us = rec
                    .cancel_sent_ts
                    .map(|t| ((now.0 - t.0).max(0) / 1000) as u64);
                if let Some(us) = cancel_us {
                    self.cancel_latency.record(us, now.0);
                }
                match self.finish(id, TerminalState::Cancelled) {
                    Some(rec) => ExecOutcome::Cancelled { rec, cancel_us },
                    None => ExecOutcome::Ignored,
                }
            }
            ExecEvent::Amended { px, qty, .. } => {
                rec.px = Some(px);
                // `qty` is the new total size; leaves = new total − filled.
                rec.orig_qty = qty;
                rec.leaves = Qty((qty.0 - rec.filled.0).max(0));
                if rec.state == OrderState::PendingAmend {
                    rec.state = rec.prev_state;
                }
                ExecOutcome::Amended { rec: *rec }
            }
            ExecEvent::AmendRejected { .. } | ExecEvent::CancelRejected { .. } => {
                if matches!(
                    rec.state,
                    OrderState::PendingAmend | OrderState::PendingCancel
                ) {
                    rec.state = rec.prev_state;
                }
                ExecOutcome::ChangeRefused { rec: *rec }
            }
        }
    }

    /// Working quotes of one side of a pair, for the differ.
    pub fn working(&self, pair: u16, side: Side) -> [Option<WorkingQuote>; MAX_LEVELS] {
        let mut out = [None; MAX_LEVELS];
        if let Some(row) = self.slots.get(pair as usize) {
            for (lvl, cell) in row[side_idx(side)].iter().take(MAX_LEVELS).enumerate() {
                if let Some(id) = cell
                    && let Some(r) = self.orders.get(id)
                {
                    out[lvl] = Some(WorkingQuote {
                        cl_ord_id: *id,
                        px: r.px.unwrap_or(Px(0)),
                        leaves: r.leaves,
                        pending: r.is_pending(),
                    });
                }
            }
        }
        out
    }

    /// The pair's hedge order, if one is working.
    pub fn hedge_order(&self, pair: u16, side: Side) -> Option<&OrderRec> {
        let id = self.slots.get(pair as usize)?[side_idx(side)][HEDGE_LEVEL as usize]?;
        self.orders.get(&id)
    }

    pub fn get(&self, id: &ClOrdId) -> Option<&OrderRec> {
        self.orders.get(id)
    }

    pub fn open_orders(&self) -> impl Iterator<Item = &OrderRec> {
        self.orders.values()
    }

    pub fn open_count(&self) -> usize {
        self.orders.len()
    }

    /// Open size (base units via `base_per_lot`) that would add to a position on `side` of the
    /// instrument: resting and in-flight orders count, cancels in flight too (they may fill).
    pub fn open_lots(&self, inst: &InstrumentId, side: Side) -> i64 {
        self.orders
            .values()
            .filter(|r| r.req.inst == *inst && r.req.side == side && !r.req.reduce_only)
            .map(|r| r.leaves.0)
            .sum()
    }

    /// Orders waiting for an ack (new or cancel) longer than `max_age`; each is reported once.
    pub fn take_ack_timeouts(&mut self, now: Nanos, max_age: Nanos) -> usize {
        let mut n = 0;
        for r in self.orders.values() {
            let since = match r.state {
                OrderState::PendingNew => Some(r.sent_ts),
                OrderState::PendingCancel => r.cancel_sent_ts,
                OrderState::PendingAmend => r.amend_sent_ts,
                _ => None,
            };
            if let Some(t) = since
                && now.0 - t.0 > max_age.0
                && !self.timed_out.contains(&r.req.cl_ord_id)
            {
                if self.timed_out.len() >= 1024 {
                    self.timed_out.clear();
                }
                self.timed_out.push(r.req.cl_ord_id);
                n += 1;
            }
        }
        n
    }

    /// Compare our open orders with the venue's list. Orders sent or cancelled within `grace`
    /// are in flight and skipped.
    pub fn reconcile(&self, venue_open: &[ClOrdId], now: Nanos, grace: Nanos) -> ReconcileDiff {
        let mut d = ReconcileDiff::default();
        for r in self.orders.values() {
            let recent = now.0 - r.sent_ts.0 < grace.0
                || r.cancel_sent_ts.is_some_and(|t| now.0 - t.0 < grace.0);
            if recent || r.state == OrderState::PendingCancel {
                continue;
            }
            if !venue_open.contains(&r.req.cl_ord_id) {
                d.local_only.push(r.req.cl_ord_id);
            }
        }
        for id in venue_open {
            if !self.orders.contains_key(id) {
                d.venue_only.push(*id);
            }
        }
        d
    }

    /// Forget an order without a venue report (after reconciliation proved it is gone).
    pub fn drop_order(&mut self, id: ClOrdId) -> Option<OrderRec> {
        self.finish(id, TerminalState::Expired)
    }

    pub fn pairs(&self) -> &[InstrumentId] {
        &self.pair_ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::config::RateRule;
    use mm_core::{Liquidity, OrdType, OrderReason, Symbol, Venue};

    fn limits() -> OkxRateLimits {
        OkxRateLimits {
            order_per_inst: RateRule {
                requests: 60,
                window_ms: 2000,
            },
            batch_orders_per_inst: RateRule {
                requests: 300,
                window_ms: 2000,
            },
            max_batch_size: 20,
            subaccount_orders: RateRule {
                requests: 1000,
                window_ms: 2000,
            },
            ws_subscribe_per_hour: 480,
        }
    }

    fn inst() -> InstrumentId {
        InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap())
    }

    fn req(o: &mut Oms, px: i64) -> OrderRequest {
        OrderRequest {
            cl_ord_id: o.next_id(0).unwrap(),
            inst: inst(),
            side: Side::Buy,
            ord_type: OrdType::PostOnly,
            px: Some(Px(px)),
            qty: Qty(10),
            reduce_only: false,
            reason: OrderReason::Quote,
        }
    }

    fn slot(level: u8) -> Option<Slot> {
        Some(Slot {
            pair: 0,
            side: Side::Buy,
            level,
        })
    }

    #[test]
    fn lifecycle() {
        let mut o = Oms::new("mm01", 1, &limits());
        assert_eq!(o.add_pair(inst()), 0);
        let r = req(&mut o, 100);
        let id = r.cl_ord_id;
        o.admit_place(r, slot(0), Nanos(1_000_000)).unwrap();
        let r2 = req(&mut o, 99);
        assert_eq!(
            o.admit_place(r2, slot(0), Nanos(1_000_000)),
            Err(OmsReject::SlotBusy)
        );
        assert!(o.working(0, Side::Buy)[0].unwrap().pending);
        let out = o.on_exec(
            &ExecEvent::Accepted {
                cl_ord_id: id,
                exch_order_id: 7,
                ts: Nanos(9_000_000),
            },
            Nanos(9_000_000),
        );
        assert!(matches!(out, ExecOutcome::Acked { ack_us: 8000, .. }));
        assert!(!o.working(0, Side::Buy)[0].unwrap().pending);
        let fill = Fill {
            inst: inst(),
            cl_ord_id: id,
            exch_order_id: 7,
            trade_id: 1,
            side: Side::Buy,
            px: Px(100),
            qty: Qty(4),
            liquidity: Liquidity::Maker,
            fee: 0.0,
            exch_ts: Nanos(10),
            recv_ts: Nanos(10),
        };
        let out = o.on_exec(
            &ExecEvent::Filled {
                fill,
                leaves: Qty(6),
            },
            Nanos(10_000_000),
        );
        assert!(matches!(out, ExecOutcome::Filled { done: false, .. }));
        assert_eq!(o.open_lots(&inst(), Side::Buy), 6);
        o.admit_cancel(id, Nanos(11_000_000)).unwrap();
        // Slot freed immediately, order still tracked.
        assert!(o.working(0, Side::Buy)[0].is_none());
        assert_eq!(o.open_count(), 1);
        assert_eq!(
            o.admit_cancel(id, Nanos(11_000_000)),
            Err(OmsReject::NotWorking)
        );
        let out = o.on_exec(
            &ExecEvent::Cancelled {
                cl_ord_id: id,
                ts: Nanos(0),
            },
            Nanos(14_000_000),
        );
        assert!(matches!(
            out,
            ExecOutcome::Cancelled {
                cancel_us: Some(3000),
                ..
            }
        ));
        assert_eq!(o.open_count(), 0);
        // A late duplicate is unknown now.
        assert!(matches!(
            o.on_exec(
                &ExecEvent::Cancelled {
                    cl_ord_id: id,
                    ts: Nanos(0)
                },
                Nanos(15_000_000)
            ),
            ExecOutcome::Unknown { fill: None }
        ));
    }

    #[test]
    fn rate_limit_refuses_locally() {
        let mut o = Oms::new("mm01", 1, &limits());
        o.add_pair(inst());
        let t = Nanos::from_secs(5);
        let mut ok = 0;
        for _ in 0..80 {
            let r = req(&mut o, 100);
            if o.admit_place(r, None, t).is_ok() {
                ok += 1;
            }
        }
        assert_eq!(ok, 54); // 90% of 60
        assert_eq!(o.local_rate_refusals, 26);
    }

    #[test]
    fn reconcile_and_timeouts() {
        let mut o = Oms::new("mm01", 1, &limits());
        o.add_pair(inst());
        let r = req(&mut o, 100);
        let id = r.cl_ord_id;
        o.admit_place(r, slot(1), Nanos::from_secs(1)).unwrap();
        let ghost = ClOrdId::parse("ghost1").unwrap();
        let d = o.reconcile(&[ghost], Nanos::from_secs(10), Nanos::from_secs(2));
        assert_eq!(d.local_only, vec![id]);
        assert_eq!(d.venue_only, vec![ghost]);
        assert_eq!(
            o.take_ack_timeouts(Nanos::from_secs(4), Nanos::from_secs(2)),
            1
        );
        assert_eq!(
            o.take_ack_timeouts(Nanos::from_secs(5), Nanos::from_secs(2)),
            0
        );
        assert_eq!(o.mark_cancel_all(None, Nanos::from_secs(6)), 1);
        assert!(o.working(0, Side::Buy)[1].is_none());
    }
}
