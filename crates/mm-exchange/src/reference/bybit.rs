//! Bybit linear perpetuals public feed: `orderbook.50` and `publicTrade`.
//!
//! Bybit is a secondary reference (Singapore, slower than Tokyo venues). We keep a real L2 book
//! per symbol in `mm-book` so deletes and level churn are handled correctly, then emit the
//! top of book as a [`RefQuote`] whenever it changes.
//!
//! Sequence rule: a delta's `u` must be the previous `u` + 1 when `strict_seq` is on;
//! `u == 1` means Bybit restarted the stream and the message is a snapshot.

use super::RefTarget;
use crate::error::ExchangeError;
use crate::http::get_text;
use crate::okx::rest::WithRaw;
use crate::ws::{FeedCounters, Flow, WsProtocol};
use mm_book::{OrderBook, SeqRule};
use mm_core::clock::now;
use mm_core::{
    FeedState, FeedStatus, Grid, InstrumentId, MarketEvent, Nanos, Px, Qty, RefQuote, RefTrade,
    Rounding, Side, Symbol, Venue,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const DEPTH: u32 = 50;
const RESYNC_MIN_GAP: Duration = Duration::from_secs(2);

/// Price and size grids of a Bybit linear contract.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BybitGrid {
    pub tick: Grid,
    pub lot: Grid,
}

/// Trading USDT linear perpetuals, from `GET /v5/market/instruments-info` (paginated).
pub async fn linear_instruments(
    http: &reqwest::Client,
    rest_url: &str,
) -> Result<WithRaw<HashMap<String, BybitGrid>>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PriceFilter {
        tick_size: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LotFilter {
        qty_step: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        symbol: String,
        #[serde(default)]
        contract_type: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        quote_coin: String,
        price_filter: PriceFilter,
        lot_size_filter: LotFilter,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Res {
        list: Vec<Item>,
        #[serde(default)]
        next_page_cursor: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Resp {
        ret_code: i64,
        #[serde(default)]
        ret_msg: String,
        result: Option<Res>,
    }
    let url = format!(
        "{}/v5/market/instruments-info",
        rest_url.trim_end_matches('/')
    );
    let mut out = HashMap::new();
    let mut pages = Vec::new();
    let mut cursor = String::new();
    // Bounded: 20 pages × 1000 is far more than Bybit lists.
    for _ in 0..20 {
        let mut q = vec![("category", "linear"), ("limit", "1000")];
        if !cursor.is_empty() {
            q.push(("cursor", cursor.as_str()));
        }
        let raw = get_text(http, &url, &q).await?;
        let resp: Resp = serde_json::from_str(&raw)
            .map_err(|e| ExchangeError::parse("bybit instruments-info", e))?;
        if resp.ret_code != 0 {
            return Err(ExchangeError::Api {
                venue: "bybit",
                code: resp.ret_code.to_string(),
                msg: resp.ret_msg,
            });
        }
        pages.push(raw);
        let Some(res) = resp.result else { break };
        for it in res.list {
            if it.contract_type != "LinearPerpetual"
                || it.status != "Trading"
                || it.quote_coin != "USDT"
            {
                continue;
            }
            match (
                Grid::parse(&it.price_filter.tick_size),
                Grid::parse(&it.lot_size_filter.qty_step),
            ) {
                (Ok(tick), Ok(lot)) => {
                    out.insert(it.symbol, BybitGrid { tick, lot });
                }
                (a, b) => {
                    warn!(symbol = %it.symbol, ?a, ?b, "Bybit instrument with unreadable grid skipped")
                }
            }
        }
        if res.next_page_cursor.is_empty() {
            break;
        }
        cursor = res.next_page_cursor;
    }
    Ok(WithRaw {
        value: out,
        raw: format!("[{}]", pages.join(",")),
    })
}

struct SymState {
    target: RefTarget,
    grid: BybitGrid,
    book: OrderBook,
    last_top: Option<(Px, Qty, Px, Qty)>,
    last_resync: Option<Instant>,
}

pub struct BybitProto {
    name: String,
    syms: HashMap<String, SymState>,
    max_args: usize,
    counters: Arc<FeedCounters>,
    parse_errors: u64,
}

impl BybitProto {
    /// `targets` must all have a grid in `grids` (callers map against the same instrument list).
    pub fn new(
        name: String,
        targets: Vec<RefTarget>,
        grids: &HashMap<String, BybitGrid>,
        strict_seq: bool,
        max_args: usize,
        counters: Arc<FeedCounters>,
    ) -> BybitProto {
        let rule = if strict_seq {
            SeqRule::Consecutive
        } else {
            SeqRule::Increasing
        };
        let mut syms = HashMap::new();
        for t in targets {
            let Some(grid) = grids.get(&t.ref_symbol).copied() else {
                warn!(symbol = %t.ref_symbol, "no Bybit grid; reference skipped");
                continue;
            };
            let Ok(sym) = Symbol::new(&t.ref_symbol) else {
                warn!(symbol = %t.ref_symbol, "Bybit symbol not representable; reference skipped");
                continue;
            };
            let book = OrderBook::with_capacity(
                InstrumentId::new(Venue::Bybit, sym),
                rule,
                4 * DEPTH as usize,
            );
            syms.insert(
                t.ref_symbol.clone(),
                SymState {
                    target: t,
                    grid,
                    book,
                    last_top: None,
                    last_resync: None,
                },
            );
        }
        BybitProto {
            name,
            syms,
            max_args: max_args.max(1),
            counters,
            parse_errors: 0,
        }
    }

    pub fn symbol_count(&self) -> usize {
        self.syms.len()
    }
}

#[derive(Deserialize)]
struct Push<'a> {
    #[serde(borrow, default)]
    topic: Option<&'a str>,
    #[serde(borrow, default, rename = "type")]
    kind: Option<&'a str>,
    #[serde(default)]
    ts: i64,
    #[serde(borrow, default)]
    data: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    op: Option<&'a str>,
    #[serde(default)]
    success: Option<bool>,
}

#[derive(Deserialize)]
struct BookData<'a> {
    #[serde(borrow, rename = "s")]
    symbol: &'a str,
    #[serde(borrow, rename = "b", default)]
    bids: Vec<(&'a str, &'a str)>,
    #[serde(borrow, rename = "a", default)]
    asks: Vec<(&'a str, &'a str)>,
    #[serde(rename = "u")]
    update_id: i64,
}

