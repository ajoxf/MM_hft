//! Order-entry WebSocket session on OKX's private endpoint (brief §2A.4). The facade
//! ([`super::trading`]) runs two of these, logged in once and kept warm, and routes each
//! command to a healthy one.
//!
//! Single source of truth: **acks, fills, cancels and amends come from the private `orders`
//! channel** ([`super::ws_private`]), never from the op responses here. The op response is
//! used only to (a) turn a refused request into `Rejected` / `CancelRejected` /
//! `AmendRejected` and (b) measure request round-trip time.
//!
//! Request ids are `{session letter}{counter}` (alphanumeric, ≤ 32, unique per connection);
//! a bounded map id → client order ids resolves responses. Requests that were in flight
//! when the socket dropped: cancels become `CancelRejected` and amends `AmendRejected` (code
//! 0) so the OMS re-sends them; places get **no** event, because the order may be live on
//! OKX: the private feed or REST reconciliation settles them. Never report a possibly-live
//! order as rejected (it would become an orphan quote).
//!
//! OKX v5 (docs read 2026-12-06): the WS ops take `instIdCode` (integer, from
//! `/api/v5/public/instruments`, different in demo). We send `instIdCode` when we have it and
//! fall back to `instId` otherwise; see docs/10_OKX_TRADING.md.

