//! The desk: the single owner of all trading state (§2.1). Paper, live and backtest drive the
//! same `Desk` through four entry points:
//!
//! - [`Desk::on_market`]: book / trade / reference / feed-status events;
//! - [`Desk::on_exec`]: execution reports from the trading connector (OKX or paper exchange);
//! - [`Desk::on_timer`]: every `engine.timer_ms`: markouts, volatility, risk checks, hedging,
//!   quoting;
//! - [`Desk::command`]: operator commands.
//!
//! Outputs are pulled by the caller: [`Desk::drain_actions`] (cancels sorted first),
//! [`Desk::drain_journal`], [`Desk::drain_resync`] and [`Desk::snapshot`]. The desk does no I/O
//! and reads no clock: time is always passed in, so replay is exact.

pub mod early;
pub mod pair;
mod snapshot;
pub mod types;

pub use pair::PairState;
pub use types::{Command, DeskSnapshot, JournalEntry, LogLine};

use early::BurstRule;
use mm_analytics::fill_journal::edge_bps;
use mm_analytics::{FillRecord, MarkoutResult, MarkoutTracker, PnlPoint, RoundTrip, SessionStats};
use mm_core::config::Config;
use mm_core::{
    ExecEvent, FeedState, Fill, Instrument, InstrumentId, Liquidity, MarketEvent, Nanos, OrdType,
    OrderAction, OrderReason, OrderRequest, Px, Qty, RejectReason, Side, Venue,
};
use mm_hedger::{HedgeDecision, HedgeInputs};
use mm_oms::{ExecOutcome, HEDGE_LEVEL, LatencyStats, Oms, OmsReject, Slot};
use mm_risk::{
    DeskState, ErrorRateWindow, Exposure, GateCtx, GateLimits, PnlBook, RiskEvent, Severity,
    StressReport, check_order, sides_allowed_by_delta, stress_test,
};
use mm_strategy::{
    DiffOp, MAX_LEVELS, QuoteInputs, QuoteParams, QuoteSet, RefSource, Regime, RegimeInputs,
    compute_quotes, diff_side, px_threshold_ticks,
};
use std::collections::{HashMap, VecDeque};

const RECENT: usize = 200;
const SEC: i64 = 1_000_000_000;

/// Early-warning settings resolved once, and its counters.
struct EarlyWarning {
    on: bool,
    burst_on: bool,
    leader_window: Nanos,
    leader_move_bps: f64,
    hold: Nanos,
    rule: BurstRule,
    leader_alerts: u64,
    burst_alerts: u64,
}

impl EarlyWarning {
    fn new(cfg: &Config) -> Self {
        let e = &cfg.early_warning;
        let ms = |v: u64| Nanos(v as i64 * 1_000_000);
        EarlyWarning {
            on: e.enabled,
            burst_on: e.burst_enabled,
            leader_window: ms(e.leader_window_ms),
            leader_move_bps: e.leader_move_bps,
            hold: ms(e.hold_ms),
            rule: BurstRule {
                window: ms(e.burst_window_ms),
                mult: e.burst_mult,
                min_usd: e.burst_min_usd,
                side_share: e.burst_side_share,
            },
            leader_alerts: 0,
            burst_alerts: 0,
        }
    }
}

pub struct Desk {
    pub cfg: Config,
    ew: EarlyWarning,
    source: String,
    params: QuoteParams,
    limits: GateLimits,
    pub pairs: Vec<PairState>,
    by_inst: HashMap<InstrumentId, u16>,
    /// Last book or trade event for any of our OKX instruments (feed liveness).
    last_feed_ns: Nanos,
    /// Consecutive reconciliation passes that disagreed with the venue.
    reconcile_strikes: u8,
    pub oms: Oms,
    pnl: PnlBook,
    markouts: MarkoutTracker,
    pub stats: SessionStats,
    state: DeskState,
    loss_budget_breached: bool,
    venue_paused_until: Nanos,
    err_window: ErrorRateWindow,
    ack_timeouts_consec: u32,
    clock_offset_ms: f64,
    trading_link_up: bool,
    actions: Vec<OrderAction>,
    journal: Vec<JournalEntry>,
    resync: Vec<InstrumentId>,
    events: VecDeque<LogLine>,
    fills_recent: VecDeque<FillRecord>,
    trips_recent: VecDeque<RoundTrip>,
    next_fill_id: u64,
    hedge_pair: Option<u16>,
    gross_usd: f64,
    net_delta: f64,
    stress: StressReport,
    gross_widen: bool,
    next_second: Nanos,
    next_pctl: Nanos,
    next_minute: Nanos,
    last_reconcile: Nanos,
    reconcile_clean: bool,
    markout_buf: Vec<MarkoutResult>,
    pub decision_us: LatencyStats,
    last_orders_sent: u64,
    orders_per_s: f64,
    throttle: HashMap<&'static str, Nanos>,
}

impl Desk {
    /// `carried_pnl`: net P&L of earlier runs from the journal (loss budget is cumulative).
    pub fn new(cfg: Config, source: &str, epoch_ms: u64, carried_pnl: f64, now: Nanos) -> Desk {
        let capital = cfg.capital_usd;
        let limits = GateLimits {
            max_order_usd: cfg.risk.max_order_frac * capital,
            max_leverage: cfg.risk.max_leverage,
            net_alt_delta_usd: cfg.portfolio.net_alt_delta_frac * capital,
            max_clock_offset_ms: cfg.risk.max_clock_offset_ms as f64,
        };
        let mut params = QuoteParams::from_cfg(&cfg.quoting);
        params.max_order_usd = limits.max_order_usd;
        Desk {
            ew: EarlyWarning::new(&cfg),
            params,
            oms: Oms::new(
                &cfg.engine.strategy_tag,
                epoch_ms,
                &cfg.venues.okx.rate_limits,
            ),
            pnl: PnlBook::new(capital, carried_pnl, now),
            markouts: MarkoutTracker::new(&cfg.analytics.markout_horizons_ms),
            limits,
            source: source.to_owned(),
            pairs: Vec::new(),
            by_inst: HashMap::new(),
            stats: SessionStats::default(),
            state: DeskState::Running,
            loss_budget_breached: false,
            venue_paused_until: Nanos(0),
            err_window: ErrorRateWindow::default(),
            ack_timeouts_consec: 0,
            clock_offset_ms: 0.0,
            trading_link_up: true,
            actions: Vec::with_capacity(256),
            journal: Vec::with_capacity(256),
            resync: Vec::new(),
            events: VecDeque::with_capacity(RECENT),
            fills_recent: VecDeque::with_capacity(RECENT),
            trips_recent: VecDeque::with_capacity(RECENT),
            next_fill_id: (epoch_ms % 1_000_000_000) * 1_000_000,
            hedge_pair: None,
            gross_usd: 0.0,
            net_delta: 0.0,
            stress: StressReport::default(),
            gross_widen: false,
            next_second: now,
            next_pctl: now,
            next_minute: now,
            last_reconcile: Nanos(0),
            reconcile_clean: true,
            markout_buf: Vec::with_capacity(64),
            decision_us: LatencyStats::default(),
            last_orders_sent: 0,
            orders_per_s: 0.0,
            throttle: HashMap::new(),
            cfg,
            last_feed_ns: now,
            reconcile_strikes: 0,
        }
    }

