//! The engine loop (brief §2.1), shared by every mode. One thread owns the desk; market data and
//! execution reports come in through [`MarketSource`] / [`ExecVenue`], order actions go out
//! through the venue after being written to the intent log. The monitor talks to the loop
//! through a bounded command channel, a kill flag and a snapshot watch.

use mm_core::{AccountState, ExecEvent, InstrumentId, MarketEvent, Nanos, OrderAction};
use mm_desk::{Command, Desk, JournalEntry};
use mm_monitor::server::CmdReq;
use mm_storage::intent::IntentLog;
use mm_storage::journal::{JournalMsg, JournalTx, OrderRow, RiskRow};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

impl<T: MarketSource + ?Sized> MarketSource for Box<T> {
    fn poll(&mut self, now: Nanos, out: &mut Vec<MarketEvent>) {
        (**self).poll(now, out);
    }
    fn resync(&mut self, inst: InstrumentId) {
        (**self).resync(inst);
    }
}

pub trait MarketSource {
    /// Append every market event that has arrived up to `now`.
    fn poll(&mut self, now: Nanos, out: &mut Vec<MarketEvent>);
    /// The desk found a book gap: ask the feed for a fresh snapshot.
    fn resync(&mut self, _inst: InstrumentId) {}
}

impl<T: ExecVenue + ?Sized> ExecVenue for Box<T> {
    fn on_market(&mut self, ev: &MarketEvent) {
        (**self).on_market(ev);
    }
    fn submit(&mut self, actions: &[OrderAction], now: Nanos) {
        (**self).submit(actions, now);
    }
    fn poll(&mut self, now: Nanos, out: &mut Vec<ExecEvent>) {
        (**self).poll(now, out);
    }
    fn cancel_all_now(&mut self, now: Nanos) {
        (**self).cancel_all_now(now);
    }
    fn account_state(&mut self, now: Nanos) -> Option<AccountState> {
        (**self).account_state(now)
    }
    fn link_up(&self) -> bool {
        (**self).link_up()
    }
}

pub trait ExecVenue {
    /// Market data the venue model needs (paper exchange queue model). No-op for a real venue.
    fn on_market(&mut self, _ev: &MarketEvent) {}
    fn submit(&mut self, actions: &[OrderAction], now: Nanos);
    fn poll(&mut self, now: Nanos, out: &mut Vec<ExecEvent>);
    /// Kill path: cancel everything on the account now, bypassing the desk.
    fn cancel_all_now(&mut self, now: Nanos);
    /// A settled view for reconciliation, or `None` when nothing is available (messages in
    /// flight, REST answer not in yet).
    fn account_state(&mut self, now: Nanos) -> Option<AccountState>;
    fn link_up(&self) -> bool;
}

/// Everything the loop shares with the monitor and `main`.
pub struct LoopIo {
    pub snap_tx: watch::Sender<Arc<Value>>,
    pub cmd_rx: mpsc::Receiver<CmdReq>,
    pub kill_flag: Arc<AtomicBool>,
    pub reconcile: Arc<Mutex<Value>>,
    pub shutdown: Arc<AtomicBool>,
    pub journal: JournalTx,
    pub intents: IntentLog,
    /// Order test suite: last report (JSON) and the monitor's run request.
    pub tests: Arc<Mutex<Value>>,
    pub tests_requested: Arc<AtomicBool>,
}

pub struct LoopCfg {
    pub step: Duration,
    pub snapshot_every_ms: i64,
    pub reconcile_every_ms: i64,
    pub pnl_every_ms: i64,
    /// Stop after this long (smoke tests), else run until shutdown.
    pub duration: Option<Duration>,
    /// Run the order test suite before quoting; quote only if it passes.
    pub preflight: bool,
}

/// Order test suite in progress: quoting is off, waiting for our orders to clear.
struct TestPhase {
    not_before: i64,
    give_up: i64,
    resume_quoting: bool,
}

fn now_wall() -> Nanos {
    Nanos(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0))
}

/// Journal entries waiting for room in the writer queue. Bounded: past the cap the oldest
/// markout updates are dropped first (they are the least valuable), and the drop is counted.
struct JournalPump {
    q: VecDeque<JournalMsg>,
    dropped: u64,
}

const PUMP_CAP: usize = 100_000;