use super::auth::{Credentials, ws_timestamp_now};
use super::convert::{InstTable, lookup, px_str, sz_str};
use super::errors::OkxCode;
use crate::ws::{FeedCounters, Flow, WsProtocol};
use mm_core::clock::now;
use mm_core::{
    ClOrdId, ExecEvent, Instrument, InstrumentKind, Nanos, OrdType, OrderAction, OrderRequest,
    RejectReason, Symbol,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

/// Orders per batch op (OKX maximum for batch-orders / batch-cancel-orders / batch-amend-orders).
pub const WS_BATCH_MAX: usize = 20;
/// In-flight requests without an answer after this long are forgotten (and counted).
const INFLIGHT_TTL: Duration = Duration::from_secs(30);
/// Hard cap on the in-flight map.
const INFLIGHT_CAP: usize = 8_192;

/// `cancelSource` on the orders channel when a post-only order would have taken liquidity
/// and was cancelled instead (verified in the v5 docs, 2026-12-06: "31: The post-only order
/// will take liquidity in taker orders"). OKX does not refuse such an order at the op level;
/// it accepts and cancels it, so the post-only-cross signal arrives on the private feed.
pub const CANCEL_SOURCE_POST_ONLY: &str = "31";
/// Amend refused because the new price would make a post-only order take (verified 51511:
/// "Modification failed as the order price did not meet the requirement for Post Only").
pub const SCODE_AMEND_POST_ONLY: &str = "51511";
/// UNVERIFIED: some OKX gateways have been reported to refuse a crossing post-only order at
/// the op level instead of cancelling it with cancelSource 31. No such sCode appears in the
/// current v5 error table (51019/51120 are unrelated: options net-long / minimum amount), so
/// this list is empty. Fill it only from an observed demo response.
pub const SCODES_POST_ONLY_CROSS_UNVERIFIED: &[&str] = &[];

/// Map an op-level `sCode` (or top-level `code`) to a reject reason.
pub fn reject_reason(code: &str) -> RejectReason {
    let base = code.split('_').next().unwrap_or(code);
    if SCODES_POST_ONLY_CROSS_UNVERIFIED.contains(&base) {
        return RejectReason::PostOnlyCross;
    }
    match base {
        // 50011 rate limit (per endpoint), 50061 sub-account order rate limit.
        "50011" | "50061" => RejectReason::RateLimited,
        "51008" => RejectReason::InsufficientMargin,
        // Parameter / size / price / instrument problems: our bug.
        "51000" | "51001" | "51005" | "51006" | "51007" | "51016" | "51020" | "51116" | "51120"
        | "51121" | "51137" | "51138" | "60013" => RejectReason::InvalidOrder,
        _ => RejectReason::Other,
    }
}

fn code_u32(code: &str) -> u32 {
    code.split('_')
        .next()
        .and_then(|c| c.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

/// A batch of actions for one session. `enq` is when the engine queued it; places and amends
/// older than `max_queue_age` at send time are refused as `NotSent` (a quote computed from a
/// stale book must not go out after a reconnect).
#[derive(Debug, Clone, PartialEq)]
pub struct TradeCmd {
    pub actions: Vec<OrderAction>,
    pub enq: Instant,
}

/// Per-session settings.
#[derive(Debug, Clone, PartialEq)]
pub struct TradeSessionCfg {
    /// `tdMode` for SWAP orders: `cross` (default) or `isolated`.
    pub td_mode_swap: String,
    /// `tdMode` for SPOT orders: `cash` in spot/futures mode, `cross` in multi-currency.
    pub td_mode_spot: String,
    /// `expTime` = now + this, on place and amend requests (OKX drops the request after it).
    /// Requires our clock to be in sync with OKX (the engine's clock gate).
    pub exp_time_ms: Option<u64>,
    pub max_queue_age: Duration,
}

impl Default for TradeSessionCfg {
    fn default() -> Self {
        TradeSessionCfg {
            td_mode_swap: "cross".into(),
            td_mode_spot: "cash".into(),
            exp_time_ms: Some(5_000),
            max_queue_age: Duration::from_millis(500),
        }
    }
}

/// Health and latency of one trade session, shared with the facade.
#[derive(Debug, Default)]
pub struct TradeHealth {
    pub logged_in: AtomicBool,
    pub requests: AtomicU64,
    pub refused_items: AtomicU64,
    pub not_sent: AtomicU64,
    pub expired_inflight: AtomicU64,
    /// Op request → op response round trip, µs.
    pub rtt_last_us: AtomicU64,
    pub rtt_max_us: AtomicU64,
    pub rtt_sum_us: AtomicU64,
    pub rtt_count: AtomicU64,
}

impl TradeHealth {
    pub fn is_up(&self) -> bool {
        self.logged_in.load(Ordering::Acquire)
    }

    fn record_rtt(&self, us: u64) {
        self.rtt_last_us.store(us, Ordering::Relaxed);
        self.rtt_max_us.fetch_max(us, Ordering::Relaxed);
        self.rtt_sum_us.fetch_add(us, Ordering::Relaxed);
        self.rtt_count.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Place,
    Cancel,
    Amend,
}

#[derive(Debug)]
struct Inflight {
    kind: OpKind,
    ids: Vec<ClOrdId>,
    sent: Instant,
}

pub struct OkxTradeProto {
    name: String,
    letter: char,
    creds: Arc<Credentials>,
    insts: InstTable,
    codes: Arc<HashMap<Symbol, i64>>,
    cfg: TradeSessionCfg,
    health: Arc<TradeHealth>,
    counters: Arc<FeedCounters>,
    logged_in: bool,
    next_id: u64,
    inflight: HashMap<String, Inflight>,
}

#[derive(Deserialize)]
struct OpResp<'a> {
    #[serde(borrow, default)]
    id: Option<&'a str>,
    #[serde(borrow, default)]
    op: Option<&'a str>,
    #[serde(borrow, default)]
    event: Option<&'a str>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    data: Vec<OpItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpItem {
    #[serde(default)]
    cl_ord_id: String,
    #[serde(default)]
    s_code: String,
    #[serde(default)]
    s_msg: String,
}

impl OkxTradeProto {
    /// `letter` distinguishes request ids of the sessions in logs (`a`, `b`, …).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        letter: char,
        creds: Arc<Credentials>,
        insts: InstTable,
        codes: Arc<HashMap<Symbol, i64>>,
        cfg: TradeSessionCfg,
        health: Arc<TradeHealth>,
        counters: Arc<FeedCounters>,
    ) -> OkxTradeProto {
        OkxTradeProto {
            name,
            letter: if letter.is_ascii_alphabetic() {
                letter
            } else {
                't'
            },
            creds,
            insts,
            codes,
            cfg,
            health,
            counters,
            logged_in: false,
            next_id: 0,
            inflight: HashMap::new(),
        }
    }

    fn set_up(&mut self, up: bool) {
        self.logged_in = up;
        self.health.logged_in.store(up, Ordering::Release);
    }

    fn new_id(&mut self) -> String {
        self.next_id += 1;
        format!("{}{}", self.letter, self.next_id)
    }

    fn inst_key(&self, inst: &Instrument) -> (&'static str, Value) {
        match self.codes.get(&inst.id.symbol) {
            Some(c) => ("instIdCode", json!(c)),
            None => ("instId", json!(inst.id.symbol.as_str())),
        }
    }

    fn exp_time(&self) -> Option<String> {
        self.cfg
            .exp_time_ms
            .map(|ms| (now().as_millis() + ms as i64).to_string())
    }

    fn place_arg(&self, r: &OrderRequest) -> Result<Value, String> {
        let inst = lookup(&self.insts, r.inst.symbol.as_str()).map_err(|e| e.to_string())?;
        let mut a = serde_json::Map::new();
        let (k, v) = self.inst_key(inst);
        a.insert(k.into(), v);
        let td = match inst.kind {
            InstrumentKind::Swap => &self.cfg.td_mode_swap,
            InstrumentKind::Spot => &self.cfg.td_mode_spot,
        };
        a.insert("tdMode".into(), json!(td));
        a.insert("clOrdId".into(), json!(r.cl_ord_id.as_str()));
        a.insert("side".into(), json!(r.side.as_str()));
        let ord_type = match r.ord_type {
            OrdType::PostOnly => "post_only",
            OrdType::Limit => "limit",
            OrdType::Ioc => "ioc",
            OrdType::Market => "market",
        };
        a.insert("ordType".into(), json!(ord_type));
        a.insert(
            "sz".into(),
            json!(sz_str(inst, r.qty).map_err(|e| e.to_string())?),
        );
        match (r.ord_type, r.px) {
            (OrdType::Market, _) => {
                if inst.kind == InstrumentKind::Spot {
                    // Spot market sizes default to quote for buys; we always mean base.
                    a.insert("tgtCcy".into(), json!("base_ccy"));
                }
            }
            (_, Some(px)) => {
                a.insert(
                    "px".into(),
                    json!(px_str(inst, px).map_err(|e| e.to_string())?),
                );
            }
            (_, None) => return Err("limit-style order without a price".into()),
        }
        if r.qty.0 <= 0 {
            return Err("size must be positive".into());
        }
        if r.reduce_only {
            a.insert("reduceOnly".into(), json!(true));
        }
        Ok(Value::Object(a))
    }

    fn cancel_arg(&self, inst_sym: &Symbol, id: &ClOrdId) -> Result<Value, String> {
        let inst = lookup(&self.insts, inst_sym.as_str()).map_err(|e| e.to_string())?;
        let (k, v) = self.inst_key(inst);
        let mut a = serde_json::Map::new();
        a.insert(k.into(), v);
        a.insert("clOrdId".into(), json!(id.as_str()));
        Ok(Value::Object(a))
    }

    fn amend_arg(&self, action: &OrderAction, req_id: &str) -> Result<Value, String> {
        let OrderAction::Amend {
            inst,
            cl_ord_id,
            new_px,
            new_qty,
        } = action
        else {
            return Err("not an amend".into());
        };
        if new_px.is_none() && new_qty.is_none() {
            return Err("amend without new price or size".into());
        }
        let i = lookup(&self.insts, inst.symbol.as_str()).map_err(|e| e.to_string())?;
        let (k, v) = self.inst_key(i);
        let mut a = serde_json::Map::new();
        a.insert(k.into(), v);
        a.insert("clOrdId".into(), json!(cl_ord_id.as_str()));
        a.insert("reqId".into(), json!(req_id));
        if let Some(q) = new_qty {
            if q.0 <= 0 {
                return Err("amend size must be positive".into());
            }
            a.insert(
                "newSz".into(),
                json!(sz_str(i, *q).map_err(|e| e.to_string())?),
            );
        }
        if let Some(p) = new_px {
            a.insert(
                "newPx".into(),
                json!(px_str(i, *p).map_err(|e| e.to_string())?),
            );
        }
        Ok(Value::Object(a))
    }

    /// Event for an action that never reached OKX.
    fn unsent(action: &OrderAction, reason: RejectReason, ts: Nanos) -> Option<ExecEvent> {
        match action {
            OrderAction::Place(r) => Some(ExecEvent::Rejected {
                cl_ord_id: r.cl_ord_id,
                reason,
                code: 0,
                ts,
            }),
            OrderAction::Cancel { cl_ord_id, .. } => Some(ExecEvent::CancelRejected {
                cl_ord_id: *cl_ord_id,
                code: 0,
                ts,
            }),
            OrderAction::Amend { cl_ord_id, .. } => Some(ExecEvent::AmendRejected {
                cl_ord_id: *cl_ord_id,
                code: 0,
                ts,
            }),
            // Routed to REST by the facade; nothing to report per order.
            OrderAction::CancelAll { .. } => None,
        }
    }

    fn refuse_all(&self, actions: &[OrderAction], reason: RejectReason, out: &mut Vec<ExecEvent>) {
        let ts = now();
        for a in actions {
            if let Some(ev) = Self::unsent(a, reason, ts) {
                self.health.not_sent.fetch_add(1, Ordering::Relaxed);
                out.push(ev);
            }
        }
    }

    fn expire_inflight(&mut self) {
        let before = self.inflight.len();
        self.inflight.retain(|_, f| f.sent.elapsed() < INFLIGHT_TTL);
        if self.inflight.len() >= INFLIGHT_CAP {
            // Pathological: drop the oldest half rather than grow without bound.
            let mut v: Vec<(String, Instant)> = self
                .inflight
                .iter()
                .map(|(k, f)| (k.clone(), f.sent))
                .collect();
            v.sort_by_key(|(_, t)| *t);
            for (k, _) in v.into_iter().take(INFLIGHT_CAP / 2) {
                self.inflight.remove(&k);
            }
        }
        let gone = before.saturating_sub(self.inflight.len());
        if gone > 0 {
            self.health
                .expired_inflight
                .fetch_add(gone as u64, Ordering::Relaxed);
            warn!(conn = %self.name, gone, "OKX never answered some order requests; forgotten");
        }
    }

    /// Send one op with ≤ 20 args.
    fn send_op(
        &mut self,
        kind: OpKind,
        args: Vec<Value>,
        ids: Vec<ClOrdId>,
        id: String,
        send: &mut Vec<String>,
    ) {
        let op = match (kind, args.len() > 1) {
            (OpKind::Place, false) => "order",
            (OpKind::Place, true) => "batch-orders",
            (OpKind::Cancel, false) => "cancel-order",
            (OpKind::Cancel, true) => "batch-cancel-orders",
            (OpKind::Amend, false) => "amend-order",
            (OpKind::Amend, true) => "batch-amend-orders",
        };
        let mut frame = serde_json::Map::new();
        frame.insert("id".into(), json!(id));
        frame.insert("op".into(), json!(op));
        if kind != OpKind::Cancel
            && let Some(t) = self.exp_time()
        {
            frame.insert("expTime".into(), json!(t));
        }
        frame.insert("args".into(), Value::Array(args));
        send.push(Value::Object(frame).to_string());
        self.health.requests.fetch_add(1, Ordering::Relaxed);
        self.inflight.insert(
            id,
            Inflight {
                kind,
                ids,
                sent: Instant::now(),
            },
        );
    }

    /// Build and queue frames: cancels, then amends, then places; batched by 20.
    pub(crate) fn submit(
        &mut self,
        mut cmd: TradeCmd,
        out: &mut Vec<ExecEvent>,
        send: &mut Vec<String>,
    ) {
        if !self.logged_in {
            warn!(conn = %self.name, n = cmd.actions.len(), "order command before login; refused as not sent");
            self.refuse_all(&cmd.actions, RejectReason::NotSent, out);
            return;
        }
        self.expire_inflight();
        cmd.actions.sort_by_key(OrderAction::priority);
        let stale = cmd.enq.elapsed() > self.cfg.max_queue_age;
        let ts = now();
        let mut cancels: Vec<(Value, ClOrdId)> = Vec::new();
        let mut amends: Vec<(Value, ClOrdId)> = Vec::new();
        let mut places: Vec<(Value, ClOrdId)> = Vec::new();
        for a in &cmd.actions {
            match a {
                OrderAction::Cancel { inst, cl_ord_id } => {
                    match self.cancel_arg(&inst.symbol, cl_ord_id) {
                        Ok(v) => cancels.push((v, *cl_ord_id)),
                        Err(e) => {
                            error!(conn = %self.name, cl_ord_id = %cl_ord_id, error = %e, "cancel not sent");
                            out.extend(Self::unsent(a, RejectReason::InvalidOrder, ts));
                        }
                    }
                }
                OrderAction::Amend { cl_ord_id, .. } => {
                    if stale {
                        out.extend(Self::unsent(a, RejectReason::NotSent, ts));
                        self.health.not_sent.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    // reqId is per amend; the request id is assigned when batching, so use a
                    // dedicated id here.
                    let req_id = self.new_id();
                    match self.amend_arg(a, &req_id) {
                        Ok(v) => amends.push((v, *cl_ord_id)),
                        Err(e) => {
                            error!(conn = %self.name, cl_ord_id = %cl_ord_id, error = %e, "amend not sent");
                            out.extend(Self::unsent(a, RejectReason::InvalidOrder, ts));
                        }
                    }
                }
                OrderAction::Place(r) => {
                    if stale {
                        out.extend(Self::unsent(a, RejectReason::NotSent, ts));
                        self.health.not_sent.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match self.place_arg(r) {
                        Ok(v) => places.push((v, r.cl_ord_id)),
                        Err(e) => {
                            error!(conn = %self.name, cl_ord_id = %r.cl_ord_id, error = %e, "order not sent");
                            out.extend(Self::unsent(a, RejectReason::InvalidOrder, ts));
                        }
                    }
                }
                OrderAction::CancelAll { .. } => {
                    warn!(conn = %self.name, "CancelAll reached a trade session; the facade routes it to REST");
                }
            }
        }
        for (kind, items) in [
            (OpKind::Cancel, cancels),
            (OpKind::Amend, amends),
            (OpKind::Place, places),
        ] {
            for chunk in items.chunks(WS_BATCH_MAX) {
                let args: Vec<Value> = chunk.iter().map(|(v, _)| v.clone()).collect();
                let ids: Vec<ClOrdId> = chunk.iter().map(|(_, id)| *id).collect();
                let id = self.new_id();
                self.send_op(kind, args, ids, id, send);
            }
        }
    }

    fn refused_event(kind: OpKind, id: ClOrdId, code: &str, ts: Nanos) -> ExecEvent {
        match kind {
            OpKind::Place => ExecEvent::Rejected {
                cl_ord_id: id,
                reason: reject_reason(code),
                code: code_u32(code),
                ts,
            },
            OpKind::Cancel => ExecEvent::CancelRejected {
                cl_ord_id: id,
                code: code_u32(code),
                ts,
            },
            OpKind::Amend => ExecEvent::AmendRejected {
                cl_ord_id: id,
                code: code_u32(code),
                ts,
            },
        }
    }

    /// Resolve an op response (or an error event carrying our id).
    fn on_response(&mut self, r: &OpResp<'_>, recv: Nanos, out: &mut Vec<ExecEvent>) {
        let Some(id) = r.id else {
            return;
        };
        let Some(f) = self.inflight.remove(id) else {
            debug!(conn = %self.name, id, "response for an unknown request id");
            return;
        };
        self.health
            .record_rtt(f.sent.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
        let code = r.code.as_deref().unwrap_or("0");
        if r.data.is_empty() {
            if code != "0" {
                // Whole request refused (format error, rate limit, …): every item fails.
                warn!(conn = %self.name, id, op = ?r.op, code, msg = ?r.msg,
                    meaning = %OkxCode::from_code(code), "OKX refused a request");
                for cid in &f.ids {
                    self.health.refused_items.fetch_add(1, Ordering::Relaxed);
                    out.push(Self::refused_event(f.kind, *cid, code, recv));
                }
            }
            return;
        }
        for (i, item) in r.data.iter().enumerate() {
            if item.s_code == "0" || item.s_code.is_empty() {
                continue;
            }
            // Prefer the echoed clOrdId; fall back to position in the batch.
            let cid = ClOrdId::parse(&item.cl_ord_id)
                .ok()
                .filter(|c| f.ids.contains(c))
                .or_else(|| f.ids.get(i).copied());
            let Some(cid) = cid else {
                warn!(conn = %self.name, id, s_code = %item.s_code, "refused item could not be matched");
                continue;
            };
            self.health.refused_items.fetch_add(1, Ordering::Relaxed);
            let lvl_quiet = f.kind == OpKind::Cancel
                && matches!(item.s_code.as_str(), "51400" | "51401" | "51402" | "51410");
            if lvl_quiet {
                debug!(conn = %self.name, cl_ord_id = %cid, s_code = %item.s_code, "cancel: order already gone");
            } else {
                warn!(conn = %self.name, cl_ord_id = %cid, kind = ?f.kind, s_code = %item.s_code,
                    s_msg = %item.s_msg, "OKX refused order request");
            }
            out.push(Self::refused_event(f.kind, cid, &item.s_code, recv));
        }
    }
}

impl WsProtocol<ExecEvent> for OkxTradeProto {
    type Cmd = TradeCmd;

    fn on_connect(&mut self, send: &mut Vec<String>) {
        self.set_up(false);
        self.inflight.clear();
        match self.creds.ws_login_frame(ws_timestamp_now()) {
            Ok(f) => send.push(f),
            Err(e) => error!(conn = %self.name, error = %e, "cannot build login frame"),
        }
    }

    fn ping_text(&self) -> Option<String> {
        Some("ping".into())
    }

    fn on_text(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<ExecEvent>,
        _send: &mut Vec<String>,
    ) -> Flow {
        if text == "pong" {
            return Flow::Continue;
        }
        let r: OpResp<'_> = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                FeedCounters::inc(&self.counters.parse_errors, 1);
                let head: String = text.chars().take(300).collect();
                warn!(conn = %self.name, error = %e, raw = %head, "unparsable trade-session frame");
                return Flow::Continue;
            }
        };
        match r.event {
            Some("login") if r.code.as_deref() == Some("0") => {
                info!(conn = %self.name, "logged in; order entry ready");
                self.set_up(true);
                Flow::Continue
            }
            Some("login") | Some("error") if !self.logged_in && r.id.is_none() => {
                let code = r.code.clone().unwrap_or_default();
                error!(conn = %self.name, code = %code, meaning = %OkxCode::from_code(&code),
                    msg = ?r.msg, "OKX login failed");
                FeedCounters::inc(&self.counters.venue_errors, 1);
                Flow::Reconnect(format!("login failed: {}", OkxCode::from_code(&code)))
            }
            Some("notice") if r.code.as_deref() == Some("64008") => {
                warn!(conn = %self.name, "OKX upgrade notice; reconnecting");
                Flow::Reconnect(OkxCode::WsServiceUpgradeNotice.explain())
            }
            Some("error") => {
                FeedCounters::inc(&self.counters.venue_errors, 1);
                if r.id.is_some() {
                    self.on_response(&r, recv, out);
                } else {
                    let code = r.code.clone().unwrap_or_default();
                    warn!(conn = %self.name, code = %code, meaning = %OkxCode::from_code(&code),
                        msg = ?r.msg, "OKX error event on trade session");
                }
                Flow::Continue
            }
            Some(other) => {
                debug!(conn = %self.name, event = other, "trade-session event");
                Flow::Continue
            }
            None => {
                self.on_response(&r, recv, out);
                Flow::Continue
            }
        }
    }

    fn on_command(
        &mut self,
        cmd: TradeCmd,
        out: &mut Vec<ExecEvent>,
        send: &mut Vec<String>,
    ) -> Flow {
        self.submit(cmd, out, send);
        Flow::Continue
    }

    fn on_disconnect(&mut self, reason: &str, out: &mut Vec<ExecEvent>) {
        self.set_up(false);
        let ts = now();
        let mut places = 0usize;
        for (_, f) in self.inflight.drain() {
            match f.kind {
                OpKind::Place => places += f.ids.len(),
                OpKind::Cancel | OpKind::Amend => {
                    for id in f.ids {
                        out.push(match f.kind {
                            OpKind::Cancel => ExecEvent::CancelRejected {
                                cl_ord_id: id,
                                code: 0,
                                ts,
                            },
                            _ => ExecEvent::AmendRejected {
                                cl_ord_id: id,
                                code: 0,
                                ts,
                            },
                        });
                    }
                }
            }
        }
        if places > 0 {
            warn!(conn = %self.name, places, %reason,
                "trade session lost with orders in flight; their fate comes from the private feed / reconciliation");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::convert::tests::table;
    use mm_core::{InstrumentId, OrderReason, Px, Qty, Side, Venue};

    fn inst(s: &str) -> InstrumentId {
        InstrumentId::new(Venue::Okx, Symbol::new(s).unwrap())
    }

    fn proto(codes: HashMap<Symbol, i64>) -> OkxTradeProto {
        OkxTradeProto::new(
            "okx-trade-0".into(),
            'a',
            Arc::new(Credentials::new(
                "ak".into(),
                "sk".into(),
                "pp".into(),
                true,
            )),
            table(),
            Arc::new(codes),
            TradeSessionCfg {
                exp_time_ms: None,
                ..TradeSessionCfg::default()
            },
            Arc::new(TradeHealth::default()),
            Arc::new(FeedCounters::default()),
        )
    }

    fn place(id: &str, ord_type: OrdType, px: Option<i64>, qty: i64) -> OrderAction {
        OrderAction::Place(OrderRequest {
            cl_ord_id: ClOrdId::parse(id).unwrap(),
            inst: inst("BTC-USDT-SWAP"),
            side: Side::Buy,
            ord_type,
            px: px.map(Px),
            qty: Qty(qty),
            reduce_only: ord_type == OrdType::Ioc,
            reason: OrderReason::Quote,
        })
    }

    fn cmd(actions: Vec<OrderAction>) -> TradeCmd {
        TradeCmd {
            actions,
            enq: Instant::now(),
        }
    }

    fn login(p: &mut OkxTradeProto) {
        let mut send = Vec::new();
        p.on_connect(&mut send);
        assert!(send[0].contains("\"op\":\"login\""));
        let (mut out, mut s) = (Vec::new(), Vec::new());
        p.on_text(
            r#"{"event":"login","code":"0","msg":"","connId":"a4d3ae55"}"#,
            Nanos(1),
            &mut out,
            &mut s,
        );
        assert!(p.health.is_up());
    }

    #[test]
    fn refuses_before_login() {
        let mut p = proto(HashMap::new());
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(
            cmd(vec![place("q1", OrdType::PostOnly, Some(1_000_005), 37)]),
            &mut out,
            &mut send,
        );
        assert!(send.is_empty());
        assert!(matches!(
            out[0],
            ExecEvent::Rejected {
                reason: RejectReason::NotSent,
                ..
            }
        ));
    }

    #[test]
    fn login_failure_reconnects() {
        let mut p = proto(HashMap::new());
        let mut send = Vec::new();
        p.on_connect(&mut send);
        let (mut out, mut s) = (Vec::new(), Vec::new());
        let f = p.on_text(
            r#"{"event":"error","code":"60009","msg":"Login failed.","connId":"x"}"#,
            Nanos(1),
            &mut out,
            &mut s,
        );
        assert!(matches!(f, Flow::Reconnect(_)));
        assert!(!p.health.is_up());
    }

    #[test]
    fn place_frame_shape() {
        let mut p = proto(HashMap::from([(
            Symbol::new("BTC-USDT-SWAP").unwrap(),
            10459,
        )]));
        login(&mut p);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(
            cmd(vec![place("q1", OrdType::PostOnly, Some(1_000_005), 37)]),
            &mut out,
            &mut send,
        );
        assert!(out.is_empty());
        let f: Value = serde_json::from_str(&send[0]).unwrap();
        assert_eq!(f["op"], "order");
        let a = &f["args"][0];
        assert_eq!(a["instIdCode"], 10459);
        assert!(a.get("instId").is_none());
        assert_eq!(a["tdMode"], "cross");
        assert_eq!(a["ordType"], "post_only");
        assert_eq!(a["sz"], "0.37");
        assert_eq!(a["px"], "100000.5");
        assert_eq!(a["clOrdId"], "q1");
        assert_eq!(a["side"], "buy");
        assert!(a.get("reduceOnly").is_none());
        let id = f["id"].as_str().unwrap();
        assert!(id.len() <= 32 && id.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn batches_and_priority() {
        let mut p = proto(HashMap::new());
        login(&mut p);
        let mut acts: Vec<OrderAction> = (0..25)
            .map(|i| place(&format!("p{i}"), OrdType::PostOnly, Some(1_000_000 + i), 1))
            .collect();
        acts.push(OrderAction::Cancel {
            inst: inst("BTC-USDT-SWAP"),
            cl_ord_id: ClOrdId::parse("c1").unwrap(),
        });
        acts.push(OrderAction::Cancel {
            inst: inst("ARB-USDT-SWAP"),
            cl_ord_id: ClOrdId::parse("c2").unwrap(),
        });
        acts.push(OrderAction::Amend {
            inst: inst("ARB-USDT-SWAP"),
            cl_ord_id: ClOrdId::parse("m1").unwrap(),
            new_px: Some(Px(12345)),
            new_qty: None,
        });
        acts.push(place("i1", OrdType::Ioc, Some(1_000_000), 2));
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(cmd(acts), &mut out, &mut send);
        assert!(out.is_empty(), "{out:?}");
        let frames: Vec<Value> = send
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let ops: Vec<&str> = frames.iter().map(|f| f["op"].as_str().unwrap()).collect();
        assert_eq!(
            ops,
            [
                "batch-cancel-orders",
                "amend-order",
                "batch-orders",
                "batch-orders"
            ]
        );
        assert_eq!(frames[0]["args"].as_array().unwrap().len(), 2);
        assert_eq!(frames[0]["args"][0]["instId"], "BTC-USDT-SWAP");
        assert_eq!(frames[1]["args"][0]["newPx"], "1.2345");
        assert!(frames[1]["args"][0].get("newSz").is_none());
        assert!(frames[1]["args"][0]["reqId"].as_str().is_some());
        assert_eq!(frames[2]["args"].as_array().unwrap().len(), 20);
        assert_eq!(frames[3]["args"].as_array().unwrap().len(), 6);
        let ioc = frames[3]["args"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(ioc["ordType"], "ioc");
        assert_eq!(ioc["reduceOnly"], true);
        // Distinct ids.
        let mut ids: Vec<&str> = frames.iter().map(|f| f["id"].as_str().unwrap()).collect();
        ids.dedup();
        assert_eq!(ids.len(), 4);
    }

    #[test]
    fn stale_places_not_sent_but_cancels_are() {
        let mut p = proto(HashMap::new());
        login(&mut p);
        let c = TradeCmd {
            actions: vec![
                place("p1", OrdType::PostOnly, Some(1), 1),
                OrderAction::Cancel {
                    inst: inst("BTC-USDT-SWAP"),
                    cl_ord_id: ClOrdId::parse("c1").unwrap(),
                },
            ],
            enq: Instant::now() - Duration::from_secs(2),
        };
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(c, &mut out, &mut send);
        assert_eq!(send.len(), 1);
        assert!(send[0].contains("cancel-order"));
        assert!(matches!(
            out[0],
            ExecEvent::Rejected {
                reason: RejectReason::NotSent,
                ..
            }
        ));
    }

    #[test]
    fn op_errors_become_rejects() {
        let mut p = proto(HashMap::new());
        login(&mut p);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(
            cmd(vec![
                place("p1", OrdType::PostOnly, Some(1), 1),
                place("p2", OrdType::PostOnly, Some(2), 1),
            ]),
            &mut out,
            &mut send,
        );
        let id = serde_json::from_str::<Value>(&send[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let resp = format!(
            r#"{{"id":"{id}","op":"batch-orders","code":"2","msg":"","data":[
            {{"clOrdId":"p1","ordId":"12345689","tag":"","ts":"1695190491421","sCode":"0","sMsg":"","subCode":""}},
            {{"clOrdId":"p2","ordId":"","tag":"","ts":"1695190491421","sCode":"51008","sMsg":"Order failed. Insufficient USDT balance in account","subCode":"1000"}}],
            "inTime":"1695190491421339","outTime":"1695190491423240"}}"#
        );
        p.on_text(&resp, Nanos(5), &mut out, &mut send);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0],
            ExecEvent::Rejected {
                cl_ord_id: ClOrdId::parse("p2").unwrap(),
                reason: RejectReason::InsufficientMargin,
                code: 51008,
                ts: Nanos(5)
            }
        );
        assert_eq!(p.health.rtt_count.load(Ordering::Relaxed), 1);

        // Whole-request format error: every item rejected.
        out.clear();
        send.clear();
        p.on_command(
            cmd(vec![OrderAction::Cancel {
                inst: inst("BTC-USDT-SWAP"),
                cl_ord_id: ClOrdId::parse("c9").unwrap(),
            }]),
            &mut out,
            &mut send,
        );
        let id = serde_json::from_str::<Value>(&send[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        p.on_text(
            &format!(r#"{{"id":"{id}","op":"cancel-order","data":[],"code":"60013","msg":"Invalid args"}}"#),
            Nanos(6),
            &mut out,
            &mut send,
        );
        assert!(matches!(
            out[0],
            ExecEvent::CancelRejected { code: 60013, .. }
        ));
    }

    #[test]
    fn disconnect_reverts_cancels_not_places() {
        let mut p = proto(HashMap::new());
        login(&mut p);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_command(
            cmd(vec![
                place("p1", OrdType::PostOnly, Some(1), 1),
                OrderAction::Cancel {
                    inst: inst("BTC-USDT-SWAP"),
                    cl_ord_id: ClOrdId::parse("c1").unwrap(),
                },
            ]),
            &mut out,
            &mut send,
        );
        p.on_disconnect("test", &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], ExecEvent::CancelRejected { .. }));
        assert!(!p.health.is_up());
    }

    #[test]
    fn invalid_actions_rejected_locally() {
        let mut p = proto(HashMap::new());
        login(&mut p);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        let mut bad = place("p1", OrdType::PostOnly, None, 1);
        if let OrderAction::Place(r) = &mut bad {
            r.inst = inst("NOPE-USDT-SWAP");
        }
        p.on_command(
            cmd(vec![bad, place("p2", OrdType::Limit, None, 1)]),
            &mut out,
            &mut send,
        );
        assert!(send.is_empty());
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|e| matches!(
            e,
            ExecEvent::Rejected {
                reason: RejectReason::InvalidOrder,
                ..
            }
        )));
    }

    #[test]
    fn reason_mapping() {
        assert_eq!(reject_reason("50011"), RejectReason::RateLimited);
        assert_eq!(reject_reason("50061"), RejectReason::RateLimited);
        assert_eq!(reject_reason("51008"), RejectReason::InsufficientMargin);
        assert_eq!(
            reject_reason("51008_1000"),
            RejectReason::InsufficientMargin
        );
        assert_eq!(reject_reason("51121"), RejectReason::InvalidOrder);
        assert_eq!(reject_reason("51019"), RejectReason::Other);
        assert_eq!(code_u32("51008_1000"), 51008);
        assert_eq!(code_u32("x"), u32::MAX);
    }
}
