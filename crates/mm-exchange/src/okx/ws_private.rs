//! Private WebSocket: order updates (acks, fills, cancels, amend results), positions and
//! account equity. A disconnect here means we no longer see our fills: the facade exposes
//! the state through a `watch` so the engine can pull all quotes (kill-switch trigger §5.8).
//!
//! Order pushes (`orders` channel) → [`ExecEvent`], contracts → lots through the instrument
//! table:
//! * first `live` → `Accepted` (once per order);
//! * `fillSz > 0` → `Filled` with `leaves = sz − accFillSz`, `fillFee` sign flipped (OKX:
//!   negative = paid; ours: positive = paid), converted to quote when charged in base;
//! * `canceled` / `mmp_canceled` → `Cancelled`, except `cancelSource = 31` (post-only would
//!   have taken) → `Rejected { PostOnlyCross }`;
//! * `amendResult` `0` → `Amended`, `-1`/`1` → `AmendRejected`.
//!
//! Positions and account pushes update a shared [`PrivateSnapshot`] (no channel traffic).

use super::auth::{Credentials, ws_timestamp_now};
use super::convert::{InstTable, lookup, opt_f64};
use super::errors::OkxCode;
use super::rest_private::{RawBalance, RawPosition, balance_from, positions_from};
use super::ws_trade::CANCEL_SOURCE_POST_ONLY;
use crate::ws::{FeedCounters, Flow, WsProtocol};
use mm_core::{
    ClOrdId, ExecEvent, Fill, Instrument, InstrumentId, Liquidity, Nanos, Px, Qty, RejectReason,
    Rounding, Side,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Bound on the "already acknowledged" set; cleared (at worst a duplicate `Accepted`, which
/// the OMS ignores) rather than allowed to grow.
const ACCEPTED_CAP: usize = 200_000;

/// Latest positions and equity seen on the private feed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrivateSnapshot {
    /// Signed lots per instrument (absent = flat).
    pub positions: HashMap<InstrumentId, Qty>,
    /// Positions on instruments missing from our table: instId → raw size.
    pub unknown_positions: HashMap<String, String>,
    pub equity_usd: Option<f64>,
    pub available_usd: Option<f64>,
    pub positions_ts: Nanos,
    pub account_ts: Nanos,
}

/// Shared state of the private feed.
#[derive(Debug)]
pub struct PrivateHealth {
    logged_in: AtomicBool,
    orders_subscribed: AtomicBool,
    up_tx: watch::Sender<bool>,
    snapshot: Mutex<PrivateSnapshot>,
}

impl Default for PrivateHealth {
    fn default() -> Self {
        PrivateHealth {
            logged_in: AtomicBool::new(false),
            orders_subscribed: AtomicBool::new(false),
            up_tx: watch::channel(false).0,
            snapshot: Mutex::new(PrivateSnapshot::default()),
        }
    }
}

impl PrivateHealth {
    /// Logged in and subscribed to `orders`: fills are visible.
    pub fn is_up(&self) -> bool {
        self.logged_in.load(Ordering::Acquire) && self.orders_subscribed.load(Ordering::Acquire)
    }

    /// Changes whenever [`PrivateHealth::is_up`] does.
    pub fn watch(&self) -> watch::Receiver<bool> {
        self.up_tx.subscribe()
    }

    pub fn snapshot(&self) -> PrivateSnapshot {
        match self.snapshot.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    fn with_snapshot(&self, f: impl FnOnce(&mut PrivateSnapshot)) {
        match self.snapshot.lock() {
            Ok(mut g) => f(&mut g),
            Err(p) => f(&mut p.into_inner()),
        }
    }

    fn set(&self, logged_in: Option<bool>, orders: Option<bool>) {
        if let Some(v) = logged_in {
            self.logged_in.store(v, Ordering::Release);
        }
        if let Some(v) = orders {
            self.orders_subscribed.store(v, Ordering::Release);
        }
        let up = self.is_up();
        self.up_tx.send_if_modified(|cur| {
            let changed = *cur != up;
            *cur = up;
            changed
        });
    }
}

/// `orders` channel item (subset).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawOrder {
    inst_id: String,
    #[serde(default)]
    ord_id: String,
    #[serde(default)]
    cl_ord_id: String,
    #[serde(default)]
    side: String,
    #[serde(default)]
    ord_type: String,
    #[serde(default)]
    px: String,
    #[serde(default)]
    sz: String,
    #[serde(default)]
    acc_fill_sz: String,
    #[serde(default)]
    fill_sz: String,
    #[serde(default)]
    fill_px: String,
    #[serde(default)]
    trade_id: String,
    #[serde(default)]
    fill_fee: String,
    #[serde(default)]
    fill_fee_ccy: String,
    #[serde(default)]
    fill_time: String,
    #[serde(default)]
    exec_type: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    cancel_source: String,
    #[serde(default)]
    amend_result: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    u_time: String,
}

fn ms(s: &str) -> Option<Nanos> {
    s.parse::<i64>().ok().map(Nanos::from_millis)
}

/// Grid value from OKX. Exact first; if OKX ever sends an off-grid fill we keep the fill
/// (rounded to nearest, logged loudly) rather than lose it: a dropped fill is a wrong
/// position, an off-by-rounding fill is a reconciliation note.
fn grid_lenient(g: &mm_core::Grid, s: &str, what: &'static str, ctx: &str) -> Result<i64, String> {
    if s.is_empty() {
        return Ok(0);
    }
    match g.parse_units(s, Rounding::Exact) {
        Ok(v) => Ok(v),
        Err(e) => {
            let v = g
                .parse_units(s, Rounding::Nearest)
                .map_err(|e2| format!("{what} '{s}': {e2}"))?;
            error!(%ctx, %what, value = %s, error = %e, "OKX value off our grid; rounded to nearest");
            Ok(v)
        }
    }
}

fn fee_quote(inst: &Instrument, o: &RawOrder, fill_px: f64) -> f64 {
    let raw = match opt_f64(&o.fill_fee, "fillFee") {
        Ok(Some(v)) => v,
        Ok(None) => 0.0,
        Err(e) => {
            warn!(cl_ord_id = %o.cl_ord_id, error = %e, "bad fillFee; recorded as 0");
            0.0
        }
    };
    // OKX: negative = charged. Ours: positive = paid.
    let paid = -raw;
    if !o.fill_fee_ccy.is_empty() && o.fill_fee_ccy == inst.base.as_str() {
        paid * fill_px
    } else {
        paid
    }
}

/// Turn one `orders` item into events. `accepted` tracks orders already acknowledged.
pub(crate) fn order_events(
    o: &RawOrder,
    insts: &InstTable,
    recv: Nanos,
    accepted: &mut HashSet<ClOrdId>,
    out: &mut Vec<ExecEvent>,
) -> Result<(), String> {
    let Ok(cl_ord_id) = ClOrdId::parse(&o.cl_ord_id) else {
        debug!(ord_id = %o.ord_id, "order update without our clOrdId (manual order?) ignored");
        return Ok(());
    };
    let inst = lookup(insts, &o.inst_id).map_err(|e| e.to_string())?;
    let ctx = cl_ord_id.as_str();
    let exch_order_id = o.ord_id.parse::<u64>().unwrap_or(0);
    let ts = ms(&o.u_time).unwrap_or(recv);

    // Amend result first: the same push also carries the (unchanged) state.
    match o.amend_result.as_str() {
        "" | "2" => {}
        "0" => {
            let px = grid_lenient(&inst.tick, &o.px, "px", ctx)?;
            let qty = grid_lenient(&inst.lot, &o.sz, "sz", ctx)?;
            out.push(ExecEvent::Amended {
                cl_ord_id,
                px: Px(px),
                qty: Qty(qty),
                ts,
            });
        }
        other => {
            warn!(cl_ord_id = %cl_ord_id, amend_result = other, code = %o.code, msg = %o.msg, "amend failed");
            out.push(ExecEvent::AmendRejected {
                cl_ord_id,
                code: o.code.parse::<u32>().unwrap_or(0),
                ts,
            });
        }
    }

    let fill_lots = grid_lenient(&inst.lot, &o.fill_sz, "fillSz", ctx)?;
    if fill_lots > 0 {
        let px = grid_lenient(&inst.tick, &o.fill_px, "fillPx", ctx)?;
        let sz = grid_lenient(&inst.lot, &o.sz, "sz", ctx)?;
        let acc = grid_lenient(&inst.lot, &o.acc_fill_sz, "accFillSz", ctx)?;
        let side = match o.side.as_str() {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            other => return Err(format!("fill with side '{other}'")),
        };
        let liquidity = match o.exec_type.as_str() {
            "M" => Liquidity::Maker,
            "T" => Liquidity::Taker,
            other => {
                warn!(cl_ord_id = %cl_ord_id, exec_type = other, "unknown execType; assuming taker");
                Liquidity::Taker
            }
        };
        let trade_id = o.trade_id.parse::<u64>().unwrap_or_else(|_| {
            warn!(cl_ord_id = %cl_ord_id, trade_id = %o.trade_id, "non-numeric tradeId; recorded as 0");
            0
        });
        let fee = fee_quote(inst, o, inst.px_f64(Px(px)));
        out.push(ExecEvent::Filled {
            fill: Fill {
                inst: inst.id,
                cl_ord_id,
                exch_order_id,
                trade_id,
                side,
                px: Px(px),
                qty: Qty(fill_lots),
                liquidity,
                fee,
                exch_ts: ms(&o.fill_time).unwrap_or(ts),
                recv_ts: recv,
            },
            leaves: Qty((sz - acc).max(0)),
        });
        accepted.insert(cl_ord_id);
    }

    match o.state.as_str() {
        "live" => {
            if accepted.len() >= ACCEPTED_CAP {
                accepted.clear();
            }
            if accepted.insert(cl_ord_id) {
                out.push(ExecEvent::Accepted {
                    cl_ord_id,
                    exch_order_id,
                    ts,
                });
            }
        }
        "partially_filled" => {
            accepted.insert(cl_ord_id);
        }
        "filled" => {
            accepted.remove(&cl_ord_id);
        }
        "canceled" | "mmp_canceled" => {
            accepted.remove(&cl_ord_id);
            if o.cancel_source == CANCEL_SOURCE_POST_ONLY {
                out.push(ExecEvent::Rejected {
                    cl_ord_id,
                    reason: RejectReason::PostOnlyCross,
                    code: 0,
                    ts,
                });
            } else {
                if !o.cancel_source.is_empty() && o.cancel_source != "1" {
                    info!(cl_ord_id = %cl_ord_id, cancel_source = %o.cancel_source,
                        ord_type = %o.ord_type, "order cancelled by OKX");
                }
                out.push(ExecEvent::Cancelled { cl_ord_id, ts });
            }
        }
        other => debug!(cl_ord_id = %cl_ord_id, state = other, "order state ignored"),
    }
    Ok(())
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default)]
    event: Option<&'a str>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    msg: Option<String>,
    #[serde(borrow, default)]
    arg: Option<Arg<'a>>,
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
    #[serde(borrow, default)]
    channel: Option<&'a str>,
}

