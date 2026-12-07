//! Monitor snapshot: everything the dashboard and analysis page show, in one serialisable value.
//! Built at 4 Hz on the engine task; cheap enough not to matter at that rate.

use crate::Desk;
use crate::types::*;
use mm_analytics::Attribution;
use mm_analytics::markouts::hist_edges;
use mm_book::BookSide;
use mm_core::{Nanos, Side};
use mm_risk::DeskState;

fn status(util: f64) -> &'static str {
    if util >= 1.0 {
        "HALT"
    } else if util >= 0.7 {
        "WARN"
    } else {
        "OK"
    }
}

fn row(name: &'static str, value: f64, limit: f64, unit: &'static str) -> LimitRow {
    let util = if limit > 0.0 { value / limit } else { 0.0 };
    LimitRow {
        name,
        value,
        limit,
        util,
        status: status(util),
        unit,
    }
}

impl Desk {
    pub fn snapshot(&self, now: Nanos) -> DeskSnapshot {
        let cap = self.cfg.capital_usd;
        let r = &self.cfg.risk;
        let session: f64 = self.pairs.iter().map(|p| p.pos.net()).sum();
        let realized: f64 = self.pairs.iter().map(|p| p.pos.realized).sum();
        let unrealized: f64 = self.pairs.iter().map(|p| p.pos.unrealized()).sum();
        let fees: f64 = self.pairs.iter().map(|p| p.pos.fees).sum();
        let equity = self.pnl.equity(session);
        let day_pnl = session - self.pnl.day_start_net;
        let drawdown = (self.pnl.peak_equity - equity).max(0.0);
        let loss_used = (-(self.pnl.carried_pnl + session - self.pnl.funding)).max(0.0);
        let budget = r.loss_budget_frac * cap;
        let orders_sent = self.oms.sent_orders;
        let max_pair_inv = self
            .pairs
            .iter()
            .filter(|p| !p.is_hedge)
            .map(|p| (p.pos.base * p.mark()).abs() / p.limit_usd.max(1e-9))
            .fold(0.0, f64::max);
        let leverage = if equity > 0.0 {
            self.gross_usd / equity
        } else {
            0.0
        };
        let ack = self.oms.ack_latency.last_minute();
        let account = AccountView {
            capital: cap,
            equity,
            peak_equity: self.pnl.peak_equity,
            day_pnl,
            realized,
            unrealized,
            fees,
            funding: self.pnl.funding,
            volume_usd: self.stats.volume_usd,
            drawdown,
            drawdown_frac: drawdown / cap.max(1e-9),
            loss_budget_left: (budget - loss_used).max(0.0),
            gross_inventory: self.gross_usd,
            net_delta: self.net_delta,
            leverage,
            fill_ratio: self.stats.fill_ratio(orders_sent),
            maker_share: self.stats.maker_share(),
            markout_ratio: self.stats.markout_ratio(),
            spread_income: self.stats.spread_income_usd,
            fills: self.stats.fills,
            orders_sent,
            open_orders: self.oms.open_count(),
        };
        let order_cap = f64::from(self.cfg.venues.okx.rate_limits.subaccount_orders.requests);
        let limits = vec![
            row(
                "Daily desk loss",
                (-day_pnl).max(0.0),
                r.desk_daily_loss_frac * cap,
                "usd",
            ),
            row(
                "Drawdown from peak",
                drawdown,
                r.max_drawdown_frac * cap,
                "usd",
            ),
            row(
                "Gross inventory",
                self.gross_usd,
                r.gross_inventory_frac * cap,
                "usd",
            ),
            row("Max pair inventory", max_pair_inv, 1.0, "frac"),
            row(
                "Net alt delta (β-weighted)",
                self.net_delta.abs(),
                self.cfg.portfolio.net_alt_delta_frac * cap,
                "usd",
            ),
            row("Account leverage", leverage, r.max_leverage, "x"),
            row(
                "Order rate (per 2 s)",
                self.orders_per_s * 2.0,
                order_cap,
                "n",
            ),
            row(
                "Ack latency p99",
                ack.p99_us as f64 / 1000.0,
                r.max_ack_ms as f64,
                "ms",
            ),
            row("Loss budget used", loss_used, budget, "usd"),
            row(
                "Stress: worst loss",
                self.stress.worst_loss,
                self.cfg.portfolio.stress_warn_frac * cap,
                "usd",
            ),
        ];
        let st = |bad: bool, warn: bool| {
            if bad {
                "HALT"
            } else if warn {
                "WARN"
            } else {
                "OK"
            }
        };
        let mr = self.stats.markout_ratio();
        let stale = self
            .pairs
            .iter()
            .filter(|p| p.stale_pulled && !p.is_hedge)
            .count();
        let register = vec![
            RegisterRow {
                risk: "Adverse selection",
                control: "markouts, toxicity widening, auto-drop",
                metric: format!("markout ratio {:.0}%", mr * 100.0),
                status: st(mr > 0.7, mr > 0.5),
            },
            RegisterRow {
                risk: "Inventory gap (one token)",
                control: "pair limit, skew, hedge ladder",
                metric: format!("max pair {:.0}% of limit", max_pair_inv * 100.0),
                status: st(max_pair_inv >= 1.0, max_pair_inv >= 0.7),
            },
            RegisterRow {
                risk: "Market-wide alt crash",
                control: "net alt delta cap, BTC hedge, stress test",
                metric: format!(
                    "worst stress loss ${:.0} ({:.1}%)",
                    self.stress.worst_loss,
                    self.stress.worst_frac_of_capital * 100.0
                ),
                status: st(false, self.stress.warn),
            },
            RegisterRow {
                risk: "Stale or bad market data",
                control: "seq checks, stale-book pull",
                metric: format!("{stale} pairs stale"),
                status: st(false, stale > 0),
            },
            RegisterRow {
                risk: "Order path failure",
                control: "ack timeouts, reject-rate pause, cancel-all-after",
                metric: format!(
                    "ack p99 {:.1} ms, link {}",
                    ack.p99_us as f64 / 1000.0,
                    if self.trading_link_up { "up" } else { "DOWN" }
                ),
                status: st(!self.trading_link_up, ack.p99_us > 100_000),
            },
            RegisterRow {
                risk: "Reconciliation drift",
                control: "5 s reconcile, halt on mismatch",
                metric: if self.reconcile_clean {
                    "clean".into()
                } else {
                    "MISMATCH".into()
                },
                status: st(!self.reconcile_clean, false),
            },
            RegisterRow {
                risk: "Cumulative loss",
                control: "loss budget halt",
                metric: format!("${:.0} of ${budget:.0} used", loss_used),
                status: st(loss_used >= budget, loss_used >= 0.5 * budget),
            },
            RegisterRow {
                risk: "Clock drift",
                control: "no orders beyond max offset",
                metric: format!("{:.0} ms", self.clock_offset_ms),
                status: st(
                    self.clock_offset_ms.abs() > r.max_clock_offset_ms as f64,
                    self.clock_offset_ms.abs() > r.warn_clock_offset_ms as f64,
                ),
            },
        ];
        let headline = self.markouts.headline();
        let mut pairs = Vec::with_capacity(self.pairs.len());
        let mut ladders = Vec::with_capacity(self.pairs.len());
        let mut attribution = Attribution::default();
        for (i, ps) in self.pairs.iter().enumerate() {
            let tick = ps.tick();
            let bpl = ps.inst.base_per_lot_f64();
            let wb = self.oms.working(ps.idx, Side::Buy);
            let wa = self.oms.working(ps.idx, Side::Sell);
            let our_bid = wb.iter().flatten().map(|w| w.px.0).max();
            let our_ask = wa.iter().flatten().map(|w| w.px.0).min();
            let bid_qty: i64 = wb.iter().flatten().map(|w| w.leaves.0).sum();
            let ask_qty: i64 = wa.iter().flatten().map(|w| w.leaves.0).sum();
            let mark = ps.mark();
            let gross = ps.pos.realized + ps.pos.unrealized();
            let a = Attribution::compute(
                gross,
                ps.maker_edge_usd,
                ps.taker_edge_usd,
                ps.maker_fees,
                ps.taker_fees,
                0.0,
            );
            attribution.add(&a);
            let note = if ps.is_hedge {
                "portfolio hedge instrument (never quoted)".to_owned()
            } else {
                let b = self.side_note(i, Side::Buy);
                let s = self.side_note(i, Side::Sell);
                match (ps.state, b.is_empty(), s.is_empty()) {
                    ("PULLED", _, _) => ps.note.to_owned(),
                    (_, false, _) => b.to_owned(),
                    (_, _, false) => s.to_owned(),
                    _ => String::new(),
                }
            };
            pairs.push(PairRow {
                inst: ps.inst.id.symbol.as_str().to_owned(),
                regime: ps.regime.regime().as_str(),
                bid: ps.book.best_bid().map(|l| l.px.0 as f64 * tick),
                ask: ps.book.best_ask().map(|l| l.px.0 as f64 * tick),
                fair_value: ps.last_fv.map(|f| f.fair_value),
                lead: ps.last_fv.and_then(|f| f.lead).map(|l| match l {
                    mm_strategy::RefSource::Binance => "binance",
                    mm_strategy::RefSource::Bybit => "bybit",
                }),
                our_bid: our_bid.map(|p| p as f64 * tick),
                bid_qty: bid_qty as f64 * bpl,
                our_ask: our_ask.map(|p| p as f64 * tick),
                ask_qty: ask_qty as f64 * bpl,
                spread_bps: ps.book.spread_bps(),
                half_spread_bps: ps.quote.half_spread_bps,
                sigma_bps: ps.vol.sigma_bps(),
                toxicity_bps: self.markouts.toxicity(ps.idx),
                position_base: ps.pos.base,
                position_usd: ps.pos.base * mark,
                inv_pct: ps.pos.base * mark / ps.limit_usd.max(1e-9),
                markout5_bps: self.markouts.per_pair.get(i).and_then(|m| m.avg(headline)),
                fills: ps.pos.fills,
                pnl_day: self.pnl.pair_day_pnl(i, ps.pos.net()),
                pnl_net: ps.pos.net(),
                state: if ps.is_hedge { "HEDGE" } else { ps.state },
                note,
                lag_ms: ps.lead_lag.median_lag_ms(),
                tick_decimals: ps.tick_decimals(),
                hedge: ps.is_hedge,
            });
            // Depth ladder: 6 levels a side, our orders marked.
            let mut rows = Vec::with_capacity(12);
            let ours = |side: Side, px: i64| -> Option<f64> {
                let w = if side == Side::Buy { &wb } else { &wa };
                let q: i64 = w
                    .iter()
                    .flatten()
                    .filter(|x| x.px.0 == px)
                    .map(|x| x.leaves.0)
                    .sum();
                (q > 0).then_some(q as f64 * bpl)
            };
            for l in ps.book.levels(BookSide::Ask).iter().take(6).rev() {
                rows.push(LadderRow {
                    px: l.px.0 as f64 * tick,
                    bid_qty: None,
                    ask_qty: Some(l.qty.0 as f64 * bpl),
                    our_bid: None,
                    our_ask: ours(Side::Sell, l.px.0),
                });
            }
            for l in ps.book.levels(BookSide::Bid).iter().take(6) {
                rows.push(LadderRow {
                    px: l.px.0 as f64 * tick,
                    bid_qty: Some(l.qty.0 as f64 * bpl),
                    ask_qty: None,
                    our_bid: ours(Side::Buy, l.px.0),
                    our_ask: None,
                });
            }
            ladders.push(Ladder {
                inst: ps.inst.id.symbol.as_str().to_owned(),
                rows,
                note: pairs.last().map(|p| p.note.clone()).unwrap_or_default(),
            });
        }
        let d = &self.markouts.desk;
        let hz = self.markouts.horizons_ms();
        let avg = |s: &[f64; mm_analytics::N_HORIZONS], n: &[u64; mm_analytics::N_HORIZONS]| {
            (0..mm_analytics::N_HORIZONS)
                .map(|h| (n[h] > 0).then(|| s[h] / n[h] as f64))
                .collect::<Vec<_>>()
        };
        let maker_notional = self.stats.maker_volume_usd;
        let markouts = MarkoutView {
            horizons_ms: hz.to_vec(),
            buy_avg: avg(&d.buy_sum, &d.buy_n),
            sell_avg: avg(&d.sell_sum, &d.sell_n),
            all_avg: (0..mm_analytics::N_HORIZONS).map(|h| d.avg(h)).collect(),
            hist5s: d.hist5s.clone(),
            hist_edges: hist_edges(),
            avg_edge_bps: if maker_notional > 0.0 {
                self.stats.spread_income_usd / maker_notional * 1e4
            } else {
                0.0
            },
        };
        let (label, reason) = match &self.state {
            DeskState::Flatten(r) | DeskState::Halted(r) => (self.state.label(), r.clone()),
            s => (s.label(), String::new()),
        };
        DeskSnapshot {
            ts_ms: now.0 / 1_000_000,
            mode: format!("{:?}", self.cfg.mode).to_uppercase(),
            source: self.source.clone(),
            desk_state: label,
            desk_reason: reason,
            quoting_on: self.state.quoting_allowed(),
            account,
            limits,
            register,
            stress: self.stress,
            pairs,
            ladders,
            executions: self.fills_recent.iter().rev().take(100).cloned().collect(),
            pnl_series: self.stats.series.iter().copied().collect(),
            events: self.events.iter().rev().take(100).cloned().collect(),
            latency: LatencyView {
                ack_last_min: ack,
                ack_cur_min: self.oms.ack_latency.current_minute(),
                cancel_last_min: self.oms.cancel_latency.last_minute(),
                ack_total: self.oms.ack_latency.total(),
                decision_p99_us: self
                    .decision_us
                    .last_minute()
                    .p99_us
                    .max(self.decision_us.current_minute().p99_us),
                orders_per_s: self.orders_per_s,
                clock_offset_ms: self.clock_offset_ms,
                trading_link_up: self.trading_link_up,
                last_reconcile_ms: self.last_reconcile.0 / 1_000_000,
                reconcile_clean: self.reconcile_clean,
            },
            markouts,
            attribution,
            round_trips: self.trips_recent.iter().rev().take(100).cloned().collect(),
            avg_hold_ms: self.stats.avg_hold_ms(),
            post_only_rejects: self.stats.post_only_rejects,
            other_rejects: self.stats.other_rejects,
            early_warning: EarlyWarningView {
                enabled: self.ew.on,
                leader_alerts: self.ew.leader_alerts,
                burst_alerts: self.ew.burst_alerts,
                pairs_pulled_now: self
                    .pairs
                    .iter()
                    .filter(|p| now < p.pull_bid_until || now < p.pull_ask_until)
                    .count() as u32,
            },
        }
    }
}
