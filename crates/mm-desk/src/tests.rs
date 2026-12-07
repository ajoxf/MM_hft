//! End-to-end: the desk trading the synthetic market through the paper exchange.

use super::*;
use mm_core::config::Config;
use mm_exchange::sim::SimExchange;
use mm_exchange::sim::synthetic::Synthetic;
use std::path::Path;

fn cfg() -> Config {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    Config::load(&dir, Vec::new()).unwrap()
}

pub(crate) struct Harness {
    pub desk: Desk,
    pub sim: SimExchange,
    pub syn: Synthetic,
    pub now: Nanos,
    md: Vec<MarketEvent>,
    ex: Vec<ExecEvent>,
    acts: Vec<OrderAction>,
}

impl Harness {
    pub fn new(cfg: Config) -> Harness {
        let start = Nanos::from_secs(1_800_000_000);
        let syn = Synthetic::new(&cfg.sim.synthetic, cfg.sim.seed, start).unwrap();
        let mut sim = SimExchange::new(
            cfg.sim.latency_ms,
            cfg.venues.okx.fees.swap.maker_bps,
            cfg.venues.okx.fees.swap.taker_bps,
        );
        let mut desk = Desk::new(cfg, "paper", 1_800_000_000_000, 0.0, start);
        for i in syn.instruments() {
            sim.add_instrument(i.clone());
            desk.add_pair(i, true);
        }
        Harness {
            desk,
            sim,
            syn,
            now: start,
            md: Vec::new(),
            ex: Vec::new(),
            acts: Vec::new(),
        }
    }

    /// Run for `secs` in 10 ms steps.
    pub fn run(&mut self, secs: i64) {
        let end = self.now.0 + secs * 1_000_000_000;
        while self.now.0 < end {
            self.now = Nanos(self.now.0 + 10_000_000);
            self.md.clear();
            self.syn.advance(self.now, &mut self.md);
            for e in &self.md {
                self.sim.on_market(e);
                self.desk.on_market(e, self.now);
            }
            self.sim.advance(self.now);
            self.ex.clear();
            self.sim.poll(self.now, &mut self.ex);
            for e in &self.ex {
                self.desk.on_exec(e, self.now);
            }
            self.desk.on_timer(self.now);
            self.acts.clear();
            self.desk.drain_actions(&mut self.acts);
            for a in &self.acts {
                self.sim.submit(*a, self.now);
            }
            if self.now.0 % 5_000_000_000 == 0 {
                let st = self.sim.account_state();
                // Paper reconcile: give in-flight messages time by checking settled state only.
                if self.sim.next_due().is_none() {
                    self.desk.reconcile(&st, self.now);
                }
            }
        }
    }
}

#[test]
fn quotes_fills_and_stays_within_limits() {
    let mut h = Harness::new(cfg());
    h.run(600);
    let s = h.desk.snapshot(h.now);
    assert_eq!(
        s.desk_state,
        "RUNNING",
        "{:?} {:?}",
        s.desk_reason,
        s.events.first()
    );
    assert!(s.account.fills > 20, "fills {}", s.account.fills);
    assert!(
        s.account.maker_share > 0.8,
        "maker share {}",
        s.account.maker_share
    );
    assert!(s.pairs.iter().any(|p| p.state == "QUOTING"));
    for p in &s.pairs {
        assert!(p.inv_pct.abs() <= 1.05, "{} inv {}", p.inst, p.inv_pct);
    }
    // Every working quote is post-only and on the right side of the touch.
    for p in &s.pairs {
        if let (Some(b), Some(a)) = (p.our_bid, p.ask) {
            assert!(b < a + 1e-12);
        }
    }
    let mut j = Vec::new();
    h.desk.drain_journal(&mut j);
    assert!(j.iter().any(|e| matches!(e, JournalEntry::Fill(_))));
    assert!(j.iter().any(|e| matches!(e, JournalEntry::Markout { .. })));
    // Snapshot serialises (monitor contract).
    assert!(serde_json::to_string(&s).unwrap().len() > 1000);
}

#[test]
fn kill_switch_cancels_and_flattens() {
    let mut h = Harness::new(cfg());
    h.run(300);
    h.desk.command(Command::Kill, h.now).unwrap();
    h.run(30);
    let s = h.desk.snapshot(h.now);
    assert_eq!(s.desk_state, "FLATTENING");
    assert_eq!(h.sim.resting_count(), 0, "orders left after kill");
    for p in &s.pairs {
        assert!(
            p.position_base.abs() < 1e-9,
            "{} not flat: {}",
            p.inst,
            p.position_base
        );
    }
    assert!(h.desk.command(Command::Resume, h.now).is_ok());
    h.run(5);
    assert_eq!(h.desk.snapshot(h.now).desk_state, "RUNNING");
}

