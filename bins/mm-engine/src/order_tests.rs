//! Order test suite (brief §6.4): proves the order path end to end on the real venue before
//! any quoting, and on demand from the Order Tests page.
//!
//! Every order is placed at least `FAR_FRAC` away from the touch at minimum size, so it can
//! never fill; the one crossing order is post-only, which the venue must refuse. Any fill
//! during the suite fails it and stops it.

use crate::core::ExecVenue;
use mm_core::{
    ClOrdId, ExecEvent, Instrument, OrdType, OrderAction, OrderReason, OrderRequest, Px, Qty,
    RejectReason, Side,
};
use mm_desk::Desk;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Distance of resting test orders from the touch.
const FAR_FRAC: f64 = 0.02;
const STEP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: &'static str,
    /// PENDING | RUNNING | PASS | FAIL | EXPECTED
    pub status: &'static str,
    pub latency_ms: Option<f64>,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub running: bool,
    pub target: String,
    pub scenarios: Vec<Scenario>,
    pub finished_ms: Option<i64>,
}

impl Report {
    pub fn passed(&self) -> bool {
        !self.scenarios.is_empty()
            && self
                .scenarios
                .iter()
                .all(|s| matches!(s.status, "PASS" | "EXPECTED"))
    }

    pub fn to_json(&self) -> Value {
        let lat: Vec<f64> = {
            let mut v: Vec<f64> = self.scenarios.iter().filter_map(|s| s.latency_ms).collect();
            v.sort_by(f64::total_cmp);
            v
        };
        let pct = |q: f64| -> Option<f64> {
            if lat.is_empty() {
                None
            } else {
                let i = ((lat.len() as f64 - 1.0) * q).round() as usize;
                lat.get(i).copied()
            }
        };
        let count = |st: &str| self.scenarios.iter().filter(|s| s.status == st).count();
        json!({
            "running": self.running,
            "target": self.target,
            "finished_ms": self.finished_ms,
            "passed": self.passed(),
            "scenarios": self.scenarios.iter().map(|s| json!({
                "name": s.name, "status": s.status, "latency_ms": s.latency_ms, "detail": s.detail,
            })).collect::<Vec<_>>(),
            "summary": {
                "pass": count("PASS"), "fail": count("FAIL"), "expected": count("EXPECTED"),
                "total": self.scenarios.len(), "p50_ms": pct(0.5), "p99_ms": pct(0.99),
            },
        })
    }
}

fn now() -> mm_core::Nanos {
    mm_core::Nanos(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0))
}

/// What one step waits for.
enum Want {
    Accepted,
    Amended,
    Cancelled,
    PostOnlyReject,
    CancelRejected,
}

struct Ctx<'a, V: ExecVenue> {
    venue: &'a mut V,
    intents: &'a mut mm_storage::intent::IntentLog,
    evs: Vec<ExecEvent>,
    filled: bool,
    /// Reports for ids we did not send (the desk's own orders finishing); handed back.
    other: Vec<ExecEvent>,
}

