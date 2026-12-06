//! OKX trading facade: what the engine wires to.
//!
//! [`OkxTrading::start`] checks the API key (refuses withdraw permission and long/short
//! position mode), fetches the WS `instIdCode`s, then spawns:
//! * `sessions` order-entry sockets ([`OkxTradeProto`], default 2), logged in and kept warm;
//!   [`TradeHandle::send`] routes each batch round-robin to a logged-in session and fails
//!   over to the other when one is down or full;
//! * one private feed ([`OkxPrivateProto`]) for acks/fills/cancels/amends, positions and
//!   equity; its up/down state is a `watch` (down = pull quotes, §5.8);
//!
//! and returns a cloneable [`KillHandle`] with its **own** REST client, so cancel-all works
//! even if the engine task or both sockets are wedged. `OrderAction::CancelAll` is executed
//! through that REST path (open orders → batch cancel), never through a socket.
//!
//! All execution reports arrive on one bounded `mpsc::Receiver<ExecEvent>`.

use super::auth::Credentials;
use super::convert::InstTable;
use super::rest_private::{AccountConfig, CancelReport, OkxPrivateRest};
use super::ws_private::{OkxPrivateProto, PrivateFeedCfg, PrivateHealth};
use super::ws_trade::{OkxTradeProto, TradeCmd, TradeHealth, TradeSessionCfg};
use crate::error::ExchangeError;
use crate::http;
use crate::ws::{self, FeedCounters, WsLink, WsSpec};
use mm_core::config::{OkxCfg, OkxEndpoints};
use mm_core::{ExecEvent, InstrumentId, InstrumentKind, OrderAction, Symbol, Venue};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Upper bound for one REST cancel-all sweep (pages of open orders + batch cancels).
const CANCEL_ALL_DEADLINE: Duration = Duration::from_secs(30);

/// Facade settings (defaults are the production choice).
#[derive(Debug, Clone, PartialEq)]
pub struct OkxTradingCfg {
    /// Order-entry sockets (≥ 1; 2 for failover).
    pub sessions: usize,
    pub session: TradeSessionCfg,
    pub private: PrivateFeedCfg,
    /// Capacity of the `ExecEvent` channel to the engine.
    pub event_buffer: usize,
    /// Capacity of each trade session's command queue.
    pub cmd_buffer: usize,
    /// Instrument kinds swept by cancel-all and reconciliation.
    pub kinds: Vec<InstrumentKind>,
}

impl Default for OkxTradingCfg {
    fn default() -> Self {
        OkxTradingCfg {
            sessions: 2,
            session: TradeSessionCfg::default(),
            private: PrivateFeedCfg::default(),
            event_buffer: 8_192,
            cmd_buffer: 1_024,
            kinds: vec![InstrumentKind::Swap, InstrumentKind::Spot],
        }
    }
}

/// Why [`TradeHandle::send`] could not hand actions to a session. The actions come back so
/// the engine can mark them `NotSent` (or retry cancels).
#[derive(Debug, Clone, PartialEq)]
pub struct SendError {
    pub actions: Vec<OrderAction>,
    pub reason: SendFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendFailure {
    /// No trade session is logged in.
    NoSession,
    /// Every logged-in session's queue is full.
    Backpressure,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} order actions not sent: {:?}",
            self.actions.len(),
            self.reason
        )
    }
}

impl std::error::Error for SendError {}

#[derive(Clone)]
struct SessionLink {
    tx: mpsc::Sender<TradeCmd>,
    health: Arc<TradeHealth>,
}

/// Cloneable handle that routes order actions to the trade sessions.
#[derive(Clone)]
pub struct TradeHandle {
    sessions: Arc<[SessionLink]>,
    rr: Arc<AtomicUsize>,
    kill: KillHandle,
}

impl std::fmt::Debug for TradeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TradeHandle")
            .field("sessions", &self.sessions.len())
            .field("up", &self.sessions_up())
            .finish()
    }
}