#[derive(Deserialize)]
struct Arg<'a> {
    #[serde(borrow)]
    channel: &'a str,
}

/// Private-feed settings.
#[derive(Debug, Clone, PartialEq)]
pub struct PrivateFeedCfg {
    /// Also subscribe `orders` for SPOT (hedges or spot quoting).
    pub spot_orders: bool,
}

impl Default for PrivateFeedCfg {
    fn default() -> Self {
        PrivateFeedCfg { spot_orders: true }
    }
}

pub struct OkxPrivateProto {
    name: String,
    creds: Arc<Credentials>,
    insts: InstTable,
    cfg: PrivateFeedCfg,
    health: Arc<PrivateHealth>,
    counters: Arc<FeedCounters>,
    accepted: HashSet<ClOrdId>,
    logged_in: bool,
}

impl OkxPrivateProto {
    pub fn new(
        name: String,
        creds: Arc<Credentials>,
        insts: InstTable,
        cfg: PrivateFeedCfg,
        health: Arc<PrivateHealth>,
        counters: Arc<FeedCounters>,
    ) -> OkxPrivateProto {
        OkxPrivateProto {
            name,
            creds,
            insts,
            cfg,
            health,
            counters,
            accepted: HashSet::new(),
            logged_in: false,
        }
    }