    /// Register an instrument. `has_ref`: a reference venue maps to it. The configured
    /// `portfolio.hedge_instrument` becomes the hedge pair (never quoted).
    pub fn add_pair(&mut self, inst: Instrument, has_ref: bool) -> u16 {
        if let Some(i) = self.by_inst.get(&inst.id) {
            return *i;
        }
        let idx = self.oms.add_pair(inst.id);
        let is_hedge = inst.id.symbol.as_str() == self.cfg.portfolio.hedge_instrument;
        if is_hedge {
            self.hedge_pair = Some(idx);
        }
        self.by_inst.insert(inst.id, idx);
        self.pairs
            .push(PairState::new(inst, idx, &self.cfg, has_ref, is_hedge));
        self.markouts.ensure_pairs(self.pairs.len());
        let n = self.pairs.len();
        self.pnl.ensure_pairs(n, |_| 0.0);
        idx
    }

    pub fn pair_of(&self, inst: &InstrumentId) -> Option<u16> {
        self.by_inst.get(inst).copied()
    }

    pub fn state(&self) -> &DeskState {
        &self.state
    }

    pub fn set_clock_offset_ms(&mut self, ms: f64, now: Nanos) {
        let was_bad = self.clock_offset_ms.abs() > self.limits.max_clock_offset_ms;
        self.clock_offset_ms = ms;
        let bad = ms.abs() > self.limits.max_clock_offset_ms;
        if bad && !was_bad {
            self.risk(
                now,
                Severity::Critical,
                "clock_drift",
                "okx",
                format!("clock offset to OKX is {ms:.0} ms"),
                "no new orders until the clock is back within max_clock_offset_ms",
            );
        }
    }

    /// Private / trade WebSocket up or down (§5.8 disconnect trigger).
    pub fn set_trading_link(&mut self, up: bool, now: Nanos) {
        if up == self.trading_link_up {
            return;
        }
        self.trading_link_up = up;
        if up {
            self.log(
                now,
                Severity::Info,
                "okx",
                "trading connection restored; quoting resumes",
            );
        } else {
            self.risk(
                now,
                Severity::Critical,
                "disconnect",
                "okx",
                "private or trade WebSocket down".into(),
                "pulled all quotes (venue cancel-on-disconnect is the backstop)",
            );
            self.cancel_everything(now);
        }
    }

    // ------------------------------------------------------------------ market data

    pub fn on_market(&mut self, ev: &MarketEvent, now: Nanos) {
        match ev {
            MarketEvent::Book(u) => {
                let Some(&p) = self.by_inst.get(&u.inst) else {
                    return;
                };
                self.last_feed_ns = now;
                let (ew_on, ew_win) = (self.ew.on, self.ew.leader_window);
                let mut lead_move = 0.0;
                let ps = &mut self.pairs[p as usize];
                if let Err(e) = ps.book.apply(u) {
                    if e.is_fatal() {
                        ps.book.invalidate();
                        ps.fv.clear_local();
                        self.resync.push(u.inst);
                    }
                    return;
                }
                if let (Some(mid), Some(micro)) = (ps.mid(), ps.micro()) {
                    ps.fv.on_local(mid, micro, now);
                    ps.lead_lag.on_local(mid, now);
                    ps.pos.mark = mid;
                    if ew_on && ps.is_leader {
                        lead_move = ps.leader.on_mid(mid, now, ew_win);
                    }
                }
                if lead_move.abs() >= self.ew.leader_move_bps {
                    self.leader_alert(lead_move < 0.0, now);
                }
            }
            MarketEvent::Ref(q) => {
                let Some(&p) = self.by_inst.get(&q.inst) else {
                    return;
                };
                let src = match q.ref_venue {
                    Venue::Binance => RefSource::Binance,
                    Venue::Bybit => RefSource::Bybit,
                    _ => return,
                };
                let ps = &mut self.pairs[p as usize];
                ps.fv.on_ref(src, q.mid(), now);
                if src == RefSource::Binance
                    && let Some(m) = ps.mid()
                {
                    ps.lead_lag.on_lead(q.mid(), m, now);
                }
            }
            MarketEvent::Status(s) => {
                if let Some(inst) = s.inst
                    && let Some(&p) = self.by_inst.get(&inst)
                    && s.state != FeedState::Connected
                    && s.venue == Venue::Okx
                {
                    let ps = &mut self.pairs[p as usize];
                    ps.book.invalidate();
                    ps.fv.clear_local();
                }
            }
            MarketEvent::Trade(t) => {
                let Some(&p) = self.by_inst.get(&t.inst) else {
                    return;
                };
                self.last_feed_ns = now;
                if !self.ew.on || !self.ew.burst_on {
                    return;
                }
                let (rule, hold) = (self.ew.rule, self.ew.hold);
                let ps = &mut self.pairs[p as usize];
                if ps.is_hedge {
                    return;
                }
                let usd = ps.inst.notional(t.px, t.qty);
                if let Some(taker) = ps.flow.on_trade(t.taker_side, usd, now, rule) {
                    // Aggressive selling runs over our bids; aggressive buying over our asks.
                    let slot = match taker {
                        Side::Sell => &mut ps.pull_bid_until,
                        Side::Buy => &mut ps.pull_ask_until,
                    };
                    if *slot <= now {
                        self.ew.burst_alerts += 1;
                    }
                    *slot = (*slot).max(now.saturating_add(hold));
                }
            }
            MarketEvent::RefTrade(_) => {}
        }
    }

    // ------------------------------------------------------------------ executions

    pub fn on_exec(&mut self, ev: &ExecEvent, now: Nanos) {
        match self.oms.on_exec(ev, now) {
            ExecOutcome::Acked { ack_us, .. } => {
                self.err_window.record(now, false);
                self.ack_timeouts_consec = 0;
                if ack_us > self.cfg.risk.max_ack_ms * 1000 {
                    self.pause_venue(
                        now,
                        30,
                        "slow_ack",
                        format!("order ack took {} ms", ack_us / 1000),
                    );
                }
            }
            ExecOutcome::Rejected { rec, reason } => {
                self.err_window.record(now, reason.is_error());
                if reason == RejectReason::PostOnlyCross {
                    self.stats.post_only_rejects += 1;
                } else {
                    self.stats.other_rejects += 1;
                    if self.throttled("reject", now, 5) {
                        self.log(
                            now,
                            Severity::Warn,
                            "oms",
                            &format!(
                                "order {} on {} rejected ({reason:?})",
                                rec.req.cl_ord_id, rec.req.inst
                            ),
                        );
                    }
                }
            }
            ExecOutcome::Filled { fill, rec, .. } => {
                let quote_age_ms = rec
                    .ack_ts
                    .map(|t| (fill.recv_ts.0 - t.0) as f64 / 1e6)
                    .unwrap_or(0.0);
                let ack_us = rec
                    .ack_ts
                    .map(|t| ((t.0 - rec.sent_ts.0).max(0) / 1000) as u64);
                self.book_fill(&fill, rec.req.reason, quote_age_ms, ack_us, now);
            }
            ExecOutcome::Unknown { fill: Some(fill) } => {
                self.risk(
                    now,
                    Severity::Critical,
                    "unknown_fill",
                    fill.inst.symbol.as_str(),
                    format!("fill for unknown order {}", fill.cl_ord_id),
                    "booked the fill; reconciliation will verify the position",
                );
                self.book_fill(&fill, OrderReason::Manual, 0.0, None, now);
            }
            ExecOutcome::Unknown { fill: None }
            | ExecOutcome::Ignored
            | ExecOutcome::Cancelled { .. }
            | ExecOutcome::Amended { .. }
            | ExecOutcome::ChangeRefused { .. } => {}
        }
    }