impl TradeHandle {
    /// Send a batch. `CancelAll` actions go to the REST kill path (spawned task, reported
    /// through the private feed's `Cancelled` events); everything else goes, cancels first,
    /// to one logged-in session. Never blocks.
    pub fn send(&self, actions: Vec<OrderAction>) -> Result<(), SendError> {
        let (cancel_all, rest): (Vec<OrderAction>, Vec<OrderAction>) = actions
            .into_iter()
            .partition(|a| matches!(a, OrderAction::CancelAll { .. }));
        for a in cancel_all {
            if let OrderAction::CancelAll { inst } = a {
                drop(self.kill.spawn_cancel_all(inst));
            }
        }
        if rest.is_empty() {
            return Ok(());
        }
        let n = self.sessions.len();
        let start = self.rr.fetch_add(1, Ordering::Relaxed);
        let mut cmd = TradeCmd {
            actions: rest,
            enq: Instant::now(),
        };
        let mut any_up = false;
        for k in 0..n {
            let s = &self.sessions[(start + k) % n];
            if !s.health.is_up() {
                continue;
            }
            any_up = true;
            match s.tx.try_send(cmd) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(c) | mpsc::error::TrySendError::Closed(c)) => {
                    cmd = c;
                }
            }
        }
        Err(SendError {
            actions: cmd.actions,
            reason: if any_up {
                SendFailure::Backpressure
            } else {
                SendFailure::NoSession
            },
        })
    }

    /// Number of logged-in trade sessions.
    pub fn sessions_up(&self) -> usize {
        self.sessions.iter().filter(|s| s.health.is_up()).count()
    }

    /// Per-session health (login state, request counters, op round-trip times).
    pub fn session_health(&self) -> Vec<Arc<TradeHealth>> {
        self.sessions.iter().map(|s| s.health.clone()).collect()
    }

    pub fn kill(&self) -> &KillHandle {
        &self.kill
    }
}

/// Cancel-everything path over REST with its own client. Clone freely (kill-switch task,
/// Telegram handler, signal handler).
#[derive(Clone, Debug)]
pub struct KillHandle {
    rest: OkxPrivateRest,
    kinds: Arc<[InstrumentKind]>,
}

impl KillHandle {
    pub fn new(rest: OkxPrivateRest, kinds: &[InstrumentKind]) -> KillHandle {
        KillHandle {
            rest,
            kinds: kinds.into(),
        }
    }

    /// Cancel every open order on the account (all configured kinds, including orders on
    /// instruments not in our table and orders without a client id).
    pub async fn cancel_all(&self) -> CancelReport {
        match tokio::time::timeout(CANCEL_ALL_DEADLINE, self.rest.cancel_all(&self.kinds)).await {
            Ok(r) => r,
            Err(_) => CancelReport {
                errors: vec![format!(
                    "cancel-all did not finish within {CANCEL_ALL_DEADLINE:?}"
                )],
                ..CancelReport::default()
            },
        }
    }

    /// Cancel every open order on one instrument.
    pub async fn cancel_all_for(&self, inst: InstrumentId) -> Result<CancelReport, ExchangeError> {
        tokio::time::timeout(CANCEL_ALL_DEADLINE, self.rest.cancel_all_for(inst))
            .await
            .map_err(|_| ExchangeError::Timeout(CANCEL_ALL_DEADLINE))?
    }

    /// Arm (10–120 s) or disarm (0) OKX's dead man's switch.
    pub async fn cancel_all_after(&self, timeout_secs: u32) -> Result<i64, ExchangeError> {
        self.rest.cancel_all_after(timeout_secs).await
    }

    /// Fire-and-forget cancel-all (whole account for `None`); the report is logged.
    pub fn spawn_cancel_all(&self, inst: Option<InstrumentId>) -> JoinHandle<()> {
        let k = self.clone();
        tokio::spawn(async move {
            let report = match inst {
                None => k.cancel_all().await,
                Some(i) => match k.cancel_all_for(i).await {
                    Ok(r) => r,
                    Err(e) => CancelReport {
                        errors: vec![e.to_string()],
                        ..CancelReport::default()
                    },
                },
            };
            log_cancel_report(inst, &report);
        })
    }

    pub fn rest(&self) -> &OkxPrivateRest {
        &self.rest
    }
}