    pub fn subscribe_frame(&self) -> String {
        let mut args = vec![json!({"channel": "orders", "instType": "SWAP"})];
        if self.cfg.spot_orders {
            args.push(json!({"channel": "orders", "instType": "SPOT"}));
        }
        args.push(json!({"channel": "positions", "instType": "SWAP"}));
        args.push(json!({"channel": "account"}));
        json!({"id": "sub1", "op": "subscribe", "args": args}).to_string()
    }

    fn on_push(&mut self, channel: &str, data: &RawValue, recv: Nanos, out: &mut Vec<ExecEvent>) {
        match channel {
            "orders" => {
                let items: Vec<RawOrder> = match serde_json::from_str(data.get()) {
                    Ok(v) => v,
                    Err(e) => return self.parse_err("orders", &e.to_string(), data.get()),
                };
                for o in &items {
                    if let Err(e) = order_events(o, &self.insts, recv, &mut self.accepted, out) {
                        self.parse_err("orders item", &e, data.get());
                    }
                }
            }
            "positions" => {
                let items: Vec<RawPosition> = match serde_json::from_str(data.get()) {
                    Ok(v) => v,
                    Err(e) => return self.parse_err("positions", &e.to_string(), data.get()),
                };
                let insts = self.insts.clone();
                let mut errs = Vec::new();
                self.health.with_snapshot(|snap| {
                    for it in items {
                        let id = lookup(&insts, &it.inst_id).ok().map(|i| i.id);
                        let inst_id = it.inst_id.clone();
                        match positions_from(&insts, std::slice::from_ref(&it)) {
                            Ok(p) => {
                                if let Some(id) = id {
                                    match p.known.first() {
                                        Some((_, q)) => snap.positions.insert(id, *q),
                                        None => snap.positions.remove(&id),
                                    };
                                } else {
                                    match p.unknown.into_iter().next() {
                                        Some((k, v)) => snap.unknown_positions.insert(k, v),
                                        None => snap.unknown_positions.remove(&inst_id),
                                    };
                                }
                            }
                            Err(e) => errs.push(e.to_string()),
                        }
                    }
                    snap.positions_ts = recv;
                });
                for e in errs {
                    self.parse_err("positions item", &e, data.get());
                }
            }
            "account" => {
                let items: Vec<RawBalance> = match serde_json::from_str(data.get()) {
                    Ok(v) => v,
                    Err(e) => return self.parse_err("account", &e.to_string(), data.get()),
                };
                if let Some(b) = items.first() {
                    match balance_from(b) {
                        Ok(b) => self.health.with_snapshot(|s| {
                            s.equity_usd = Some(b.equity_usd);
                            s.available_usd = Some(b.available_usd);
                            s.account_ts = recv;
                        }),
                        Err(e) => self.parse_err("account item", &e.to_string(), data.get()),
                    }
                }
            }
            other => debug!(conn = %self.name, channel = other, "unhandled private push"),
        }
    }