    fn book_fill(
        &mut self,
        fill: &Fill,
        reason: OrderReason,
        quote_age_ms: f64,
        ack_us: Option<u64>,
        now: Nanos,
    ) {
        let Some(&p) = self.by_inst.get(&fill.inst) else {
            return;
        };
        let pi = p as usize;
        let ps = &mut self.pairs[pi];
        let px = ps.inst.px_f64(fill.px);
        let base = fill.qty.0 as f64 * ps.inst.base_per_lot_f64();
        let notional = px * base;
        let mid = ps.mid().unwrap_or(px);
        let fv = ps.last_fv.map(|f| f.fair_value).unwrap_or(mid);
        let inv_before = ps.pos.base;
        ps.pos
            .apply_fill(fill.side, px, base, fill.fee, fill.liquidity, now);
        ps.pos_lots += fill.side.sign() * fill.qty.0;
        if mid > 0.0 {
            ps.pos.mark = mid;
        }
        let edge = edge_bps(fill.side, px, mid);
        let edge_usd = edge * notional / 1e4;
        match fill.liquidity {
            Liquidity::Maker => {
                ps.maker_edge_usd += edge_usd;
                ps.maker_fills += 1;
                ps.maker_fees += fill.fee;
                self.stats.maker_fills += 1;
                self.stats.maker_volume_usd += notional;
                self.stats.spread_income_usd += edge_usd;
            }
            Liquidity::Taker => {
                ps.taker_edge_usd += edge_usd;
                ps.taker_fees += fill.fee;
            }
        }
        self.stats.fills += 1;
        self.stats.volume_usd += notional;
        let sym = ps.inst.id.symbol.as_str().to_owned();
        let trip = ps
            .rt
            .on_fill(&sym, fill.side, px, base, fill.fee, reason, now);
        let regime = ps.regime.regime().as_str().to_owned();
        let inv_after = ps.pos.base;
        let id = self.next_fill_id;
        self.next_fill_id += 1;
        self.markouts.on_fill(id, p, fill.side, mid, notional, now);
        let rec = FillRecord {
            id,
            ts_ns: fill.recv_ts.0,
            exch_ts_ns: fill.exch_ts.0,
            source: self.source.clone(),
            venue: fill.inst.venue.to_string(),
            inst: sym,
            side: fill.side,
            px,
            qty_base: base,
            notional,
            liquidity: fill.liquidity,
            fee: fill.fee,
            reason,
            mid_at_fill: mid,
            fair_value: fv,
            edge_bps: edge,
            edge_fv_bps: edge_bps(fill.side, px, fv),
            inv_before,
            inv_after,
            regime,
            quote_age_ms,
            ack_latency_us: ack_us,
            cl_ord_id: fill.cl_ord_id.to_string(),
            markouts: vec![None; mm_analytics::N_HORIZONS],
        };
        if self.fills_recent.len() >= RECENT {
            self.fills_recent.pop_front();
        }
        self.fills_recent.push_back(rec.clone());
        self.journal.push(JournalEntry::Fill(rec));
        if let Some(t) = trip {
            self.stats.round_trips += 1;
            self.stats.hold_ms_sum += t.hold_ms;
            if self.trips_recent.len() >= RECENT {
                self.trips_recent.pop_front();
            }
            self.trips_recent.push_back(t.clone());
            self.journal.push(JournalEntry::RoundTrip(t));
        }
    }

    // ------------------------------------------------------------------ timer

    pub fn on_timer(&mut self, now: Nanos) {
        self.resolve_markouts(now);
        if now >= self.next_second {
            self.next_second = Nanos(now.0 - now.0.rem_euclid(SEC) + SEC);
            let sent = self.oms.sent_orders + self.oms.sent_cancels + self.oms.sent_amends;
            self.orders_per_s = (sent - self.last_orders_sent) as f64;
            self.last_orders_sent = sent;
            let refresh = now >= self.next_pctl;
            if refresh {
                self.next_pctl = Nanos(now.0 + 10 * SEC);
            }
            let pct = self.cfg.regimes.elevated_vol_percentile;
            for ps in &mut self.pairs {
                if let Some(f) = ps.fv.compute(now) {
                    ps.vol.sample(f.fair_value, now);
                }
                if refresh {
                    ps.vol.refresh_percentile(pct);
                }
            }
            self.risk_checks(now);
        }
        if now >= self.next_minute {
            self.next_minute = Nanos(now.0 - now.0.rem_euclid(60 * SEC) + 60 * SEC);
            let net = self.session_net();
            self.stats.push_point(PnlPoint {
                ts_ms: now.0 / 1_000_000,
                net,
                spread_income: self.stats.spread_income_usd,
            });
        }
        self.portfolio(now);
        for p in 0..self.pairs.len() {
            self.update_pair(p, now);
            self.hedge(p, now);
            if !self.pairs[p].is_hedge {
                self.quote(p, now);
            }
        }
    }

    fn resolve_markouts(&mut self, now: Nanos) {
        let mut buf = std::mem::take(&mut self.markout_buf);
        buf.clear();
        let pairs = &self.pairs;
        self.markouts.resolve(
            now,
            |p| pairs.get(p as usize).and_then(|s| s.mid()),
            &mut buf,
        );
        let headline = self.markouts.headline();
        for r in &buf {
            if r.horizon == headline {
                self.stats.markout5_usd += r.usd;
            }
            if let Some(f) = self
                .fills_recent
                .iter_mut()
                .rev()
                .find(|f| f.id == r.fill_id)
                && let Some(m) = f.markouts.get_mut(r.horizon)
            {
                *m = Some(r.bps);
            }
            self.journal.push(JournalEntry::Markout {
                fill_id: r.fill_id,
                horizon: r.horizon,
                bps: r.bps,
            });
        }
        self.markout_buf = buf;
    }

    fn session_net(&self) -> f64 {
        self.pairs.iter().map(|p| p.pos.net()).sum()
    }

    /// A leader moved fast: pull the side of every quoted pair the move runs into (bids on a
    /// drop, asks on a rise) for `hold`.
    fn leader_alert(&mut self, down: bool, now: Nanos) {
        let until = now.saturating_add(self.ew.hold);
        let mut fresh = false;
        for ps in &mut self.pairs {
            if ps.is_hedge {
                continue;
            }
            let slot = if down {
                &mut ps.pull_bid_until
            } else {
                &mut ps.pull_ask_until
            };
            fresh |= *slot <= now;
            *slot = (*slot).max(until);
        }
        if fresh {
            self.ew.leader_alerts += 1;
        }
    }