#[derive(Deserialize)]
struct TradeData<'a> {
    #[serde(rename = "T")]
    time: i64,
    #[serde(borrow, rename = "s")]
    symbol: &'a str,
    #[serde(borrow, rename = "S")]
    side: &'a str,
    #[serde(borrow, rename = "v")]
    qty: &'a str,
    #[serde(borrow, rename = "p")]
    px: &'a str,
}

fn conv(g: &BybitGrid, raw: &[(&str, &str)]) -> Result<Vec<(Px, Qty)>, String> {
    raw.iter()
        .map(|(p, q)| {
            Ok((
                Px(g.tick
                    .parse_units(p, Rounding::Exact)
                    .map_err(|e| e.to_string())?),
                Qty(g
                    .lot
                    .parse_units(q, Rounding::Exact)
                    .map_err(|e| e.to_string())?),
            ))
        })
        .collect()
}

fn book_topic(sym: &str) -> String {
    format!("orderbook.{DEPTH}.{sym}")
}

impl BybitProto {
    fn resync(&mut self, sym: &str, why: &str, out: &mut Vec<MarketEvent>, send: &mut Vec<String>) {
        let Some(st) = self.syms.get_mut(sym) else {
            return;
        };
        st.book.invalidate();
        st.last_top = None;
        if st.last_resync.is_some_and(|t| t.elapsed() < RESYNC_MIN_GAP) {
            return;
        }
        st.last_resync = Some(Instant::now());
        FeedCounters::inc(&self.counters.resyncs, 1);
        let topic = book_topic(sym);
        send.push(json!({"op": "unsubscribe", "args": [topic]}).to_string());
        send.push(json!({"op": "subscribe", "args": [topic]}).to_string());
        out.push(MarketEvent::Status(FeedStatus {
            venue: Venue::Bybit,
            conn: self.name.clone(),
            inst: Some(st.target.okx),
            state: FeedState::Resyncing,
            detail: why.to_owned(),
            ts: now(),
        }));
    }