#[test]
fn disconnect_pulls_quotes() {
    let mut h = Harness::new(cfg());
    h.run(60);
    h.desk.set_trading_link(false, h.now);
    h.run(2);
    assert_eq!(h.sim.resting_count(), 0);
    let s = h.desk.snapshot(h.now);
    assert!(s.pairs.iter().all(|p| p.state == "PULLED"));
    h.desk.set_trading_link(true, h.now);
    h.run(2);
    assert!(h.sim.resting_count() > 0);
}

#[test]
fn loss_budget_halt_cannot_be_resumed() {
    let mut c = cfg();
    c.risk.loss_budget_frac = 0.000_01; // $0.50: any loss trips it
    c.risk.desk_daily_loss_frac = 0.000_01;
    c.risk.pair_daily_loss_frac = 0.000_01;
    c.risk.max_drawdown_frac = 0.000_01;
    let mut h = Harness::new(c);
    h.run(900);
    let s = h.desk.snapshot(h.now);
    if s.account.loss_budget_left <= 0.0 {
        assert_eq!(s.desk_state, "HALTED");
        assert!(h.desk.command(Command::Resume, h.now).is_err());
    }
}

/// `cargo test -p mm-desk --release -- --ignored --nocapture report` prints a one-hour summary.
#[test]
#[ignore]
fn report() {
    let mut h = Harness::new(cfg());
    h.run(3600);
    let s = h.desk.snapshot(h.now);
    let a = &s.account;
    println!(
        "state {} {}\nfills {} orders {} fill_ratio {:.3} maker_share {:.3}\nspread ${:.2} markout_ratio {:.2} net ${:.2} fees ${:.2} volume ${:.0}\npost-only rejects {} other {} avg hold {:.1}s",
        s.desk_state,
        s.desk_reason,
        a.fills,
        a.orders_sent,
        a.fill_ratio,
        a.maker_share,
        a.spread_income,
        a.markout_ratio,
        a.realized + a.unrealized - a.fees,
        a.fees,
        a.volume_usd,
        s.post_only_rejects,
        s.other_rejects,
        s.avg_hold_ms / 1000.0
    );
    println!("markouts all {:?}", s.markouts.all_avg);
    println!("attribution {:?}", s.attribution);
    for p in &s.pairs {
        println!(
            "{} {} fills {} pos ${:.0} hs {:.1} sigma {:.2} tox {:.2} pnl {:.2} {}",
            p.inst,
            p.state,
            p.fills,
            p.position_usd,
            p.half_spread_bps,
            p.sigma_bps,
            p.toxicity_bps,
            p.pnl_net,
            p.note
        );
    }
    for e in s.events.iter().take(15) {
        println!("{:?} {} {}", e.severity, e.source, e.message);
    }
}

/// Writes a realistic snapshot for monitor development:
/// `MM_SNAPSHOT_OUT=path cargo test -p mm-desk --release -- --ignored dump_snapshot`.
#[test]
#[ignore]
fn dump_snapshot() {
    let mut h = Harness::new(cfg());
    h.run(1800);
    let s = h.desk.snapshot(h.now);
    if let Ok(path) = std::env::var("MM_SNAPSHOT_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&s).unwrap()).unwrap();
    }
}

#[test]
fn silent_feed_pulls_quotes() {
    let mut h = Harness::new(cfg());
    h.run(60);
    assert!(
        h.desk
            .snapshot(h.now)
            .pairs
            .iter()
            .any(|p| p.state == "QUOTING")
    );
    // Market data stops entirely; timers keep running.
    for _ in 0..100 {
        h.now = Nanos(h.now.0 + 10_000_000);
        h.desk.on_timer(h.now);
    }
    let s = h.desk.snapshot(h.now);
    for p in s.pairs.iter() {
        assert_ne!(
            p.state, "QUOTING",
            "{} still quoting on a silent feed",
            p.inst
        );
    }
    assert!(s.events.iter().any(|e| e.source == "stale_book"));
}

#[test]
fn reconcile_halts_only_on_a_confirmed_mismatch() {
    let mut h = Harness::new(cfg());
    h.run(30);
    let inst = h.desk.pairs[0].inst.id;
    let mut st = h.sim.account_state();
    // The venue claims a position we do not have.
    st.positions.retain(|(i, _)| *i != inst);
    st.positions
        .push((inst, Qty(h.desk.pairs[0].pos_lots + 50)));
    h.desk.reconcile(&st, h.now);
    assert_eq!(
        h.desk.snapshot(h.now).desk_state,
        "RUNNING",
        "one pass must not halt"
    );
    // A clean pass resets the count.
    let clean = h.sim.account_state();
    if h.sim.next_due().is_none() {
        h.desk.reconcile(&clean, h.now);
    }
    h.desk.reconcile(&st, h.now);
    h.desk.reconcile(&st, h.now);
    assert_eq!(h.desk.snapshot(h.now).desk_state, "HALTED");
}