fn log_cancel_report(inst: Option<InstrumentId>, r: &CancelReport) {
    let scope = inst.map_or_else(|| "account".to_owned(), |i| i.to_string());
    if r.is_clean() {
        info!(%scope, requested = r.requested, accepted = r.accepted, "REST cancel-all done");
    } else {
        error!(%scope, requested = r.requested, accepted = r.accepted, refused = ?r.refused,
            errors = ?r.errors, "REST cancel-all incomplete");
    }
}

/// State of the cancel-all-after refresher, readable by the risk/kill-switch task.
#[derive(Debug, Default)]
pub struct CaaStatus {
    /// Wall-clock ms of the last successful refresh (0 = never).
    pub last_ok_ms: AtomicI64,
    pub consecutive_failures: AtomicU64,
    pub total_failures: AtomicU64,
}

/// Refresh OKX cancel-all-after every `every` with `timeout_secs` (10–120). If the engine
/// dies or loses the network, OKX cancels all orders `timeout_secs` after the last refresh.
/// On shutdown the switch is left armed on purpose. OKX allows 1 request/s on this endpoint.
pub fn spawn_cancel_all_after_refresher(
    kill: KillHandle,
    timeout_secs: u32,
    every: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(JoinHandle<()>, Arc<CaaStatus>), ExchangeError> {
    if !(10..=120).contains(&timeout_secs) {
        return Err(ExchangeError::Config(format!(
            "cancel-all-after timeout must be 10..=120 s, got {timeout_secs}"
        )));
    }
    if every < Duration::from_secs(1) || every.as_secs() >= u64::from(timeout_secs) / 2 {
        return Err(ExchangeError::Config(format!(
            "cancel-all-after refresh every {every:?} must be ≥ 1 s and < half the {timeout_secs} s timeout"
        )));
    }
    let status = Arc::new(CaaStatus::default());
    let st = status.clone();
    let h = tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = shutdown.changed() => {
                    if r.is_err() || *shutdown.borrow() {
                        info!("cancel-all-after refresher stopping; switch stays armed");
                        return;
                    }
                    continue;
                }
            }
            match kill.cancel_all_after(timeout_secs).await {
                Ok(_) => {
                    st.last_ok_ms
                        .store(mm_core::clock::now().as_millis(), Ordering::Relaxed);
                    st.consecutive_failures.store(0, Ordering::Relaxed);
                }
                Err(e) => {
                    let n = st.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
                    st.total_failures.fetch_add(1, Ordering::Relaxed);
                    error!(error = %e, consecutive = n, "cancel-all-after refresh failed");
                }
            }
        }
    });
    Ok((h, status))
}

/// Everything [`OkxTrading::start`] returns.
pub struct OkxTrading {
    pub trade: TradeHandle,
    pub events: mpsc::Receiver<ExecEvent>,
    pub kill: KillHandle,
    /// Signed REST for reconciliation (`account_state`, `positions`, `trade_fee`, …).
    pub rest: OkxPrivateRest,
    pub private: Arc<PrivateHealth>,
    pub account: AccountConfig,
    pub counters: Vec<(String, Arc<FeedCounters>)>,
    pub tasks: Vec<JoinHandle<()>>,
    /// Keeps the private feed's (unused) command channel open.
    _private_cmd: mpsc::Sender<()>,
}

fn endpoints(cfg: &OkxCfg, demo: bool) -> &OkxEndpoints {
    if demo { &cfg.demo } else { &cfg.live }
}