    fn handle(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<MarketEvent>,
        send: &mut Vec<String>,
    ) -> Result<(), String> {
        let p: Push<'_> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if let Some(op) = p.op {
            if p.success == Some(false) {
                FeedCounters::inc(&self.counters.venue_errors, 1);
                warn!(conn = %self.name, %op, raw = %text, "Bybit request failed");
            } else {
                debug!(conn = %self.name, %op, "Bybit ack");
            }
            return Ok(());
        }
        let (Some(topic), Some(data)) = (p.topic, p.data) else {
            return Err("push without topic/data".into());
        };
        if topic.starts_with("orderbook.") {
            let d: BookData<'_> = serde_json::from_str(data.get()).map_err(|e| e.to_string())?;
            let snapshot = p.kind == Some("snapshot") || d.update_id == 1;
            let sym = d.symbol.to_owned();
            let Some(st) = self.syms.get_mut(&sym) else {
                return Err(format!("unexpected symbol {sym}"));
            };
            let (bids, asks) = match (conv(&st.grid, &d.bids), conv(&st.grid, &d.asks)) {
                (Ok(b), Ok(a)) => (b, a),
                (Err(e), _) | (_, Err(e)) => {
                    self.resync(&sym, "unparseable level", out, send);
                    return Err(e);
                }
            };
            let exch = Nanos::from_millis(p.ts);
            let res = if snapshot {
                st.book
                    .apply_snapshot(&bids, &asks, d.update_id, exch, recv)
            } else {
                st.book
                    .apply_delta(None, d.update_id, &bids, &asks, exch, recv)
            };
            match res {
                Ok(()) => {}
                Err(e) if !e.is_fatal() => return Ok(()),
                Err(e) => {
                    let why = e.to_string();
                    self.resync(&sym, &why, out, send);
                    return Ok(());
                }
            }
            let Some(st) = self.syms.get_mut(&sym) else {
                return Ok(());
            };
            if let (Some(b), Some(a)) = (st.book.best_bid(), st.book.best_ask()) {
                let top = (b.px, b.qty, a.px, a.qty);
                if st.last_top != Some(top) {
                    st.last_top = Some(top);
                    let (m, g) = (st.target.price_mult, st.grid);
                    out.push(MarketEvent::Ref(RefQuote {
                        ref_venue: Venue::Bybit,
                        inst: st.target.okx,
                        bid: g.tick.to_f64(b.px.0) / m,
                        bid_qty: g.lot.to_f64(b.qty.0) * m,
                        ask: g.tick.to_f64(a.px.0) / m,
                        ask_qty: g.lot.to_f64(a.qty.0) * m,
                        update_id: d.update_id,
                        exch_ts: exch,
                        recv_ts: recv,
                    }));
                }
            }
            return Ok(());
        }
        if topic.starts_with("publicTrade.") {
            let trades: Vec<TradeData<'_>> =
                serde_json::from_str(data.get()).map_err(|e| e.to_string())?;
            for t in trades {
                let Some(st) = self.syms.get(t.symbol) else {
                    return Err(format!("unexpected symbol {}", t.symbol));
                };
                let m = st.target.price_mult;
                let px: f64 = t.px.parse().map_err(|e| format!("trade px: {e}"))?;
                let qty: f64 = t.qty.parse().map_err(|e| format!("trade qty: {e}"))?;
                out.push(MarketEvent::RefTrade(RefTrade {
                    ref_venue: Venue::Bybit,
                    inst: st.target.okx,
                    px: px / m,
                    qty_base: qty * m,
                    taker_side: if t.side == "Sell" {
                        Side::Sell
                    } else {
                        Side::Buy
                    },
                    exch_ts: Nanos::from_millis(t.time),
                    recv_ts: recv,
                }));
            }
        }
        Ok(())
    }
}

impl WsProtocol for BybitProto {
    type Cmd = ();

    fn on_connect(&mut self, send: &mut Vec<String>) {
        let mut topics = Vec::with_capacity(self.syms.len() * 2);
        let mut names: Vec<&String> = self.syms.keys().collect();
        names.sort();
        for s in names {
            topics.push(book_topic(s));
            topics.push(format!("publicTrade.{s}"));
        }
        for st in self.syms.values_mut() {
            st.book.invalidate();
            st.last_top = None;
            st.last_resync = None;
        }
        info!(conn = %self.name, symbols = self.syms.len(), "subscribing orderbook.50 + publicTrade");
        for chunk in topics.chunks(self.max_args) {
            send.push(json!({"op": "subscribe", "args": chunk}).to_string());
        }
    }

    fn ping_text(&self) -> Option<String> {
        Some(json!({"op": "ping"}).to_string())
    }

    fn on_text(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<MarketEvent>,
        send: &mut Vec<String>,
    ) -> Flow {
        if let Err(e) = self.handle(text, recv, out, send) {
            self.parse_errors += 1;
            FeedCounters::inc(&self.counters.parse_errors, 1);
            if self.parse_errors <= 20 || self.parse_errors.is_multiple_of(1000) {
                let head: String = text.chars().take(300).collect();
                warn!(conn = %self.name, error = %e, raw = %head, "Bybit frame could not be parsed");
            }
        }
        Flow::Continue
    }

    fn on_command(
        &mut self,
        _cmd: (),
        _out: &mut Vec<MarketEvent>,
        _send: &mut Vec<String>,
    ) -> Flow {
        Flow::Continue
    }

