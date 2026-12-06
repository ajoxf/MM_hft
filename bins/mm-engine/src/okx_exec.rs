//! The real OKX order path as an [`ExecVenue`]: order-entry WebSockets, the private orders
//! feed, REST cancel-all for the kill switch, OKX's own cancel-all-after dead-man switch,
//! and a REST poller for reconciliation.

use crate::core::ExecVenue;
use anyhow::{Context, Result, bail};
use mm_core::config::Config;
use mm_core::{
    AccountState, ExecEvent, Instrument, InstrumentKind, Nanos, OrderAction, RejectReason,
};
use mm_exchange::okx::auth::Credentials;
use mm_exchange::okx::trading::{
    CaaStatus, KillHandle, OkxTrading, OkxTradingCfg, spawn_cancel_all_after_refresher,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{error, info, warn};

/// A REST account snapshot older than this is not used for reconciliation.
const SNAPSHOT_MAX_AGE_NS: i64 = 2_000_000_000;

pub struct OkxVenue {
    /// Kept whole: it also holds the private feed's command channel open.
    t: OkxTrading,
    rt: tokio::runtime::Handle,
    /// Reports made up locally for actions that could not be sent.
    local: Vec<ExecEvent>,
    acct: Arc<Mutex<Option<(AccountState, i64)>>>,
    caa: Arc<CaaStatus>,
}

fn now_ns() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

impl OkxVenue {
    pub fn kill_handle(&self) -> KillHandle {
        self.t.kill.clone()
    }
}

impl ExecVenue for OkxVenue {
    fn submit(&mut self, actions: &[OrderAction], now: Nanos) {
        if let Err(e) = self.t.trade.send(actions.to_vec()) {
            warn!(reason = ?e.reason, n = e.actions.len(), "actions not sent");
            for a in e.actions {
                match a {
                    OrderAction::Place(r) => self.local.push(ExecEvent::Rejected {
                        cl_ord_id: r.cl_ord_id,
                        reason: RejectReason::NotSent,
                        code: 0,
                        ts: now,
                    }),
                    OrderAction::Cancel { cl_ord_id, .. } => {
                        self.local.push(ExecEvent::CancelRejected {
                            cl_ord_id,
                            code: 0,
                            ts: now,
                        })
                    }
                    OrderAction::Amend { cl_ord_id, .. } => {
                        self.local.push(ExecEvent::AmendRejected {
                            cl_ord_id,
                            code: 0,
                            ts: now,
                        })
                    }
                    // Cancel-all never needs a session: go straight to REST.
                    OrderAction::CancelAll { inst } => {
                        let _g = self.rt.enter();
                        drop(self.t.kill.spawn_cancel_all(inst));
                    }
                }
            }
        }
    }

    fn poll(&mut self, _now: Nanos, out: &mut Vec<ExecEvent>) {
        out.append(&mut self.local);
        for _ in 0..10_000 {
            match self.t.events.try_recv() {
                Ok(e) => out.push(e),
                Err(_) => break,
            }
        }
    }

    fn cancel_all_now(&mut self, _now: Nanos) {
        let _g = self.rt.enter();
        drop(self.t.kill.spawn_cancel_all(None));
    }

    fn account_state(&mut self, _now: Nanos) -> Option<AccountState> {
        let mut g = match self.acct.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        // Each snapshot is used once, and only while fresh.
        match g.take() {
            Some((st, ts)) if now_ns() - ts < SNAPSHOT_MAX_AGE_NS => Some(st),
            _ => None,
        }
    }

    fn link_up(&self) -> bool {
        // Quoting without OKX's dead-man switch armed is not allowed: two failed refreshes
        // in a row count as a link failure (the desk pulls quotes).
        let caa_ok = self
            .caa
            .consecutive_failures
            .load(std::sync::atomic::Ordering::Relaxed)
            < 2;
        self.t.trade.sessions_up() > 0 && self.t.private.is_up() && caa_ok
    }
}

/// Which keys these are, so `main` can apply the live gate before anything is sent.
pub fn credentials() -> Result<Credentials> {
    Credentials::from_env().context(
        "OKX credentials: set OKX_API_KEY, OKX_SECRET_KEY, OKX_PASSPHRASE and OKX_DEMO_MODE in .env",
    )
}

/// Connect, check the key, refuse to start over existing positions, arm the dead-man switch.
pub async fn start(
    cfg: &Config,
    creds: Credentials,
    instruments: &[Instrument],
    shutdown: watch::Receiver<bool>,
) -> Result<OkxVenue> {
    let table: Arc<HashMap<_, _>> = Arc::new(
        instruments
            .iter()
            .map(|i| (i.id.symbol, i.clone()))
            .collect(),
    );
    // `start` refuses keys that can withdraw, keys without trade permission, and long/short mode.
    let t = OkxTrading::start(
        &cfg.venues.okx,
        OkxTradingCfg::default(),
        creds,
        table,
        shutdown.clone(),
    )
    .await
    .context("starting the OKX trading connector")?;
    t.wait_ready(Duration::from_secs(20))
        .await
        .context("OKX order sessions / private feed did not come up within 20 s")?;
    info!(
        sessions = t.trade.sessions_up(),
        "OKX order path ready (private feed logged in)"
    );
    // Startup reconcile (brief §5.7): nothing of ours may already be on the account.
    let st = t
        .rest
        .account_state(&[InstrumentKind::Swap])
        .await
        .context("reading OKX positions and open orders")?;
    let held: Vec<String> = st
        .positions
        .iter()
        .filter(|(i, q)| q.0 != 0 && instruments.iter().any(|x| x.id == *i))
        .map(|(i, q)| format!("{} {} lots", i.symbol, q.0))
        .collect();
    if !held.is_empty() {
        bail!(
            "the account already holds positions in instruments this run would quote: {}. \
             Close them on OKX (or leave those pairs out with --inst) and restart.",
            held.join(", ")
        );
    }
    if !st.open_orders.is_empty() {
        warn!(
            n = st.open_orders.len(),
            "open orders on the account at startup; cancel-all runs before quoting"
        );
    }
    info!(
        equity_usd = format!("{:.2}", st.equity_usd),
        available_usd = format!("{:.2}", st.available_usd),
        "OKX account"
    );
    if st.equity_usd < cfg.capital_usd * 0.5 {
        warn!(
            equity = st.equity_usd,
            capital = cfg.capital_usd,
            "account equity is well below capital_usd: limits are sized for capital_usd, lower it"
        );
    }
    let caa_secs = u32::try_from(cfg.engine.cancel_all_after_secs).unwrap_or(15);
    let (caa_task, caa) = spawn_cancel_all_after_refresher(
        t.kill.clone(),
        caa_secs,
        Duration::from_secs(u64::from(caa_secs / 3).max(3)),
        shutdown.clone(),
    )
    .context("arming OKX cancel-all-after")?;
    // Reconciliation poller.
    let acct: Arc<Mutex<Option<(AccountState, i64)>>> = Arc::new(Mutex::new(None));
    let every = Duration::from_secs(cfg.engine.reconcile_secs.max(2));
    let (rest, a2, mut sd) = (t.rest.clone(), acct.clone(), shutdown);
    let poller = tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let t0 = now_ns();
                    match tokio::time::timeout(Duration::from_secs(5), rest.account_state(&[InstrumentKind::Swap])).await {
                        Ok(Ok(st)) => match a2.lock() {
                            Ok(mut g) => *g = Some((st, t0)),
                            Err(p) => *p.into_inner() = Some((st, t0)),
                        },
                        Ok(Err(e)) => warn!(error = %e, "reconcile snapshot failed"),
                        Err(_) => warn!("reconcile snapshot timed out"),
                    }
                }
                r = sd.changed() => {
                    if r.is_err() || *sd.borrow() { return; }
                }
            }
        }
    });
    let mut t = t;
    t.tasks.push(caa_task);
    t.tasks.push(poller);
    if t.trade.sessions_up() == 0 {
        error!("no order session is up after wait_ready");
    }
    Ok(OkxVenue {
        t,
        rt: tokio::runtime::Handle::current(),
        local: Vec::new(),
        acct,
        caa,
    })
}