impl OkxTrading {
    /// Check the key, fetch instIdCodes, spawn sessions and the private feed.
    pub async fn start(
        cfg: &OkxCfg,
        tcfg: OkxTradingCfg,
        creds: Credentials,
        instruments: InstTable,
        shutdown: watch::Receiver<bool>,
    ) -> Result<OkxTrading, ExchangeError> {
        if tcfg.sessions == 0 || tcfg.event_buffer == 0 || tcfg.cmd_buffer == 0 {
            return Err(ExchangeError::Config(
                "sessions, event_buffer and cmd_buffer must be > 0".into(),
            ));
        }
        let demo = creds.is_demo();
        let ep = endpoints(cfg, demo);
        let creds = Arc::new(creds);
        warn!(demo, rest = %ep.rest_url, ws = %ep.ws_private, "starting OKX trading connector");

        let rest = OkxPrivateRest::new(
            http::client()?,
            &ep.rest_url,
            creds.clone(),
            instruments.clone(),
        );
        let account = rest.check_permissions().await?;
        // Separate client for the kill path: shares no connection pool with the engine.
        let kill = KillHandle::new(
            OkxPrivateRest::new(
                http::client()?,
                &ep.rest_url,
                creds.clone(),
                instruments.clone(),
            ),
            &tcfg.kinds,
        );

        let mut codes: HashMap<Symbol, i64> = HashMap::new();
        let mut kinds: Vec<InstrumentKind> = instruments.values().map(|i| i.kind).collect();
        kinds.sort_by_key(|k| *k as u8);
        kinds.dedup();
        for k in kinds {
            let c = rest.inst_id_codes(k).await?;
            codes.extend(c.into_iter().filter(|(s, _)| instruments.contains_key(s)));
        }
        let missing: Vec<String> = instruments
            .keys()
            .filter(|s| !codes.contains_key(*s))
            .map(|s| s.as_str().to_owned())
            .collect();
        if !missing.is_empty() {
            warn!(
                ?missing,
                "no instIdCode for these instruments; their WS orders use instId"
            );
        }
        let codes = Arc::new(codes);

        let (ev_tx, ev_rx) = mpsc::channel::<ExecEvent>(tcfg.event_buffer);
        let mut tasks = Vec::new();
        let mut counters = Vec::new();
        let spec = |name: String, conn_id: u16| WsSpec {
            name,
            venue: Venue::Okx,
            conn_id,
            url: ep.ws_private.clone(),
            ping_every: Some(Duration::from_secs(cfg.ws_ping_secs.max(1))),
            idle_timeout: Duration::from_secs(cfg.ws_idle_timeout_secs.max(5)),
            connect_timeout: Duration::from_secs(10),
        };
        let link = |c: Arc<FeedCounters>| WsLink {
            events: ev_tx.clone(),
            raw: None,
            shutdown: shutdown.clone(),
            counters: c,
        };

        // Private feed first so acks for the first orders are not missed.
        let private = Arc::new(PrivateHealth::default());
        let pc = Arc::new(FeedCounters::default());
        let (private_cmd, private_rx) = mpsc::channel::<()>(1);
        let proto = OkxPrivateProto::new(
            "okx-private".into(),
            creds.clone(),
            instruments.clone(),
            tcfg.private.clone(),
            private.clone(),
            pc.clone(),
        );
        tasks.push(tokio::spawn(ws::run(
            spec("okx-private".into(), 100),
            proto,
            private_rx,
            link(pc.clone()),
        )));
        counters.push(("okx-private".to_owned(), pc));

        let mut sessions = Vec::with_capacity(tcfg.sessions);
        for i in 0..tcfg.sessions {
            let name = format!("okx-trade-{i}");
            let health = Arc::new(TradeHealth::default());
            let c = Arc::new(FeedCounters::default());
            let (tx, rx) = mpsc::channel::<TradeCmd>(tcfg.cmd_buffer);
            let letter = char::from(b'a' + (i % 26) as u8);
            let proto = OkxTradeProto::new(
                name.clone(),
                letter,
                creds.clone(),
                instruments.clone(),
                codes.clone(),
                tcfg.session.clone(),
                health.clone(),
                c.clone(),
            );
            tasks.push(tokio::spawn(ws::run(
                spec(name.clone(), 101 + i as u16),
                proto,
                rx,
                link(c.clone()),
            )));
            counters.push((name, c));
            sessions.push(SessionLink { tx, health });
        }

        Ok(OkxTrading {
            trade: TradeHandle {
                sessions: sessions.into(),
                rr: Arc::new(AtomicUsize::new(0)),
                kill: kill.clone(),
            },
            events: ev_rx,
            kill,
            rest,
            private,
            account,
            counters,
            tasks,
            _private_cmd: private_cmd,
        })
    }