impl<V: ExecVenue> Ctx<'_, V> {
    /// Persist, then send (guardrail: no order without its intent on disk).
    fn send(&mut self, a: OrderAction) -> bool {
        let t = now();
        match self.intents.append(&[a], t) {
            Ok(()) => {
                self.venue.submit(&[a], t);
                true
            }
            Err(e) => {
                tracing::error!(error = %e, "intent log write failed; test order not sent");
                false
            }
        }
    }

    /// Send one action and wait for the matching report. Returns (ok, latency ms, detail).
    fn step(&mut self, a: OrderAction, id: ClOrdId, want: Want) -> (bool, f64, String) {
        let t0 = Instant::now();
        if !self.send(a) {
            return (false, 0.0, "intent log write failed; not sent".into());
        }
        loop {
            if t0.elapsed() > STEP_TIMEOUT {
                return (
                    false,
                    0.0,
                    format!("no report within {} s", STEP_TIMEOUT.as_secs()),
                );
            }
            self.evs.clear();
            self.venue.poll(now(), &mut self.evs);
            for e in self.evs.drain(..) {
                if let ExecEvent::Filled { .. } = e {
                    self.filled = true;
                }
                if e.cl_ord_id() != id {
                    self.other.push(e);
                    continue;
                }
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                let r = match (&want, e) {
                    (Want::Accepted, ExecEvent::Accepted { .. })
                    | (Want::Amended, ExecEvent::Amended { .. })
                    | (Want::Cancelled, ExecEvent::Cancelled { .. })
                    | (Want::CancelRejected, ExecEvent::CancelRejected { .. }) => {
                        Some((true, ms, String::new()))
                    }
                    (
                        Want::PostOnlyReject,
                        ExecEvent::Rejected {
                            reason: RejectReason::PostOnlyCross,
                            ..
                        },
                    ) => Some((true, ms, "refused as post-only cross".into())),
                    // OKX may accept a crossing post-only order and cancel it straight away.
                    (Want::PostOnlyReject, ExecEvent::Accepted { .. }) => None,
                    (Want::PostOnlyReject, ExecEvent::Cancelled { .. }) => {
                        Some((true, ms, "accepted then cancelled by the venue".into()))
                    }
                    (_, ExecEvent::Rejected { reason, code, .. }) => {
                        Some((false, ms, format!("rejected: {reason:?} code {code}")))
                    }
                    (_, ExecEvent::AmendRejected { code, .. }) => {
                        Some((false, ms, format!("amend rejected code {code}")))
                    }
                    (_, ExecEvent::CancelRejected { code, .. }) => {
                        Some((false, ms, format!("cancel rejected code {code}")))
                    }
                    (_, ExecEvent::Filled { .. }) => Some((false, ms, "FILLED".into())),
                    // An intermediate report (e.g. Accepted before Cancelled): keep waiting.
                    _ => None,
                };
                if let Some(r) = r {
                    return r;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Pick the test instrument: the quoted pair with the cheapest minimum order, live book.
fn pick(desk: &Desk) -> Option<(u16, Instrument, Px, Px)> {
    desk.pairs
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.is_hedge)
        .filter_map(|(i, p)| {
            let b = p.book.best_bid()?;
            let a = p.book.best_ask()?;
            let min_usd = p.inst.notional(a.px, p.inst.min_size);
            Some((min_usd, u16::try_from(i).ok()?, p.inst.clone(), b.px, a.px))
        })
        .min_by(|x, y| x.0.total_cmp(&y.0))
        .map(|(_, i, inst, b, a)| (i, inst, b, a))
}

/// Run every scenario. `on_progress` is called after each one (for the status endpoint).
pub fn run<V: ExecVenue>(
    desk: &mut Desk,
    venue: &mut V,
    intents: &mut mm_storage::intent::IntentLog,
    mut on_progress: impl FnMut(&Report),
) -> (Report, Vec<ExecEvent>) {
    let names = [
        "place post-only (far from touch)",
        "amend size",
        "amend price",
        "cancel",
        "post-only that would cross is refused",
        "cancel of an unknown order is refused",
        "cancel-all on the instrument",
        "account clean afterwards (no orders, no fills)",
    ];
    let mut rep = Report {
        running: true,
        target: String::new(),
        scenarios: names
            .iter()
            .map(|n| Scenario {
                name: n,
                status: "PENDING",
                latency_ms: None,
                detail: String::new(),
            })
            .collect(),
        finished_ms: None,
    };
    let Some((pair, inst, bid, ask)) = pick(desk) else {
        for s in &mut rep.scenarios {
            s.status = "FAIL";
            s.detail = "no instrument with a live book".into();
        }
        rep.running = false;
        return (rep, Vec::new());
    };
    rep.target = format!("{} min size {} lots", inst.id.symbol, inst.min_size.0);
    on_progress(&rep);
    let mut id = || desk.oms.next_id(pair);
    let far_bid = inst
        .px_from_f64(inst.px_f64(bid) * (1.0 - FAR_FRAC), mm_core::Rounding::Down)
        .unwrap_or(bid);
    let req = |cl: ClOrdId, side: Side, px: Px, qty: Qty| {
        OrderAction::Place(OrderRequest {
            cl_ord_id: cl,
            inst: inst.id,
            side,
            ord_type: OrdType::PostOnly,
            px: Some(px),
            qty,
            reduce_only: false,
            reason: OrderReason::OrderTest,
        })
    };
    let mut cx = Ctx {
        venue,
        intents,
        evs: Vec::new(),
        filled: false,
        other: Vec::new(),
    };
    let min = inst.min_size;
    let mut set = |rep: &mut Report, i: usize, r: (bool, f64, String), expected: bool| {
        let s = &mut rep.scenarios[i];
        s.status = match (r.0, expected) {
            (true, true) => "EXPECTED",
            (true, false) => "PASS",
            (false, _) => "FAIL",
        };
        s.latency_ms = (r.1 > 0.0).then_some(r.1);
        s.detail = r.2;
        on_progress(rep);
    };
    let fail_rest = |rep: &mut Report, from: usize, why: &str| {
        for s in rep.scenarios.iter_mut().skip(from) {
            if s.status == "PENDING" {
                s.status = "FAIL";
                s.detail = format!("not run: {why}");
            }
        }
    };
    let (Some(a), Some(b), Some(c), Some(d), Some(e)) = (id(), id(), id(), id(), id()) else {
        fail_rest(&mut rep, 0, "could not build client order ids");
        rep.running = false;
        return (rep, Vec::new());
    };
    // 1-4: place, amend size, amend price, cancel.
    let r = cx.step(req(a, Side::Buy, far_bid, min), a, Want::Accepted);
    let placed = r.0;
    set(&mut rep, 0, r, false);
    if placed {
        let r = cx.step(
            OrderAction::Amend {
                inst: inst.id,
                cl_ord_id: a,
                new_px: None,
                new_qty: Some(Qty(min.0 * 2)),
            },
            a,
            Want::Amended,
        );
        set(&mut rep, 1, r, false);
        let lower = Px(far_bid.0 - 1);
        let r = cx.step(
            OrderAction::Amend {
                inst: inst.id,
                cl_ord_id: a,
                new_px: Some(lower),
                new_qty: None,
            },
            a,
            Want::Amended,
        );
        set(&mut rep, 2, r, false);
        let r = cx.step(
            OrderAction::Cancel {
                inst: inst.id,
                cl_ord_id: a,
            },
            a,
            Want::Cancelled,
        );
        set(&mut rep, 3, r, false);
    } else {
        fail_rest(&mut rep, 1, "first placement failed");
        // Clean up in case it is resting after all.
        cx.venue.cancel_all_now(now());
    }
    // 5: post-only bid at the ask must be refused (never fills: post-only).
    if !cx.filled {
        let r = cx.step(req(b, Side::Buy, ask, min), b, Want::PostOnlyReject);
        set(&mut rep, 4, r, true);
    }
    // 6: cancelling an id the venue never saw.
    if !cx.filled {
        let r = cx.step(
            OrderAction::Cancel {
                inst: inst.id,
                cl_ord_id: c,
            },
            c,
            Want::CancelRejected,
        );
        set(&mut rep, 5, r, true);
    }
    // 7: two far orders, then cancel-all on the instrument.
    if !cx.filled {
        let r1 = cx.step(req(d, Side::Buy, far_bid, min), d, Want::Accepted);
        let r2 = cx.step(req(e, Side::Buy, Px(far_bid.0 - 2), min), e, Want::Accepted);
        let t0 = Instant::now();
        let sent = cx.send(OrderAction::CancelAll {
            inst: Some(inst.id),
        });
        let mut gone = 0;
        while gone < 2 && t0.elapsed() < STEP_TIMEOUT * 2 {
            cx.evs.clear();
            cx.venue.poll(now(), &mut cx.evs);
            for ev in cx.evs.drain(..) {
                match ev {
                    ExecEvent::Cancelled { cl_ord_id, .. } if cl_ord_id == d || cl_ord_id == e => {
                        gone += 1
                    }
                    ExecEvent::Filled { .. } => cx.filled = true,
                    other => cx.other.push(other),
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let ok = sent && r1.0 && r2.0 && gone == 2;
        let detail = if ok {
            String::new()
        } else {
            format!(
                "placed {}/{}; cancelled {gone}/2 ({} {})",
                r1.0, r2.0, r1.2, r2.2
            )
        };
        set(
            &mut rep,
            6,
            (ok, t0.elapsed().as_secs_f64() * 1e3, detail),
            false,
        );
    }
    // 8: nothing left on the instrument, nothing filled.
    let t0 = Instant::now();
    let mut clean = None;
    while t0.elapsed() < STEP_TIMEOUT * 2 {
        cx.evs.clear();
        cx.venue.poll(now(), &mut cx.evs);
        for e in cx.evs.drain(..) {
            if matches!(e, ExecEvent::Filled { .. }) {
                cx.filled = true;
            }
            cx.other.push(e);
        }
        if let Some(st) = cx.venue.account_state(now()) {
            let left = st.open_orders.iter().filter(|(i, _)| *i == inst.id).count();
            clean = Some(left);
            if left == 0 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let r = match (clean, cx.filled) {
        (_, true) => (false, 0.0, "A TEST ORDER FILLED".to_owned()),
        (Some(0), false) => (true, t0.elapsed().as_secs_f64() * 1e3, String::new()),
        (Some(n), false) => (false, 0.0, format!("{n} orders still open")),
        (None, false) => (false, 0.0, "no account state from the venue".to_owned()),
    };
    set(&mut rep, 7, r, false);
    if cx.filled {
        fail_rest(&mut rep, 0, "a test order filled");
        cx.venue.cancel_all_now(now());
    }
    rep.running = false;
    rep.finished_ms = Some(now().0 / 1_000_000);
    on_progress(&rep);
    (rep, cx.other)
}

/// The monitor's handle on the suite: requests a run, reads the last report.
pub struct EngineTests {
    pub status: std::sync::Arc<std::sync::Mutex<Value>>,
    pub requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl mm_monitor::server::TestSuite for EngineTests {
    fn run(&self) -> Result<String, String> {
        if self.status().get("running").and_then(Value::as_bool) == Some(true)
            || self.requested.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("the order test suite is already running".into());
        }
        self.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(
            "order test suite requested: quoting pauses, our orders are cancelled, the suite runs \
            with far-from-touch minimum-size orders, then quoting resumes if it was on"
                .into(),
        )
    }
    fn status(&self) -> Value {
        match self.status.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }
}

pub fn idle_status() -> Value {
    json!({"running": false, "target": "not run yet", "scenarios": [], "passed": false,
        "summary": {"pass": 0, "fail": 0, "expected": 0, "total": 0, "p50_ms": null, "p99_ms": null}})
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::core::{ExecVenue, MarketSource};
    use crate::paper::{SimVenue, SyntheticSource};
    use mm_core::MarketEvent;
    use mm_core::config::Config;
    use mm_exchange::sim::SimExchange;
    use mm_exchange::sim::synthetic::Synthetic;

    #[test]
    fn suite_passes_on_the_paper_exchange() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let cfg = Config::load(&dir, Vec::new()).unwrap();
        let t0 = now();
        let syn = Synthetic::new(&cfg.sim.synthetic, 1, t0).unwrap();
        let mut sim = SimExchange::new(2.0, 0.8, 2.7);
        let mut desk = Desk::new(cfg, "paper", 1, 0.0, t0);
        for i in syn.instruments() {
            sim.add_instrument(i.clone());
            desk.add_pair(i, true);
        }
        let mut market = SyntheticSource(syn);
        let mut venue = SimVenue(sim);
        // Warm up the books with real-time market data.
        let mut md: Vec<MarketEvent> = Vec::new();
        let end = t0.0 + 1_500_000_000;
        while now().0 < end {
            md.clear();
            market.poll(now(), &mut md);
            for e in &md {
                venue.on_market(e);
                desk.on_market(e, now());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let tmp = std::env::temp_dir().join(format!("mm-ot-{}", std::process::id()));
        let mut intents = mm_storage::intent::IntentLog::new(&tmp).unwrap();
        let (rep, _) = run(&mut desk, &mut venue, &mut intents, |_| {});
        let j = rep.to_json();
        assert!(
            rep.passed(),
            "{}",
            serde_json::to_string_pretty(&j).unwrap()
        );
        assert_eq!(j["summary"]["expected"], 2);
        // Every test order was written to the intent log before it was sent.
        let n: usize = std::fs::read_dir(&tmp)
            .unwrap()
            .map(|e| {
                std::fs::read_to_string(e.unwrap().path())
                    .unwrap()
                    .lines()
                    .count()
            })
            .sum();
        assert!(n >= 8, "intents {n}");
        std::fs::remove_dir_all(tmp).unwrap();
    }
}