    fn on_disconnect(&mut self, reason: &str, out: &mut Vec<MarketEvent>) {
        for st in self.syms.values_mut() {
            st.book.invalidate();
            st.last_top = None;
            out.push(MarketEvent::Status(FeedStatus {
                venue: Venue::Bybit,
                conn: self.name.clone(),
                inst: Some(st.target.okx),
                state: FeedState::Disconnected,
                detail: reason.to_owned(),
                ts: now(),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::parse::tests::arb_swap;

    fn proto(strict: bool) -> BybitProto {
        let grids = HashMap::from([(
            "ARBUSDT".to_string(),
            BybitGrid {
                tick: Grid::parse("0.0001").unwrap(),
                lot: Grid::parse("0.1").unwrap(),
            },
        )]);
        BybitProto::new(
            "bybit-0".into(),
            vec![RefTarget {
                okx: arb_swap().id,
                ref_symbol: "ARBUSDT".into(),
                price_mult: 1.0,
            }],
            &grids,
            strict,
            10,
            Arc::new(FeedCounters::default()),
        )
    }

    const SNAP: &str = r#"{"topic":"orderbook.50.ARBUSDT","type":"snapshot","ts":1700000000000,"data":{"s":"ARBUSDT","b":[["0.5000","10.5"],["0.4999","3"]],"a":[["0.5001","7"]],"u":100,"seq":9},"cts":1700000000000}"#;

    #[test]
    fn snapshot_delta_and_top_changes() {
        let mut p = proto(true);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_connect(&mut send);
        assert!(
            send[0].contains("orderbook.50.ARBUSDT") && send[0].contains("publicTrade.ARBUSDT")
        );
        send.clear();
        p.on_text(SNAP, Nanos(1), &mut out, &mut send);
        let MarketEvent::Ref(q) = out[0] else {
            panic!("{out:?}")
        };
        assert_eq!((q.bid, q.ask, q.bid_qty), (0.5, 0.5001, 10.5));
        // Delta that only touches level 2 → top unchanged → no new quote.
        let d = r#"{"topic":"orderbook.50.ARBUSDT","type":"delta","ts":1700000000010,"data":{"s":"ARBUSDT","b":[["0.4999","0"]],"a":[],"u":101,"seq":10}}"#;
        p.on_text(d, Nanos(2), &mut out, &mut send);
        assert_eq!(out.len(), 1);
        // Delta removing the best bid → top changes.
        let d = r#"{"topic":"orderbook.50.ARBUSDT","type":"delta","ts":1700000000020,"data":{"s":"ARBUSDT","b":[["0.5000","0"],["0.4998","1"]],"a":[],"u":102,"seq":11}}"#;
        p.on_text(d, Nanos(3), &mut out, &mut send);
        let MarketEvent::Ref(q) = out[1] else {
            panic!()
        };
        assert_eq!(q.bid, 0.4998);
        assert!(send.is_empty());
    }

    #[test]
    fn gap_triggers_resubscribe_when_strict() {
        let mut p = proto(true);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_text(SNAP, Nanos(1), &mut out, &mut send);
        let d = r#"{"topic":"orderbook.50.ARBUSDT","type":"delta","ts":1,"data":{"s":"ARBUSDT","b":[],"a":[],"u":105,"seq":12}}"#;
        p.on_text(d, Nanos(2), &mut out, &mut send);
        assert_eq!(send.len(), 2);
        assert!(matches!(&out[1], MarketEvent::Status(s) if s.state == FeedState::Resyncing));

        let mut lax = proto(false);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        lax.on_text(SNAP, Nanos(1), &mut out, &mut send);
        lax.on_text(d, Nanos(2), &mut out, &mut send);
        assert!(send.is_empty());
    }

    #[test]
    fn trades_and_acks() {
        let mut p = proto(true);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        p.on_text(
            r#"{"success":true,"ret_msg":"pong","conn_id":"x","op":"ping"}"#,
            Nanos(0),
            &mut out,
            &mut send,
        );
        let t = r#"{"topic":"publicTrade.ARBUSDT","type":"snapshot","ts":1,"data":[{"T":1700000000001,"s":"ARBUSDT","S":"Sell","v":"12.5","p":"0.5","L":"MinusTick","i":"abc","BT":false}]}"#;
        p.on_text(t, Nanos(1), &mut out, &mut send);
        let MarketEvent::RefTrade(tr) = out[0] else {
            panic!()
        };
        assert_eq!((tr.taker_side, tr.qty_base), (Side::Sell, 12.5));
        assert_eq!(FeedCounters::get(&p.counters.parse_errors), 0);
    }
}