    /// Wait (bounded) until the private feed and at least one trade session are up.
    pub async fn wait_ready(&self, within: Duration) -> Result<(), ExchangeError> {
        let deadline = tokio::time::Instant::now() + within;
        let mut w = self.private.watch();
        loop {
            if self.private.is_up() && self.trade.sessions_up() > 0 {
                return Ok(());
            }
            let step = tokio::time::sleep(Duration::from_millis(50));
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ExchangeError::Timeout(within));
                }
                _ = w.changed() => {}
                _ = step => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::convert::tests::table;
    use mm_core::{ClOrdId, OrdType, OrderReason, OrderRequest, Px, Qty, Side};

    fn handle(n: usize, up: &[bool], cap: usize) -> (TradeHandle, Vec<mpsc::Receiver<TradeCmd>>) {
        let mut links = Vec::new();
        let mut rxs = Vec::new();
        for &is_up in up.iter().take(n) {
            let (tx, rx) = mpsc::channel(cap);
            let h = Arc::new(TradeHealth::default());
            h.logged_in.store(is_up, Ordering::Relaxed);
            links.push(SessionLink { tx, health: h });
            rxs.push(rx);
        }
        let creds = Arc::new(Credentials::new("k".into(), "s".into(), "p".into(), true));
        let http = reqwest::Client::new();
        let kill = KillHandle::new(
            OkxPrivateRest::new(http, "http://127.0.0.1:9", creds, table()),
            &[InstrumentKind::Swap],
        );
        (
            TradeHandle {
                sessions: links.into(),
                rr: Arc::new(AtomicUsize::new(0)),
                kill,
            },
            rxs,
        )
    }

    fn place(id: &str) -> OrderAction {
        OrderAction::Place(OrderRequest {
            cl_ord_id: ClOrdId::parse(id).unwrap(),
            inst: InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap()),
            side: Side::Sell,
            ord_type: OrdType::PostOnly,
            px: Some(Px(10_000)),
            qty: Qty(1),
            reduce_only: false,
            reason: OrderReason::Quote,
        })
    }

    #[test]
    fn round_robin_and_failover() {
        let (h, mut rx) = handle(2, &[true, true], 4);
        h.send(vec![place("a1")]).unwrap();
        h.send(vec![place("a2")]).unwrap();
        assert!(rx[0].try_recv().is_ok());
        assert!(rx[1].try_recv().is_ok());

        let (h, mut rx) = handle(2, &[false, true], 4);
        for i in 0..3 {
            h.send(vec![place(&format!("b{i}"))]).unwrap();
        }
        assert!(rx[0].try_recv().is_err());
        assert_eq!(std::iter::from_fn(|| rx[1].try_recv().ok()).count(), 3);
    }

    #[test]
    fn no_session_and_backpressure_return_actions() {
        let (h, _rx) = handle(2, &[false, false], 4);
        let e = h.send(vec![place("c1")]).unwrap_err();
        assert_eq!(e.reason, SendFailure::NoSession);
        assert_eq!(e.actions.len(), 1);

        let (h, _rx) = handle(1, &[true], 1);
        h.send(vec![place("d1")]).unwrap();
        let e = h.send(vec![place("d2")]).unwrap_err();
        assert_eq!(e.reason, SendFailure::Backpressure);
        assert_eq!(e.actions, vec![place("d2")]);
    }

    #[tokio::test]
    async fn cancel_all_goes_to_rest_not_sessions() {
        let (h, mut rx) = handle(1, &[true], 4);
        h.send(vec![OrderAction::CancelAll { inst: None }]).unwrap();
        assert!(rx[0].try_recv().is_err());
    }

    #[tokio::test]
    async fn refresher_validates() {
        let (h, _rx) = handle(1, &[true], 1);
        let (_tx, srx) = watch::channel(false);
        assert!(
            spawn_cancel_all_after_refresher(
                h.kill().clone(),
                5,
                Duration::from_secs(1),
                srx.clone()
            )
            .is_err()
        );
        assert!(
            spawn_cancel_all_after_refresher(h.kill().clone(), 30, Duration::from_secs(20), srx)
                .is_err()
        );
    }
}