    fn update_pair(&mut self, p: usize, now: Nanos) {
        let stale_ns = self.cfg.risk.stale_book_ms as i64 * 1_000_000;
        let ps = &mut self.pairs[p];
        ps.last_fv = ps.fv.compute(now);
        let f = ps.last_fv;
        let inputs = RegimeInputs {
            sigma_bps: ps.vol.sigma_bps(),
            sigma_pctl: ps.vol.percentile(),
            last_return_bps: ps.vol.last_return_bps(),
            ref_stale: f.is_some_and(|f| f.ref_stale),
            divergence: f.map(|f| f.divergence).unwrap_or(0.0),
        };
        let (regime, changed) = ps.regime.update(&inputs, now);
        let reason = ps.regime.reason();
        let sym = ps.inst.id.symbol.as_str().to_owned();
        // OKX pushes a book only when it changes, so a quiet book is not a dead one. Stale means
        // the feed itself went quiet (or the book is invalid); a book unchanged for 60× the
        // threshold is pulled regardless, as a backstop.
        let feed_quiet = now.saturating_sub(self.last_feed_ns) > Nanos(stale_ns);
        let stale = !ps.book.is_live()
            || (feed_quiet && ps.book.is_stale(now, Nanos(stale_ns)))
            || ps.book.is_stale(now, Nanos(stale_ns.saturating_mul(60)));
        let was_stale = ps.stale_pulled;
        ps.stale_pulled = stale;
        if changed && regime == Regime::Extreme && !ps.is_hedge {
            self.risk(
                now,
                Severity::Warn,
                "extreme_regime",
                &sym,
                format!("{sym}: extreme regime ({reason})"),
                "pulled the pair's quotes, hedging to flat, cooling off",
            );
        }
        if stale && !was_stale && !self.pairs[p].is_hedge && self.pairs[p].state != "PULLED" {
            self.risk(
                now,
                Severity::Warn,
                "stale_book",
                &sym,
                format!(
                    "{sym}: no book update for {} ms",
                    self.cfg.risk.stale_book_ms
                ),
                "pulled the pair's quotes until data returns",
            );
        }
        if let Some(until) = self.pairs[p].disabled_until
            && now >= until
        {
            self.pairs[p].disabled_until = None;
            self.log(
                now,
                Severity::Info,
                &sym,
                "daily-loss disable expired (new UTC day)",
            );
        }
    }