    fn parse_err(&self, what: &str, err: &str, raw: &str) {
        FeedCounters::inc(&self.counters.parse_errors, 1);
        let head: String = raw.chars().take(400).collect();
        error!(conn = %self.name, %what, error = %err, raw = %head, "private feed message not understood");
    }
}

impl WsProtocol<ExecEvent> for OkxPrivateProto {
    type Cmd = ();

    fn on_connect(&mut self, send: &mut Vec<String>) {
        self.logged_in = false;
        self.health.set(Some(false), Some(false));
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
        send: &mut Vec<String>,
    ) -> Flow {
        if text == "pong" {
            return Flow::Continue;
        }
        let env: Envelope<'_> = match serde_json::from_str(text) {
            Ok(e) => e,
            Err(e) => {
                self.parse_err("frame", &e.to_string(), text);
                return Flow::Continue;
            }
        };
        if let Some(event) = env.event {
            let code = env.code.clone().unwrap_or_default();
            return match event {
                "login" if code == "0" => {
                    info!(conn = %self.name, "private feed logged in; subscribing orders/positions/account");
                    self.logged_in = true;
                    self.health.set(Some(true), None);
                    send.push(self.subscribe_frame());
                    Flow::Continue
                }
                "login" => self.login_failed(&code, env.msg.as_deref()),
                "error" if !self.logged_in => self.login_failed(&code, env.msg.as_deref()),
                "subscribe" => {
                    let ch = env.arg.as_ref().map(|a| a.channel).unwrap_or("");
                    debug!(conn = %self.name, channel = ch, "subscribed");
                    if ch == "orders" {
                        self.health.set(None, Some(true));
                    }
                    Flow::Continue
                }
                "channel-conn-count" => Flow::Continue,
                "channel-conn-count-error" => {
                    FeedCounters::inc(&self.counters.venue_errors, 1);
                    error!(conn = %self.name, channel = ?env.channel, raw = %text,
                        "OKX connection-count limit: subscription terminated");
                    if env.channel == Some("orders") {
                        self.health.set(None, Some(false));
                    }
                    Flow::Reconnect("channel connection-count limit".into())
                }
                "notice" if code == "64008" => {
                    Flow::Reconnect(OkxCode::WsServiceUpgradeNotice.explain())
                }
                _ => {
                    FeedCounters::inc(&self.counters.venue_errors, 1);
                    warn!(conn = %self.name, %event, %code, meaning = %OkxCode::from_code(&code),
                        msg = ?env.msg, "OKX private event");
                    if code == "60011" || code == "60018" {
                        // Not logged in / bad channel: our subscription is broken.
                        return Flow::Reconnect(OkxCode::from_code(&code).explain());
                    }
                    Flow::Continue
                }
            };
        }
        if let (Some(arg), Some(data)) = (env.arg.as_ref(), env.data) {
            self.on_push(arg.channel, data, recv, out);
        }
        Flow::Continue
    }

    fn on_command(&mut self, _cmd: (), _out: &mut Vec<ExecEvent>, _send: &mut Vec<String>) -> Flow {
        Flow::Continue
    }

    fn on_disconnect(&mut self, reason: &str, _out: &mut Vec<ExecEvent>) {
        self.logged_in = false;
        self.health.set(Some(false), Some(false));
        error!(conn = %self.name, %reason, "private feed down: fills are not visible until it is back");
    }
}