impl JournalPump {
    fn push(&mut self, m: JournalMsg) {
        if self.q.len() >= PUMP_CAP {
            self.dropped += 1;
            if let Some(i) = self
                .q
                .iter()
                .position(|m| matches!(m, JournalMsg::Markout { .. }))
            {
                self.q.remove(i);
            } else {
                self.q.pop_front();
            }
        }
        self.q.push_back(m);
    }

    fn flush(&mut self, tx: &JournalTx) {
        while let Some(m) = self.q.pop_front() {
            if let Err(m) = tx.try_send(m) {
                self.q.push_front(m);
                return;
            }
        }
    }
}

fn order_row(desk: &Desk, a: &OrderAction, ts: Nanos) -> Option<OrderRow> {
    match a {
        OrderAction::Place(r) => Some(OrderRow {
            cl_ord_id: r.cl_ord_id.to_string(),
            ts_ns: ts.0,
            inst: r.inst.symbol.to_string(),
            side: r.side.as_str().to_owned(),
            ord_type: serde_json::to_value(r.ord_type)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
            px: r.px.and_then(|p| {
                desk.pair_of(&r.inst)
                    .map(|i| desk.pairs[i as usize].inst.px_f64(p))
            }),
            qty_lots: r.qty.0,
            reduce_only: r.reduce_only,
            reason: serde_json::to_value(r.reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
        }),
        _ => None,
    }
}

fn risk_row(e: &mm_risk::RiskEvent) -> RiskRow {
    RiskRow {
        ts_ns: e.ts.0,
        severity: serde_json::to_value(e.severity)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
        trigger: e.trigger.to_owned(),
        scope: e.scope.clone(),
        message: e.message.clone(),
        action: e.action.clone(),
    }
}

fn reconcile_view(desk: &Desk, venue: &AccountState, now: Nanos) -> Value {
    let local_open = desk.oms.open_count();
    let venue_open = venue.open_orders.len();
    let mut rows = vec![json!({
        "check": "open orders",
        "value": format!("venue {venue_open} / local {local_open}"),
        "status": if local_open == venue_open { "MATCH" } else { "EXPLAINED" },
        "note": if local_open == venue_open { "" } else { "orders in flight; the next pass settles it" },
    })];
    let mut mismatched = 0;
    for (inst, lots) in &venue.positions {
        if let Some(p) = desk.pair_of(inst) {
            let ps = &desk.pairs[p as usize];
            let venue_base = ps.inst.qty_base_f64(*lots);
            if (venue_base - ps.pos.base).abs() > 1e-9 {
                mismatched += 1;
            }
        }
    }
    rows.push(json!({
        "check": "positions",
        "value": format!("{} instruments, {mismatched} differ", venue.positions.len()),
        "status": if mismatched == 0 { "MATCH" } else { "MISMATCH" },
        "note": if mismatched == 0 { "" } else { "desk halts on a confirmed mismatch" },
    }));
    // The paper exchange keeps no balance; only a real venue reports equity.
    if venue.equity_usd > 0.0 {
        rows.push(json!({
            "check": "equity",
            "value": format!("${:.2}", venue.equity_usd),
            "status": "OK", "note": "",
        }));
    }
    json!({"last_run_ms": now.0 / 1_000_000, "rows": rows})
}

fn set(m: &Mutex<Value>, v: Value) {
    match m.lock() {
        Ok(mut g) => *g = v,
        Err(p) => *p.into_inner() = v,
    }
}

/// Startup (brief §5.7): cancel everything on the account, reconcile, then quote.
pub fn startup<V: ExecVenue>(desk: &mut Desk, venue: &mut V, io: &LoopIo, clock_offset_ms: f64) {
    let now = now_wall();
    desk.set_clock_offset_ms(clock_offset_ms, now);
    venue.cancel_all_now(now);
    if let Some(st) = venue.account_state(now) {
        desk.reconcile(&st, now);
        set(&io.reconcile, reconcile_view(desk, &st, now));
    }
    desk.set_trading_link(venue.link_up(), now);
}

/// Run until shutdown (or `cfg.duration`). Returns the final net P&L of the session.
pub fn run<M: MarketSource + ?Sized, V: ExecVenue>(
    desk: &mut Desk,
    market: &mut M,
    venue: &mut V,
    io: &mut LoopIo,
    cfg: &LoopCfg,
) -> f64 {
    let start = now_wall();
    let end = cfg
        .duration
        .map(|d| start.0 + i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    let mut md: Vec<MarketEvent> = Vec::with_capacity(1024);
    let mut ex: Vec<ExecEvent> = Vec::with_capacity(256);
    let mut acts: Vec<OrderAction> = Vec::with_capacity(256);
    let mut jr: Vec<JournalEntry> = Vec::with_capacity(256);
    let mut resync: Vec<InstrumentId> = Vec::with_capacity(16);
    let mut pump = JournalPump {
        q: VecDeque::new(),
        dropped: 0,
    };
    let mut last_snap = 0i64;
    let mut last_rec = start.0;
    let mut last_pnl = 0i64;
    let mut kill_seen = false;
    let mut link = venue.link_up();
    let mut intent_failed = false;
    let mut tests: Option<TestPhase> = None;
    if cfg.preflight {
        if let Err(e) = desk.command(Command::SetQuoting(false), start) {
            tracing::error!(error = %e, "could not hold quoting for the preflight");
        }
        tests = Some(TestPhase {
            // Give the books a few seconds to come up.
            not_before: start.0 + 3_000_000_000,
            give_up: start.0 + 60_000_000_000,
            resume_quoting: true,
        });
        tracing::warn!("preflight: order test suite runs before any quoting");
    }
    loop {
        let now = now_wall();
        let t0 = std::time::Instant::now();
        // 1. Kill flag first: works even when the command queue is full.
        let kill = io.kill_flag.load(Ordering::SeqCst);
        if kill && !kill_seen {
            venue.cancel_all_now(now);
            if let Err(e) = desk.command(Command::Kill, now) {
                tracing::error!(error = %e, "kill command refused");
            }
        }
        kill_seen = kill;
        // 2. Market data.
        md.clear();
        market.poll(now, &mut md);
        for e in &md {
            venue.on_market(e);
            desk.on_market(e, now);
        }
        resync.clear();
        desk.drain_resync(&mut resync);
        for i in &resync {
            market.resync(*i);
        }
        // 3. Execution reports.
        ex.clear();
        venue.poll(now, &mut ex);
        for e in &ex {
            desk.on_exec(e, now);
        }
        let up = venue.link_up();
        if up != link {
            desk.set_trading_link(up, now);
            link = up;
        }
        // 4. Operator commands.
        while let Ok(req) = io.cmd_rx.try_recv() {
            let r = desk.command(req.cmd, now);
            // The requester may have timed out and gone; that is fine.
            if req.reply.send(r).is_err() {
                tracing::debug!("command reply dropped (requester gone)");
            }
        }
        // 4b. Order test suite: requested, draining, or due.
        if tests.is_none() && io.tests_requested.swap(false, Ordering::SeqCst) {
            let resume = desk.snapshot(now).quoting_on;
            if let Err(e) = desk.command(Command::SetQuoting(false), now) {
                tracing::error!(error = %e, "could not pause quoting for the order tests");
            }
            tests = Some(TestPhase {
                not_before: now.0 + 500_000_000,
                give_up: now.0 + 15_000_000_000,
                resume_quoting: resume,
            });
        }
        if let Some(tp) = &tests
            && now.0 >= tp.not_before
            && (desk.oms.open_count() == 0 || now.0 >= tp.give_up)
        {
            let resume = tp.resume_quoting;
            tests = None;
            let status = io.tests.clone();
            let (rep, others) = crate::order_tests::run(desk, venue, &mut io.intents, |r| {
                set(&status, r.to_json());
            });
            let now2 = now_wall();
            for e in &others {
                desk.on_exec(e, now2);
            }
            if rep.passed() {
                tracing::info!(target = %rep.target, "order test suite PASSED");
                if resume && let Err(e) = desk.command(Command::SetQuoting(true), now2) {
                    tracing::error!(error = %e, "could not resume quoting");
                }
            } else {
                let failed: Vec<String> = rep
                    .scenarios
                    .iter()
                    .filter(|s| s.status == "FAIL")
                    .map(|s| format!("{}: {}", s.name, s.detail))
                    .collect();
                tracing::error!(?failed, "order test suite FAILED; quoting stays off");
                pump.push(JournalMsg::Risk(RiskRow {
                    ts_ns: now2.0,
                    severity: "HALT".into(),
                    trigger: "order_tests".into(),
                    scope: "desk".into(),
                    message: format!("order test suite failed: {}", failed.join("; ")),
                    action: "quoting stays off until the suite passes".into(),
                }));
            }
        }
        // 5. Timers: quoting, risk, hedging.
        desk.on_timer(now);
        // 6. Out: write intents, then send.
        acts.clear();
        desk.drain_actions(&mut acts);
        if !acts.is_empty() {
            match io.intents.append(&acts, now) {
                Ok(()) => {
                    for a in &acts {
                        if let Some(r) = order_row(desk, a, now) {
                            pump.push(JournalMsg::Order(Box::new(r)));
                        }
                    }
                    venue.submit(&acts, now);
                    intent_failed = false;
                }
                Err(e) => {
                    // No intent on disk, no order (guardrail): pull everything and stop quoting.
                    if !intent_failed {
                        tracing::error!(error = %e, "intent log write failed; cancelling all and halting quoting");
                    }
                    intent_failed = true;
                    venue.cancel_all_now(now);
                    if let Err(m) = desk.command(Command::SetQuoting(false), now) {
                        tracing::error!(error = %m, "could not switch quoting off");
                    }
                }
            }
        }
        let us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        desk.record_decision_us(us, now);
        // 7. Journal.
        jr.clear();
        desk.drain_journal(&mut jr);
        for e in jr.drain(..) {
            pump.push(match e {
                JournalEntry::Fill(f) => JournalMsg::Fill(Box::new(f)),
                JournalEntry::Markout {
                    fill_id,
                    horizon,
                    bps,
                } => JournalMsg::Markout {
                    fill_id,
                    horizon,
                    bps,
                },
                JournalEntry::RoundTrip(r) => JournalMsg::RoundTrip(Box::new(r)),
                JournalEntry::Risk(r) => JournalMsg::Risk(risk_row(&r)),
            });
        }
        // 8. Periodic: reconcile, P&L point, snapshot.
        let ms = now.0 / 1_000_000;
        if now.0 - last_rec >= cfg.reconcile_every_ms * 1_000_000
            && let Some(st) = venue.account_state(now)
        {
            desk.reconcile(&st, now);
            set(&io.reconcile, reconcile_view(desk, &st, now));
            last_rec = now.0;
        }
        if ms - last_snap >= cfg.snapshot_every_ms {
            last_snap = ms;
            let s = desk.snapshot(now);
            if ms - last_pnl >= cfg.pnl_every_ms {
                last_pnl = ms;
                let a = &s.account;
                pump.push(JournalMsg::Pnl {
                    ts_ns: now.0,
                    net: a.realized + a.unrealized - a.fees,
                    spread_income: a.spread_income,
                    equity: a.equity,
                });
            }
            match serde_json::to_value(&s) {
                Ok(mut v) => {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("journal_backlog".into(), json!(pump.q.len()));
                        o.insert("journal_dropped".into(), json!(pump.dropped));
                    }
                    io.snap_tx.send_replace(Arc::new(v));
                }
                Err(e) => tracing::error!(error = %e, "snapshot serialisation failed"),
            }
        }
        pump.flush(&io.journal);
        // 9. Exit?
        if io.shutdown.load(Ordering::SeqCst) || end.is_some_and(|e| now.0 >= e) {
            break;
        }
        let spent = t0.elapsed();
        if spent < cfg.step {
            std::thread::sleep(cfg.step - spent);
        }
    }
    // Orderly stop: cancel everything, final P&L point, drain the journal.
    let now = now_wall();
    venue.cancel_all_now(now);
    let s = desk.snapshot(now);
    let a = &s.account;
    let net = a.realized + a.unrealized - a.fees;
    pump.push(JournalMsg::Pnl {
        ts_ns: now.0,
        net,
        spread_income: a.spread_income,
        equity: a.equity,
    });
    jr.clear();
    desk.drain_journal(&mut jr);
    for e in jr.drain(..) {
        if let JournalEntry::Fill(f) = e {
            pump.push(JournalMsg::Fill(Box::new(f)));
        }
    }
    for _ in 0..200 {
        pump.flush(&io.journal);
        if pump.q.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !pump.q.is_empty() {
        tracing::error!(
            left = pump.q.len(),
            "journal backlog not written at shutdown"
        );
    }
    if io.journal.try_send(JournalMsg::Flush).is_err() {
        tracing::warn!("journal flush request not queued");
    }
    if let Ok(v) = serde_json::to_value(&s) {
        io.snap_tx.send_replace(Arc::new(v));
    }
    net
}