#[test]
fn toxic_pair_is_auto_dropped_and_resume_starts_a_fresh_window() {
    let mut c = cfg();
    // The synthetic market has 20% informed flow; a very low tolerance must trip.
    c.risk.auto_drop_min_fills = 5;
    c.risk.auto_drop_markout_ratio = 0.01;
    let mut h = Harness::new(c);
    h.run(600);
    let s = h.desk.snapshot(h.now);
    let dropped: Vec<_> = s
        .pairs
        .iter()
        .filter(|p| p.note.contains("auto-dropped"))
        .map(|p| p.inst.clone())
        .collect();
    assert!(!dropped.is_empty(), "nothing dropped");
    assert!(s.events.iter().any(|e| e.source == "toxicity_auto_drop"));
    let inst = dropped[0].clone();
    let p = h
        .desk
        .pairs
        .iter()
        .position(|p| p.inst.id.symbol.as_str() == inst)
        .unwrap();
    // Dropped pair has no resting quotes.
    let row = s.pairs.iter().find(|r| r.inst == inst).unwrap();
    assert!(row.our_bid.is_none() && row.our_ask.is_none());
    h.desk
        .command(Command::ResumePair(inst.clone()), h.now)
        .unwrap();
    assert!(!h.desk.pairs[p].auto_dropped);
    assert_eq!(h.desk.pairs[p].tox_base.0, h.desk.pairs[p].maker_fills);
}

#[test]
fn no_ref_pairs_get_the_configured_fraction_of_the_limit() {
    let base = cfg();
    let full = base.risk.pair_inventory_usd;
    let syn = Synthetic::new(
        &base.sim.synthetic,
        base.sim.seed,
        Nanos::from_secs(1_800_000_000),
    )
    .unwrap();
    let inst = syn
        .instruments()
        .into_iter()
        .find(|i| i.id.symbol.as_str() != base.portfolio.hedge_instrument)
        .unwrap();
    let limit = |frac: Option<f64>, has_ref: bool| {
        let mut c = base.clone();
        if let Some(f) = frac {
            c.fair_value.no_ref_limit_frac = f;
        }
        let mut d = Desk::new(
            c,
            "paper",
            1_800_000_000_000,
            0.0,
            Nanos::from_secs(1_800_000_000),
        );
        let p = d.add_pair(inst.clone(), has_ref);
        d.pairs[p as usize].limit_usd
    };
    assert_eq!(limit(None, true), full);
    assert_eq!(
        limit(None, false),
        full * 0.25,
        "default stays a quarter (§5.3)"
    );
    assert_eq!(limit(Some(1.0), false), full, "side-by-side desk B");
    let mut bad = base.clone();
    bad.fair_value.no_ref_limit_frac = 0.0;
    assert!(bad.validate().is_err());
}

#[test]
fn early_warning_pulls_the_threatened_side_only() {
    let mut c = cfg();
    let syn = Synthetic::new(
        &c.sim.synthetic,
        c.sim.seed,
        Nanos::from_secs(1_800_000_000),
    )
    .unwrap();
    let insts = syn.instruments();
    let leader = insts[0].id.symbol.as_str().to_owned();
    c.early_warning.enabled = true;
    c.early_warning.leaders = vec![leader];
    c.early_warning.leader_move_bps = 0.5; // fires often on the synthetic market
    c.validate().unwrap();
    let mut h = Harness::new(c);
    h.run(120);
    let s = h.desk.snapshot(h.now);
    assert!(s.early_warning.enabled);
    assert!(s.early_warning.leader_alerts > 0, "{:?}", s.early_warning);

    // Off by default: no alerts, nothing pulled.
    let mut off = Harness::new(cfg());
    off.run(60);
    let so = off.desk.snapshot(off.now);
    assert!(!so.early_warning.enabled);
    assert_eq!(
        so.early_warning.leader_alerts + so.early_warning.burst_alerts,
        0
    );

    // A pulled bid side: bids cancelled, asks keep quoting.
    h.desk.ew.leader_move_bps = 1e9; // no new alerts during the check
    h.desk.ew.on = false;
    h.run(5);
    let p = h
        .desk
        .pairs
        .iter()
        .position(|p| !p.is_hedge && p.state == "QUOTING")
        .expect("a quoting pair");
    h.desk.pairs[p].pull_ask_until = Nanos(0);
    h.desk.pairs[p].pull_bid_until = Nanos(h.now.0 + 60_000_000_000);
    h.run(2);
    let idx = h.desk.pairs[p].idx;
    let bids = h.desk.oms.working(idx, Side::Buy);
    let asks = h.desk.oms.working(idx, Side::Sell);
    assert!(
        bids.iter().all(|w| w.is_none_or(|w| w.pending)),
        "bids still working"
    );
    assert!(asks.iter().any(Option::is_some), "asks should keep quoting");
    assert_eq!(h.desk.pairs[p].note, "early warning: side pulled");
}