impl OkxPrivateProto {
    fn login_failed(&mut self, code: &str, msg: Option<&str>) -> Flow {
        FeedCounters::inc(&self.counters.venue_errors, 1);
        error!(conn = %self.name, %code, meaning = %OkxCode::from_code(code), msg = ?msg, "OKX private login failed");
        Flow::Reconnect(format!("login failed: {}", OkxCode::from_code(code)))
    }
}

/// Parse a pushed `orders` payload (tests, replay tools).
pub fn parse_orders_push(
    text: &str,
    insts: &InstTable,
    recv: Nanos,
    accepted: &mut HashSet<ClOrdId>,
    out: &mut Vec<ExecEvent>,
) -> Result<usize, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let items: Vec<RawOrder> =
        serde_json::from_value(v.get("data").cloned().unwrap_or(Value::Null))
            .map_err(|e| e.to_string())?;
    let before = out.len();
    for o in &items {
        order_events(o, insts, recv, accepted, out)?;
    }
    Ok(out.len() - before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::convert::tests::table;
    use mm_core::Symbol;

    fn push(items: &str) -> String {
        format!(r#"{{"arg":{{"channel":"orders","instType":"SWAP","uid":"1"}},"data":[{items}]}}"#)
    }

    fn order(cl: &str, state: &str, extra: &str) -> String {
        format!(
            r#"{{"instId":"BTC-USDT-SWAP","instType":"SWAP","ordId":"452197707845865472","clOrdId":"{cl}",
            "side":"buy","ordType":"post_only","px":"100000.5","sz":"0.37",
            "accFillSz":"0","fillSz":"0","fillPx":"","tradeId":"","fillFee":"0","fillFeeCcy":"","fillTime":"","execType":"",
            "state":"{state}","cancelSource":"","amendResult":"","reqId":"","code":"0","msg":"",
            "uTime":"1654084353264"{extra}}}"#
        )
    }

    #[test]
    fn live_once_then_fill_then_cancel() {
        let t = table();
        let mut acc = HashSet::new();
        let mut out = Vec::new();
        let live = push(&order("q1", "live", ""));
        assert_eq!(
            parse_orders_push(&live, &t, Nanos(9), &mut acc, &mut out).unwrap(),
            1
        );
        assert_eq!(
            out[0],
            ExecEvent::Accepted {
                cl_ord_id: ClOrdId::parse("q1").unwrap(),
                exch_order_id: 452_197_707_845_865_472,
                ts: Nanos::from_millis(1_654_084_353_264)
            }
        );
        // Second live push (e.g. after amend) does not re-ack.
        assert_eq!(
            parse_orders_push(&live, &t, Nanos(9), &mut acc, &mut out).unwrap(),
            0
        );

        // Partial fill as maker: 0.12 of 0.37 contracts, fee 0.96 USDT paid.
        out.clear();
        let fill = order("q1", "partially_filled", "")
            .replace(r#""accFillSz":"0","fillSz":"0","fillPx":"","tradeId":"","fillFee":"0","fillFeeCcy":"","fillTime":"","execType":"""#,
                r#""accFillSz":"0.12","fillSz":"0.12","fillPx":"100000.5","tradeId":"242589207","fillFee":"-0.96","fillFeeCcy":"USDT","fillTime":"1654084353263","execType":"M""#);
        parse_orders_push(&push(&fill), &t, Nanos(10), &mut acc, &mut out).unwrap();
        let ExecEvent::Filled { fill, leaves } = out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(fill.qty, Qty(12));
        assert_eq!(leaves, Qty(25));
        assert_eq!(fill.px, Px(1_000_005));
        assert_eq!(fill.trade_id, 242_589_207);
        assert_eq!(fill.liquidity, Liquidity::Maker);
        assert!((fill.fee - 0.96).abs() < 1e-12, "fee paid is positive");
        assert_eq!(fill.exch_ts, Nanos::from_millis(1_654_084_353_263));
        assert_eq!(fill.recv_ts, Nanos(10));
        assert_eq!(fill.side, Side::Buy);

        // User cancel.
        out.clear();
        let c =
            order("q1", "canceled", "").replace(r#""cancelSource":"""#, r#""cancelSource":"1""#);
        parse_orders_push(&push(&c), &t, Nanos(11), &mut acc, &mut out).unwrap();
        assert!(matches!(out[0], ExecEvent::Cancelled { .. }));
        assert!(acc.is_empty());
    }

    #[test]
    fn post_only_cross_and_rebate() {
        let t = table();
        let mut acc = HashSet::new();
        let mut out = Vec::new();
        let c =
            order("q2", "canceled", "").replace(r#""cancelSource":"""#, r#""cancelSource":"31""#);
        parse_orders_push(&push(&c), &t, Nanos(1), &mut acc, &mut out).unwrap();
        assert!(matches!(
            out[0],
            ExecEvent::Rejected {
                reason: RejectReason::PostOnlyCross,
                ..
            }
        ));
        // Rebate (positive OKX fee) → negative cost; taker; full fill → leaves 0.
        out.clear();
        let f = order("q3", "filled", "")
            .replace(r#""accFillSz":"0","fillSz":"0","fillPx":"","tradeId":"","fillFee":"0","fillFeeCcy":"","fillTime":"","execType":"""#,
                r#""accFillSz":"0.37","fillSz":"0.37","fillPx":"100000.5","tradeId":"7","fillFee":"0.01","fillFeeCcy":"USDT","fillTime":"1","execType":"T""#);
        parse_orders_push(&push(&f), &t, Nanos(1), &mut acc, &mut out).unwrap();
        let ExecEvent::Filled { fill, leaves } = out[0] else {
            panic!()
        };
        assert_eq!(leaves, Qty(0));
        assert_eq!(fill.liquidity, Liquidity::Taker);
        assert!((fill.fee + 0.01).abs() < 1e-12);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn spot_fee_in_base_converted_to_quote() {
        let t = table();
        let mut acc = HashSet::new();
        let mut out = Vec::new();
        let f = r#"{"instId":"ARB-USDT","ordId":"1","clOrdId":"s1","side":"buy","px":"1.5","sz":"100",
            "accFillSz":"100","fillSz":"100","fillPx":"1.5","tradeId":"9","fillFee":"-0.08","fillFeeCcy":"ARB",
            "execType":"M","state":"filled","uTime":"5"}"#;
        parse_orders_push(&push(f), &t, Nanos(1), &mut acc, &mut out).unwrap();
        let ExecEvent::Filled { fill, .. } = out[0] else {
            panic!()
        };
        assert_eq!(fill.qty, Qty(10_000)); // lot 0.01 ARB
        assert!((fill.fee - 0.12).abs() < 1e-9);
    }

    #[test]
    fn amend_results() {
        let t = table();
        let mut acc = HashSet::new();
        let mut out = Vec::new();
        let ok = order("q4", "live", "")
            .replace(r#""amendResult":"""#, r#""amendResult":"0""#)
            .replace(r#""px":"100000.5""#, r#""px":"100001""#);
        parse_orders_push(&push(&ok), &t, Nanos(1), &mut acc, &mut out).unwrap();
        assert_eq!(
            out[0],
            ExecEvent::Amended {
                cl_ord_id: ClOrdId::parse("q4").unwrap(),
                px: Px(1_000_010),
                qty: Qty(37),
                ts: Nanos::from_millis(1_654_084_353_264)
            }
        );
        out.clear();
        let bad = order("q4", "live", "")
            .replace(r#""amendResult":"""#, r#""amendResult":"-1""#)
            .replace(r#""code":"0""#, r#""code":"51511""#);
        parse_orders_push(&push(&bad), &t, Nanos(1), &mut acc, &mut out).unwrap();
        assert!(matches!(
            out[0],
            ExecEvent::AmendRejected { code: 51511, .. }
        ));
        assert_eq!(out.len(), 1, "already accepted: no second Accepted");
    }

    #[test]
    fn foreign_and_unknown_orders() {
        let t = table();
        let mut acc = HashSet::new();
        let mut out = Vec::new();
        // No clOrdId: ignored.
        assert_eq!(
            parse_orders_push(
                &push(&order("", "live", "")),
                &t,
                Nanos(1),
                &mut acc,
                &mut out
            )
            .unwrap(),
            0
        );
        // Unknown instrument: error.
        let o = order("x1", "live", "").replace("BTC-USDT-SWAP", "NOPE-USDT-SWAP");
        assert!(parse_orders_push(&push(&o), &t, Nanos(1), &mut acc, &mut out).is_err());
    }

    fn proto() -> OkxPrivateProto {
        OkxPrivateProto::new(
            "okx-private".into(),
            Arc::new(Credentials::new(
                "ak".into(),
                "sk".into(),
                "pp".into(),
                true,
            )),
            table(),
            PrivateFeedCfg::default(),
            Arc::new(PrivateHealth::default()),
            Arc::new(FeedCounters::default()),
        )
    }

    #[test]
    fn login_subscribe_and_snapshots() {
        let mut p = proto();
        let mut w = p.health.watch();
        let mut send = Vec::new();
        p.on_connect(&mut send);
        assert!(send[0].contains("\"login\""));
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_text(
            r#"{"event":"login","code":"0","msg":"","connId":"x"}"#,
            Nanos(1),
            &mut out,
            &mut send,
        );
        let sub: Value = serde_json::from_str(&send[0]).unwrap();
        assert_eq!(sub["op"], "subscribe");
        let chans: Vec<&str> = sub["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["channel"].as_str().unwrap())
            .collect();
        assert_eq!(chans, ["orders", "orders", "positions", "account"]);
        assert!(!p.health.is_up());
        p.on_text(r#"{"id":"sub1","event":"subscribe","arg":{"channel":"orders","instType":"SWAP"},"connId":"x"}"#, Nanos(1), &mut out, &mut send);
        assert!(p.health.is_up());
        assert!(w.has_changed().unwrap());
        assert!(*w.borrow_and_update());

        p.on_text(
            r#"{"arg":{"channel":"positions","instType":"SWAP","uid":"1"},"data":[
            {"instId":"BTC-USDT-SWAP","pos":"-0.5","posSide":"net"},{"instId":"DOGE-USDT-SWAP","pos":"3","posSide":"net"}]}"#,
            Nanos(2), &mut out, &mut send,
        );
        p.on_text(
            r#"{"arg":{"channel":"account","uid":"1"},"data":[{"totalEq":"1234.5","availEq":"","details":[{"ccy":"USDT","availEq":"1000"}]}]}"#,
            Nanos(3), &mut out, &mut send,
        );
        let s = p.health.snapshot();
        let btc = t_id("BTC-USDT-SWAP");
        assert_eq!(s.positions[&btc], Qty(-50));
        assert_eq!(s.unknown_positions["DOGE-USDT-SWAP"], "3");
        assert_eq!(
            (s.equity_usd, s.available_usd),
            (Some(1234.5), Some(1000.0))
        );
        // Flat again removes the entry.
        p.on_text(
            r#"{"arg":{"channel":"positions","instType":"SWAP"},"data":[{"instId":"BTC-USDT-SWAP","pos":"0","posSide":"net"}]}"#,
            Nanos(4), &mut out, &mut send,
        );
        assert!(p.health.snapshot().positions.is_empty());
        assert!(out.is_empty());

        p.on_disconnect("test", &mut out);
        assert!(!p.health.is_up());
        assert!(!*w.borrow_and_update());
    }

    fn t_id(s: &str) -> InstrumentId {
        InstrumentId::new(mm_core::Venue::Okx, Symbol::new(s).unwrap())
    }

    #[test]
    fn login_failure_reconnects() {
        let mut p = proto();
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_connect(&mut send);
        let f = p.on_text(
            r#"{"event":"error","code":"60009","msg":"Login failed.","connId":"x"}"#,
            Nanos(1),
            &mut out,
            &mut send,
        );
        assert!(matches!(f, Flow::Reconnect(_)));
    }
}