    /// Why a pair may not quote right now, if anything.
    fn block_reason(&self, p: usize, now: Nanos) -> Option<&'static str> {
        let ps = &self.pairs[p];
        if !self.state.quoting_allowed() {
            return Some(match self.state {
                DeskState::QuotingOff => "quoting switched off",
                _ => "desk halted",
            });
        }
        if !self.trading_link_up {
            return Some("trading connection down");
        }
        if now < self.venue_paused_until {
            return Some("venue paused");
        }
        if self.clock_offset_ms.abs() > self.limits.max_clock_offset_ms {
            return Some("clock offset too large");
        }
        if ps.operator_paused {
            return Some("paused by operator");
        }
        if ps.auto_dropped {
            return Some("auto-dropped: adverse selection above spread income");
        }
        if ps.disabled_until.is_some() {
            return Some("pair daily loss limit: disabled until 00:00 UTC");
        }
        if ps.flatten {
            return Some("flattening");
        }
        if ps.stale_pulled {
            return Some("book stale or resyncing");
        }
        if ps.regime.regime() == Regime::Extreme {
            return Some("extreme regime");
        }
        if ps.last_fv.is_none() {
            return Some("no fair value");
        }
        None
    }

    fn quote(&mut self, p: usize, now: Nanos) {
        if let Some(why) = self.block_reason(p, now) {
            self.cancel_quotes(p, now);
            let ps = &mut self.pairs[p];
            ps.state = "PULLED";
            ps.note = why;
            ps.quote = QuoteSet::default();
            return;
        }
        let ps = &self.pairs[p];
        let Some(f) = ps.last_fv else {
            return;
        };
        let mut mult = match ps.regime.regime() {
            Regime::Elevated => self.cfg.regimes.elevated_spread_mult,
            _ => 1.0,
        };
        if self.gross_widen {
            mult *= 2.0;
        }
        if !ps.fv.has_mapping() {
            mult *= self.cfg.fair_value.no_ref_spread_mult;
        }
        let (delta_bid, delta_ask) =
            sides_allowed_by_delta(self.net_delta, self.limits.net_alt_delta_usd);
        let equity = self.pnl.equity(self.session_net());
        let lev_ok = equity > 0.0 && self.gross_usd / equity < self.limits.max_leverage;
        let long = ps.pos.base > 0.0;
        let short = ps.pos.base < 0.0;
        let ew_bid = now < ps.pull_bid_until;
        let ew_ask = now < ps.pull_ask_until;
        let inputs = QuoteInputs {
            fair_value: f.fair_value,
            sigma_bps: ps.vol.sigma_bps(),
            toxicity_bps: self.markouts.toxicity(ps.idx),
            inventory_base: ps.pos.base,
            pair_limit_usd: ps.limit_usd,
            maker_fee_bps: ps.maker_fee_bps,
            spread_mult: mult,
            size_mult: 1.0,
            best_bid: ps.book.best_bid().map(|l| l.px),
            best_ask: ps.book.best_ask().map(|l| l.px),
            allow_bid: delta_bid && (lev_ok || short) && !ew_bid,
            allow_ask: delta_ask && (lev_ok || long) && !ew_ask,
        };
        let target = compute_quotes(&ps.inst, &self.params, &inputs);
        let mut thr = [1i64; MAX_LEVELS];
        for (lvl, t) in thr.iter_mut().enumerate() {
            *t = px_threshold_ticks(
                self.cfg.quoting.requote_frac_of_half_spread,
                target.half_spread_bps + lvl as f64 * self.params.level_spacing_bps,
                f.fair_value,
                ps.tick(),
            );
        }
        let idx = ps.idx;
        let mut ops: [Vec<DiffOp>; 2] = [Vec::new(), Vec::new()];
        for (k, side) in [Side::Buy, Side::Sell].into_iter().enumerate() {
            let working = self.oms.working(idx, side);
            let tgt = match side {
                Side::Buy => &target.bids,
                Side::Sell => &target.asks,
            };
            diff_side(&working, tgt, side, &thr, |op| ops[k].push(op));
        }
        for (k, side) in [Side::Buy, Side::Sell].into_iter().enumerate() {
            for op in &ops[k] {
                match *op {
                    DiffOp::Cancel { cl_ord_id, .. } => self.send_cancel(cl_ord_id, now),
                    DiffOp::Reprice {
                        cl_ord_id, px, qty, ..
                    } => {
                        if !self.amend_passes_gate(p, cl_ord_id, Some(px), qty, now) {
                            self.send_cancel(cl_ord_id, now);
                            continue;
                        }
                        if let Ok(inst) = self.oms.admit_amend(cl_ord_id, now) {
                            self.actions.push(OrderAction::Amend {
                                inst,
                                cl_ord_id,
                                new_px: Some(px),
                                new_qty: Some(qty),
                            });
                        }
                    }
                    DiffOp::Amend { cl_ord_id, qty, .. } => {
                        if !self.amend_passes_gate(p, cl_ord_id, None, qty, now) {
                            continue;
                        }
                        if let Ok(inst) = self.oms.admit_amend(cl_ord_id, now) {
                            self.actions.push(OrderAction::Amend {
                                inst,
                                cl_ord_id,
                                new_px: None,
                                new_qty: Some(qty),
                            });
                        }
                    }
                    DiffOp::Place { level, px, qty } => {
                        self.place(
                            p,
                            Some(Slot {
                                pair: idx,
                                side,
                                level: level as u8,
                            }),
                            side,
                            OrdType::PostOnly,
                            Some(px),
                            qty,
                            false,
                            OrderReason::Quote,
                            now,
                        );
                    }
                }
            }
        }
        let has_b = target.bids.iter().any(Option::is_some);
        let has_a = target.asks.iter().any(Option::is_some);
        let ps = &mut self.pairs[p];
        ps.state = match (has_b, has_a) {
            (true, true) => "QUOTING",
            (false, false) => "PULLED",
            _ => "ONE-SIDED",
        };
        ps.note = if (ew_bid && !has_b) || (ew_ask && !has_a) {
            "early warning: side pulled"
        } else if !has_b {
            target.bid_note
        } else if !has_a {
            target.ask_note
        } else {
            ""
        };
        ps.quote = target;
    }

    fn cancel_quotes(&mut self, p: usize, now: Nanos) {
        let idx = self.pairs[p].idx;
        for side in [Side::Buy, Side::Sell] {
            for w in self.oms.working(idx, side).into_iter().flatten() {
                if !w.pending {
                    self.send_cancel(w.cl_ord_id, now);
                }
            }
        }
    }

    fn send_cancel(&mut self, id: mm_core::ClOrdId, now: Nanos) {
        match self.oms.admit_cancel(id, now) {
            Ok(inst) => self.actions.push(OrderAction::Cancel {
                inst,
                cl_ord_id: id,
            }),
            Err(OmsReject::RateLimited) => {
                if self.throttled("cancel_rate", now, 10) {
                    self.log(
                        now,
                        Severity::Warn,
                        "oms",
                        "cancel rate limit reached locally",
                    );
                }
            }
            Err(_) => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        &mut self,
        p: usize,
        slot: Option<Slot>,
        side: Side,
        ord_type: OrdType,
        px: Option<Px>,
        qty: Qty,
        reduce_only: bool,
        reason: OrderReason,
        now: Nanos,
    ) -> bool {
        let idx = self.pairs[p].idx;
        let Some(id) = self.oms.next_id(idx) else {
            return false;
        };
        let req = OrderRequest {
            cl_ord_id: id,
            inst: self.pairs[p].inst.id,
            side,
            ord_type,
            px,
            qty,
            reduce_only,
            reason,
        };
        let ctx = self.gate_ctx(p, side, now);
        if let Err(r) = check_order(&req, &self.pairs[p].inst, &self.limits, &ctx) {
            if self.throttled(r.as_str(), now, 30) {
                let sym = self.pairs[p].inst.id.symbol.as_str().to_owned();
                self.log(
                    now,
                    Severity::Info,
                    "risk",
                    &format!("{sym}: order refused by the risk gate: {}", r.as_str()),
                );
            }
            return false;
        }
        match self.oms.admit_place(req, slot, now) {
            Ok(()) => {
                self.actions.push(OrderAction::Place(req));
                true
            }
            Err(OmsReject::RateLimited) => {
                if self.throttled("place_rate", now, 10) {
                    self.log(
                        now,
                        Severity::Warn,
                        "oms",
                        "order rate limit reached locally; order not sent",
                    );
                }
                false
            }
            Err(_) => false,
        }
    }

    /// An amend is a new order as far as risk is concerned: check the amended order through
    /// the gate, counting the other open orders but not this one's current size.
    fn amend_passes_gate(
        &mut self,
        p: usize,
        id: mm_core::ClOrdId,
        px: Option<Px>,
        qty: Qty,
        now: Nanos,
    ) -> bool {
        let Some(rec) = self.oms.get(&id).copied() else {
            return false;
        };
        let mut req = rec.req;
        req.px = px.or(rec.px);
        req.qty = Qty(qty.0 - rec.filled.0.min(qty.0));
        if req.qty.0 <= 0 {
            return false;
        }
        let mut ctx = self.gate_ctx(p, req.side, now);
        ctx.open_same_side_base -= rec.leaves.0 as f64 * self.pairs[p].inst.base_per_lot_f64();
        check_order(&req, &self.pairs[p].inst, &self.limits, &ctx).is_ok()
    }

    fn gate_ctx(&self, p: usize, side: Side, now: Nanos) -> GateCtx {
        let ps = &self.pairs[p];
        let bpl = ps.inst.base_per_lot_f64();
        GateCtx {
            mark_px: ps.mark(),
            position_base: ps.pos.base,
            open_same_side_base: self.oms.open_lots(&ps.inst.id, side) as f64 * bpl,
            pair_limit_usd: ps.limit_usd,
            equity_usd: self.pnl.equity(self.session_net()),
            gross_usd: self.gross_usd,
            net_alt_delta_usd: self.net_delta,
            beta: ps.beta,
            is_alt: !ps.is_hedge,
            clock_offset_ms: self.clock_offset_ms,
            desk_halted: self.state.halted() || matches!(self.state, DeskState::QuotingOff),
            pair_disabled: ps.operator_paused || ps.auto_dropped || ps.disabled_until.is_some(),
            venue_paused: now < self.venue_paused_until || !self.trading_link_up,
        }
    }

    // ------------------------------------------------------------------ hedging

    fn hedge(&mut self, p: usize, now: Nanos) {
        let ps = &self.pairs[p];
        if ps.is_hedge {
            return; // the portfolio hedge is managed in `portfolio`
        }
        let flatten = ps.flatten || matches!(self.state, DeskState::Flatten(_));
        let inputs = HedgeInputs {
            position_lots: ps.pos_lots,
            position_base: ps.pos.base,
            mark: ps.mark(),
            limit_usd: ps.limit_usd,
            age_secs: ps.pos.age_secs(now),
            extreme: ps.regime.regime() == Regime::Extreme,
            flatten,
            best_bid: ps.book.best_bid().map(|l| l.px),
            best_ask: ps.book.best_ask().map(|l| l.px),
            max_chunk_usd: self.limits.max_order_usd * 4.0,
            ioc_band_bps: 15.0,
        };
        let d = mm_hedger::decide(&ps.inst, &self.cfg.hedging, &inputs);
        if flatten && ps.pos_lots == 0 && ps.flatten {
            self.pairs[p].flatten = false;
        }
        self.apply_hedge(p, d, now);
    }

    fn apply_hedge(&mut self, p: usize, d: HedgeDecision, now: Nanos) {
        let idx = self.pairs[p].idx;
        let slot = |side| Slot {
            pair: idx,
            side,
            level: HEDGE_LEVEL,
        };
        let working: Vec<(Side, mm_oms::OrderRec)> = [Side::Buy, Side::Sell]
            .into_iter()
            .filter_map(|s| self.oms.hedge_order(idx, s).map(|r| (s, *r)))
            .collect();
        match d {
            HedgeDecision::None => {
                for (_, r) in working {
                    if !r.is_pending() {
                        self.send_cancel(r.req.cl_ord_id, now);
                    }
                }
            }
            HedgeDecision::Passive { side, px, qty } => {
                let mut keep = false;
                for (s, r) in &working {
                    let close = *s == side
                        && r.px == Some(px)
                        && (r.leaves.0 - qty.0).abs() * 4 <= qty.0.max(1);
                    if close || r.is_pending() {
                        keep |= *s == side;
                    } else {
                        self.send_cancel(r.req.cl_ord_id, now);
                    }
                }
                if !keep {
                    self.place(
                        p,
                        Some(slot(side)),
                        side,
                        OrdType::PostOnly,
                        Some(px),
                        qty,
                        true,
                        OrderReason::PassiveHedge,
                        now,
                    );
                }
            }
            HedgeDecision::Aggressive { side, px, qty, why } => {
                for (s, r) in &working {
                    if *s == side && r.req.ord_type == OrdType::Ioc {
                        return; // one IOC in flight at a time
                    }
                    if !r.is_pending() {
                        self.send_cancel(r.req.cl_ord_id, now);
                    }
                }
                if now.0 - self.pairs[p].last_aggr.0 < 250_000_000 {
                    return;
                }
                self.pairs[p].last_aggr = now;
                let reason = if self.pairs[p].flatten || matches!(self.state, DeskState::Flatten(_))
                {
                    OrderReason::KillSwitchFlatten
                } else {
                    OrderReason::AggressiveHedge
                };
                if self.place(
                    p,
                    Some(slot(side)),
                    side,
                    OrdType::Ioc,
                    Some(px),
                    qty,
                    true,
                    reason,
                    now,
                ) && self.throttled("aggr_log", now, 5)
                {
                    let sym = self.pairs[p].inst.id.symbol.as_str().to_owned();
                    self.log(
                        now,
                        Severity::Info,
                        "hedger",
                        &format!("{sym}: aggressive {} hedge ({why})", side),
                    );
                }
            }
        }
    }

    /// Net alt delta, gross inventory, stress test and the BTC portfolio hedge.
    fn portfolio(&mut self, now: Nanos) {
        let mut alts: Vec<Exposure> = Vec::with_capacity(self.pairs.len());
        let mut hedge_notional = 0.0;
        let mut gross = 0.0;
        for ps in &self.pairs {
            let n = ps.pos.base * ps.mark();
            gross += n.abs();
            if ps.is_hedge {
                hedge_notional += n;
            } else {
                alts.push(Exposure {
                    notional: n,
                    beta: ps.beta,
                });
            }
        }
        self.gross_usd = gross;
        let pf = &self.cfg.portfolio;
        self.stress = stress_test(
            &alts,
            hedge_notional,
            self.cfg.capital_usd,
            pf.stress_move_frac,
            pf.stress_single_gap_frac,
            pf.stress_warn_frac,
        );
        self.net_delta = self.stress.net_delta_usd;
        let widen = gross > self.cfg.risk.gross_inventory_frac * self.cfg.capital_usd;
        if widen != self.gross_widen {
            self.gross_widen = widen;
            self.log(
                now,
                Severity::Warn,
                "risk",
                if widen {
                    "gross inventory above limit: all spreads widened x2"
                } else {
                    "gross inventory back under limit: spreads normal"
                },
            );
        }
        if self.stress.warn && self.throttled("stress", now, 300) {
            self.log(
                now,
                Severity::Warn,
                "risk",
                &format!(
                    "stress test: worst case loses ${:.0} ({:.1}% of capital)",
                    self.stress.worst_loss,
                    self.stress.worst_frac_of_capital * 100.0
                ),
            );
        }
        let Some(h) = self.hedge_pair.map(|h| h as usize) else {
            return;
        };
        let ps = &self.pairs[h];
        let mark = ps.mark();
        if mark.is_nan() || mark <= 0.0 || ps.stale_pulled {
            return;
        }
        let flatten = matches!(self.state, DeskState::Flatten(_));
        let (trade_usd, aggressive) = if flatten {
            (-hedge_notional, true)
        } else {
            mm_hedger::portfolio_hedge(
                self.net_delta,
                self.limits.net_alt_delta_usd,
                hedge_notional,
            )
        };
        let bpl = ps.inst.base_per_lot_f64();
        let lots = if bpl > 0.0 {
            (trade_usd.abs() / mark / bpl).floor() as i64
        } else {
            0
        };
        let lots = lots.min(((self.limits.max_order_usd * 4.0) / mark / bpl.max(1e-18)) as i64);
        if lots < ps.inst.min_size.0.max(1) {
            self.apply_hedge(h, HedgeDecision::None, now);
            return;
        }
        let side = if trade_usd > 0.0 {
            Side::Buy
        } else {
            Side::Sell
        };
        let (bb, ba) = (
            ps.book.best_bid().map(|l| l.px),
            ps.book.best_ask().map(|l| l.px),
        );
        let d = if aggressive {
            let touch = if side == Side::Buy { ba } else { bb };
            match touch {
                Some(t) => {
                    let band = (ps.inst.px_f64(t) * 0.0015 / ps.tick()).ceil() as i64;
                    let px = if side == Side::Buy {
                        Px(t.0 + band)
                    } else {
                        Px(t.0 - band)
                    };
                    HedgeDecision::Aggressive {
                        side,
                        px,
                        qty: Qty(lots),
                        why: "net alt delta above cap",
                    }
                }
                None => HedgeDecision::None,
            }
        } else {
            match if side == Side::Buy { bb } else { ba } {
                Some(px) => HedgeDecision::Passive {
                    side,
                    px,
                    qty: Qty(lots),
                },
                None => HedgeDecision::None,
            }
        };
        // The hedge leg is not reduce-only when opening; place it through the normal gate
        // (is_alt = false, so the net-delta check does not block it).
        self.apply_portfolio_hedge(h, d, now);
    }

    fn apply_portfolio_hedge(&mut self, h: usize, d: HedgeDecision, now: Nanos) {
        let idx = self.pairs[h].idx;
        let existing = [Side::Buy, Side::Sell]
            .into_iter()
            .find_map(|s| self.oms.hedge_order(idx, s).map(|r| (s, *r)));
        let (side, px, qty, ord_type, reason) = match d {
            HedgeDecision::None => {
                if let Some((_, r)) = existing
                    && !r.is_pending()
                {
                    self.send_cancel(r.req.cl_ord_id, now);
                }
                return;
            }
            HedgeDecision::Passive { side, px, qty } => {
                (side, px, qty, OrdType::PostOnly, OrderReason::PassiveHedge)
            }
            HedgeDecision::Aggressive { side, px, qty, .. } => {
                (side, px, qty, OrdType::Ioc, OrderReason::AggressiveHedge)
            }
        };
        if let Some((s, r)) = existing {
            if r.is_pending() || (s == side && r.px == Some(px) && ord_type == OrdType::PostOnly) {
                return;
            }
            self.send_cancel(r.req.cl_ord_id, now);
            return;
        }
        if ord_type == OrdType::Ioc && now.0 - self.pairs[h].last_aggr.0 < 500_000_000 {
            return;
        }
        if ord_type == OrdType::Ioc {
            self.pairs[h].last_aggr = now;
        }
        let reduce_only = {
            let pos = self.pairs[h].pos_lots;
            (pos > 0 && side == Side::Sell && qty.0 <= pos)
                || (pos < 0 && side == Side::Buy && qty.0 <= -pos)
        };
        self.place(
            h,
            Some(Slot {
                pair: idx,
                side,
                level: HEDGE_LEVEL,
            }),
            side,
            ord_type,
            Some(px),
            qty,
            reduce_only,
            reason,
            now,
        );
    }

    // ------------------------------------------------------------------ risk

    fn risk_checks(&mut self, now: Nanos) {
        let cap = self.cfg.capital_usd;
        let r = self.cfg.risk.clone();
        let nets: Vec<f64> = self.pairs.iter().map(|p| p.pos.net()).collect();
        let session = nets.iter().sum::<f64>();
        let c = self.pnl.check(
            session,
            &nets,
            now,
            r.desk_daily_loss_frac * cap,
            r.max_drawdown_frac * cap,
            r.loss_budget_frac * cap,
        );
        if c.loss_budget_breached && !self.loss_budget_breached {
            self.loss_budget_breached = true;
            self.halt(
                now,
                "loss_budget",
                format!(
                    "cumulative loss ${:.0} reached the loss budget",
                    c.loss_budget_used
                ),
                false,
            );
        } else if c.drawdown_breached && !self.state.halted() {
            self.halt(
                now,
                "max_drawdown",
                format!("drawdown ${:.0} from peak reached the limit", c.drawdown),
                false,
            );
        } else if c.desk_daily_breached && !self.state.halted() {
            self.halt(
                now,
                "desk_daily_loss",
                format!("desk lost ${:.0} today", -c.desk_day_pnl),
                true,
            );
        }
        // Pair daily loss.
        let pair_lim = r.pair_daily_loss_frac * cap;
        let next_midnight = Nanos(now.0 - now.0.rem_euclid(86_400 * SEC) + 86_400 * SEC);
        for (p, net) in nets.iter().enumerate() {
            let day = self.pnl.pair_day_pnl(p, *net);
            if -day >= pair_lim && self.pairs[p].disabled_until.is_none() && !self.pairs[p].is_hedge
            {
                self.pairs[p].disabled_until = Some(next_midnight);
                let sym = self.pairs[p].inst.id.symbol.as_str().to_owned();
                self.risk(
                    now,
                    Severity::Warn,
                    "pair_daily_loss",
                    &sym,
                    format!("{sym} lost ${:.2} today", -day),
                    "pair disabled until 00:00 UTC; inventory left to the hedger",
                );
            }
        }
        // Toxicity auto-drop (per pair, since it was last enabled).
        let h = self.markouts.headline();
        for p in 0..self.pairs.len() {
            let ps = &self.pairs[p];
            if ps.is_hedge || ps.auto_dropped {
                continue;
            }
            let (f0, e0, m0) = ps.tox_base;
            let fills = ps.maker_fills.saturating_sub(f0);
            if fills < r.auto_drop_min_fills {
                continue;
            }
            let mk = self
                .markouts
                .per_pair
                .get(p)
                .map(|s| s.usd[h])
                .unwrap_or(0.0)
                - m0;
            let edge = ps.maker_edge_usd - e0;
            let loss = (-mk).max(0.0);
            if loss > r.auto_drop_markout_ratio * edge.max(0.0) {
                let sym = ps.inst.id.symbol.as_str().to_owned();
                self.pairs[p].auto_dropped = true;
                self.risk(
                    now,
                    Severity::Warn,
                    "toxicity_auto_drop",
                    &sym,
                    format!(
                        "{sym}: 5 s adverse selection ${loss:.2} vs spread income ${edge:.2} over {fills} fills"
                    ),
                    "pair switched off; review, then resume it from the dashboard",
                );
            }
        }
        // Ack timeouts.
        let max_ack = Nanos(r.max_ack_ms as i64 * 1_000_000);
        let n = self.oms.take_ack_timeouts(now, max_ack);
        if n > 0 {
            self.ack_timeouts_consec += n as u32;
            if self.ack_timeouts_consec >= self.cfg.engine.ack_timeouts_max {
                self.ack_timeouts_consec = 0;
                self.pause_venue(
                    now,
                    30,
                    "ack_timeouts",
                    format!("{n} orders without an ack for {} ms", r.max_ack_ms),
                );
            }
        }
        // Reject rate.
        let (orders, errors, rate) = self.err_window.rate(now);
        if orders >= 10
            && rate > self.cfg.engine.order_error_rate_max
            && now >= self.venue_paused_until
        {
            let secs = self.cfg.engine.venue_pause_secs;
            self.pause_venue(
                now,
                secs,
                "order_error_rate",
                format!("{errors} of {orders} orders rejected in 60 s (post-only excluded)"),
            );
        }
    }

    fn pause_venue(&mut self, now: Nanos, secs: u64, trigger: &'static str, msg: String) {
        self.venue_paused_until = Nanos(now.0 + secs as i64 * SEC);
        self.risk(
            now,
            Severity::Critical,
            trigger,
            "okx",
            msg,
            &format!("pulled all quotes on OKX for {secs} s"),
        );
        self.cancel_everything(now);
    }

    fn halt(&mut self, now: Nanos, trigger: &'static str, msg: String, flatten: bool) {
        let action = if flatten {
            "pulled all quotes, flattening inventory; operator resume required"
        } else {
            "pulled all quotes and halted the desk; operator review required"
        };
        self.risk(
            now,
            Severity::Critical,
            trigger,
            "desk",
            msg.clone(),
            action,
        );
        self.state = if flatten {
            DeskState::Flatten(msg)
        } else {
            DeskState::Halted(msg)
        };
        self.cancel_everything(now);
    }

    fn cancel_everything(&mut self, now: Nanos) {
        if self.oms.mark_cancel_all(None, now) > 0 {
            self.actions.push(OrderAction::CancelAll { inst: None });
        }
    }

    /// Compare with the venue's view (§5.4, every `engine.reconcile_secs`). Any disagreement
    /// halts the desk until an operator resumes.
    pub fn reconcile(&mut self, venue: &mm_core::AccountState, now: Nanos) {
        self.last_reconcile = now;
        let ids: Vec<mm_core::ClOrdId> = venue.open_orders.iter().map(|x| x.1).collect();
        let diff = self.oms.reconcile(&ids, now, Nanos(2 * SEC));
        let mut problems: Vec<String> = Vec::new();
        if !diff.local_only.is_empty() {
            problems.push(format!(
                "{} orders open locally but not on OKX",
                diff.local_only.len()
            ));
        }
        if !diff.venue_only.is_empty() {
            problems.push(format!("{} unknown orders on OKX", diff.venue_only.len()));
        }
        for ps in &self.pairs {
            let v = venue
                .positions
                .iter()
                .find(|(i, _)| *i == ps.inst.id)
                .map(|x| x.1)
                .unwrap_or(Qty(0));
            if mm_risk::position_mismatch(Qty(ps.pos_lots), v, 1) {
                problems.push(format!(
                    "{} position local {} vs OKX {} lots",
                    ps.inst.id.symbol, ps.pos_lots, v.0
                ));
            }
        }
        self.reconcile_clean = problems.is_empty();
        // A REST snapshot can race a fill or an ack in flight: one bad pass is only a warning;
        // the same disagreement on the next pass is a real mismatch and halts the desk.
        if problems.is_empty() {
            self.reconcile_strikes = 0;
        } else {
            self.reconcile_strikes = self.reconcile_strikes.saturating_add(1);
            if self.reconcile_strikes >= 2 && !self.state.halted() {
                self.halt(now, "reconciliation", problems.join("; "), false);
            }
        }
    }

    // ------------------------------------------------------------------ commands

    pub fn command(&mut self, cmd: Command, now: Nanos) -> Result<String, String> {
        match cmd {
            Command::Kill => {
                self.risk(
                    now,
                    Severity::Critical,
                    "operator_kill",
                    "desk",
                    "operator kill switch".into(),
                    "pulled all quotes, flattening inventory, stopped",
                );
                self.state = DeskState::Flatten("operator kill switch".into());
                self.actions.push(OrderAction::CancelAll { inst: None });
                self.oms.mark_cancel_all(None, now);
                Ok("kill switch engaged".into())
            }
            Command::CancelAll => {
                self.actions.push(OrderAction::CancelAll { inst: None });
                self.oms.mark_cancel_all(None, now);
                self.log(now, Severity::Warn, "operator", "cancel all orders");
                Ok("cancel-all sent".into())
            }
            Command::FlattenAll => {
                self.state = DeskState::Flatten("operator flatten".into());
                self.cancel_everything(now);
                self.log(now, Severity::Warn, "operator", "flatten all positions");
                Ok("flattening".into())
            }
            Command::FlattenPair(s) => {
                let p = self.find(&s)?;
                self.pairs[p].flatten = true;
                self.log(now, Severity::Warn, "operator", &format!("flatten {s}"));
                Ok(format!("flattening {s}"))
            }
            Command::SetQuoting(on) => {
                if on {
                    if self.state.halted() {
                        return Err("desk is halted: use resume".into());
                    }
                    self.state = DeskState::Running;
                } else if !self.state.halted() {
                    self.state = DeskState::QuotingOff;
                }
                self.log(
                    now,
                    Severity::Info,
                    "operator",
                    if on { "quoting on" } else { "quoting off" },
                );
                Ok(format!("quoting {}", if on { "on" } else { "off" }))
            }
            Command::PausePair(s) => {
                let p = self.find(&s)?;
                self.pairs[p].operator_paused = true;
                self.log(now, Severity::Info, "operator", &format!("paused {s}"));
                Ok(format!("paused {s}"))
            }
            Command::ResumePair(s) => {
                let p = self.find(&s)?;
                self.pairs[p].operator_paused = false;
                if self.pairs[p].auto_dropped {
                    // Start a fresh measurement window from here.
                    let h = self.markouts.headline();
                    let mk = self
                        .markouts
                        .per_pair
                        .get(p)
                        .map(|s| s.usd[h])
                        .unwrap_or(0.0);
                    let ps = &mut self.pairs[p];
                    ps.auto_dropped = false;
                    ps.tox_base = (ps.maker_fills, ps.maker_edge_usd, mk);
                }
                self.log(now, Severity::Info, "operator", &format!("resumed {s}"));
                Ok(format!("resumed {s}"))
            }
            Command::Resume => {
                if self.loss_budget_breached {
                    return Err(
                        "loss budget reached: the desk stays halted until the operator edits risk.loss_budget_frac and restarts"
                            .into(),
                    );
                }
                self.state = DeskState::Running;
                for ps in &mut self.pairs {
                    ps.flatten = false;
                }
                self.log(now, Severity::Warn, "operator", "desk resumed");
                Ok("resumed".into())
            }
        }
    }

    fn find(&self, s: &str) -> Result<usize, String> {
        self.pairs
            .iter()
            .position(|p| p.inst.id.symbol.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| format!("unknown instrument {s}"))
    }

    // ------------------------------------------------------------------ outputs

    /// Actions to send, cancels first (§2A.1).
    pub fn drain_actions(&mut self, out: &mut Vec<OrderAction>) {
        self.actions.sort_by_key(|a| a.priority());
        out.append(&mut self.actions);
    }

    pub fn drain_journal(&mut self, out: &mut Vec<JournalEntry>) {
        out.append(&mut self.journal);
    }

    /// Instruments whose book broke and need a fresh snapshot from the connector.
    pub fn drain_resync(&mut self, out: &mut Vec<InstrumentId>) {
        out.append(&mut self.resync);
    }

    pub fn record_decision_us(&mut self, us: u64, now: Nanos) {
        self.decision_us.record(us, now.0);
    }

    fn throttled(&mut self, key: &'static str, now: Nanos, secs: i64) -> bool {
        match self.throttle.get(key) {
            Some(t) if now.0 - t.0 < secs * SEC => false,
            _ => {
                self.throttle.insert(key, now);
                true
            }
        }
    }

    fn log(&mut self, now: Nanos, severity: Severity, source: &str, msg: &str) {
        if self.events.len() >= RECENT {
            self.events.pop_front();
        }
        self.events.push_back(LogLine {
            ts_ms: now.0 / 1_000_000,
            severity,
            source: source.to_owned(),
            message: msg.to_owned(),
        });
    }

    fn risk(
        &mut self,
        now: Nanos,
        severity: Severity,
        trigger: &'static str,
        scope: &str,
        message: String,
        action: &str,
    ) {
        self.log(now, severity, trigger, &format!("{message} → {action}"));
        self.journal.push(JournalEntry::Risk(RiskEvent {
            ts: now,
            severity,
            trigger,
            scope: scope.to_owned(),
            message,
            action: action.to_owned(),
        }));
    }

    /// Note shown under the depth ladder for a pulled side.
    pub fn side_note(&self, p: usize, side: Side) -> &'static str {
        let q = &self.pairs[p].quote;
        let empty = match side {
            Side::Buy => q.bids.iter().all(Option::is_none),
            Side::Sell => q.asks.iter().all(Option::is_none),
        };
        if !empty {
            return "";
        }
        match side {
            Side::Buy => q.bid_note,
            Side::Sell => q.ask_note,
        }
    }

    pub fn max_levels() -> usize {
        MAX_LEVELS
    }
}

#[cfg(test)]
mod tests;
