//! Binance USD-M futures public feed: `bookTicker` (best bid/ask) and `aggTrade`.
//!
//! Binance is usually the lead venue for fair value (brief §1.3). We only need its top of
//! book, and `bookTicker` is its lowest-latency stream for that; it deliberately skips
//! intermediate updates, so update ids are only required to increase.

use super::RefTarget;
use crate::error::ExchangeError;
use crate::http::get_text;
use crate::okx::rest::WithRaw;
use crate::ws::{FeedCounters, Flow, WsProtocol};
use mm_core::clock::now;
use mm_core::{FeedState, FeedStatus, MarketEvent, Nanos, RefQuote, RefTrade, Side, Venue};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// USDT-margined perpetuals currently trading, from `GET /fapi/v1/exchangeInfo`.
pub async fn perp_symbols(
    http: &reqwest::Client,
    rest_url: &str,
) -> Result<WithRaw<HashSet<String>>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Sym {
        symbol: String,
        #[serde(default)]
        contract_type: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        quote_asset: String,
    }
    #[derive(Deserialize)]
    struct Info {
        symbols: Vec<Sym>,
    }
    let url = format!("{}/fapi/v1/exchangeInfo", rest_url.trim_end_matches('/'));
    let raw = get_text(http, &url, &[]).await?;
    let info: Info =
        serde_json::from_str(&raw).map_err(|e| ExchangeError::parse("exchangeInfo", e))?;
    let value = info
        .symbols
        .into_iter()
        .filter(|s| {
            s.contract_type == "PERPETUAL" && s.status == "TRADING" && s.quote_asset == "USDT"
        })
        .map(|s| s.symbol)
        .collect();
    Ok(WithRaw { value, raw })
}

pub struct BinanceProto {
    name: String,
    /// Keyed by upper-case Binance symbol.
    targets: HashMap<String, RefTarget>,
    last_u: HashMap<String, i64>,
    max_args: usize,
    counters: Arc<FeedCounters>,
    next_id: u64,
    parse_errors: u64,
}

impl BinanceProto {
    pub fn new(
        name: String,
        targets: Vec<RefTarget>,
        max_args: usize,
        counters: Arc<FeedCounters>,
    ) -> BinanceProto {
        BinanceProto {
            name,
            targets: targets
                .into_iter()
                .map(|t| (t.ref_symbol.to_ascii_uppercase(), t))
                .collect(),
            last_u: HashMap::new(),
            max_args: max_args.max(2),
            counters,
            next_id: 1,
            parse_errors: 0,
        }
    }
}

#[derive(Deserialize)]
struct Combined<'a> {
    #[serde(borrow)]
    stream: &'a str,
    #[serde(borrow)]
    data: &'a serde_json::value::RawValue,
}

#[derive(Deserialize)]
struct BookTicker<'a> {
    #[serde(rename = "u")]
    update_id: i64,
    #[serde(rename = "T", default)]
    tx_time: i64,
    #[serde(rename = "E", default)]
    event_time: i64,
    #[serde(borrow, rename = "s")]
    symbol: &'a str,
    #[serde(borrow, rename = "b")]
    bid: &'a str,
    #[serde(borrow, rename = "B")]
    bid_qty: &'a str,
    #[serde(borrow, rename = "a")]
    ask: &'a str,
    #[serde(borrow, rename = "A")]
    ask_qty: &'a str,
}

#[derive(Deserialize)]
struct AggTrade<'a> {
    #[serde(borrow, rename = "s")]
    symbol: &'a str,
    #[serde(borrow, rename = "p")]
    px: &'a str,
    #[serde(borrow, rename = "q")]
    qty: &'a str,
    #[serde(rename = "T")]
    trade_time: i64,
    /// Buyer is the maker → the aggressor sold.
    #[serde(rename = "m")]
    buyer_is_maker: bool,
}

fn f(s: &str) -> Result<f64, String> {
    s.parse::<f64>().map_err(|e| format!("'{s}': {e}"))
}

impl BinanceProto {
    fn handle(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<MarketEvent>,
    ) -> Result<(), String> {
        let c: Combined<'_> = match serde_json::from_str(text) {
            Ok(c) => c,
            Err(_) => {
                // Subscription acks {"result":null,"id":n} and errors {"error":{..},"id":n}.
                let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
                if v.get("error").is_some() {
                    FeedCounters::inc(&self.counters.venue_errors, 1);
                    warn!(conn = %self.name, raw = %text, "Binance error response");
                } else {
                    debug!(conn = %self.name, raw = %text, "Binance ack");
                }
                return Ok(());
            }
        };
        if c.stream.ends_with("@bookTicker") {
            let b: BookTicker<'_> =
                serde_json::from_str(c.data.get()).map_err(|e| e.to_string())?;
            let Some(t) = self.targets.get(b.symbol) else {
                return Err(format!("unexpected symbol {}", b.symbol));
            };
            let last = self.last_u.entry(b.symbol.to_owned()).or_insert(i64::MIN);
            if b.update_id <= *last {
                return Ok(()); // out of order; bookTicker ids only need to increase
            }
            *last = b.update_id;
            let m = t.price_mult;
            let ts = if b.tx_time > 0 {
                b.tx_time
            } else {
                b.event_time
            };
            out.push(MarketEvent::Ref(RefQuote {
                ref_venue: Venue::Binance,
                inst: t.okx,
                bid: f(b.bid)? / m,
                bid_qty: f(b.bid_qty)? * m,
                ask: f(b.ask)? / m,
                ask_qty: f(b.ask_qty)? * m,
                update_id: b.update_id,
                exch_ts: Nanos::from_millis(ts),
                recv_ts: recv,
            }));
        } else if c.stream.ends_with("@aggTrade") {
            let a: AggTrade<'_> = serde_json::from_str(c.data.get()).map_err(|e| e.to_string())?;
            let Some(t) = self.targets.get(a.symbol) else {
                return Err(format!("unexpected symbol {}", a.symbol));
            };
            let m = t.price_mult;
            out.push(MarketEvent::RefTrade(RefTrade {
                ref_venue: Venue::Binance,
                inst: t.okx,
                px: f(a.px)? / m,
                qty_base: f(a.qty)? * m,
                taker_side: if a.buyer_is_maker {
                    Side::Sell
                } else {
                    Side::Buy
                },
                exch_ts: Nanos::from_millis(a.trade_time),
                recv_ts: recv,
            }));
        }
        Ok(())
    }
}

impl WsProtocol for BinanceProto {
    type Cmd = ();

    fn on_connect(&mut self, send: &mut Vec<String>) {
        self.last_u.clear();
        let mut streams: Vec<String> = Vec::with_capacity(self.targets.len() * 2);
        let mut syms: Vec<&String> = self.targets.keys().collect();
        syms.sort();
        for s in syms {
            let l = s.to_ascii_lowercase();
            streams.push(format!("{l}@bookTicker"));
            streams.push(format!("{l}@aggTrade"));
        }
        info!(conn = %self.name, symbols = self.targets.len(), "subscribing bookTicker + aggTrade");
        for chunk in streams.chunks(self.max_args) {
            send.push(
                json!({"method": "SUBSCRIBE", "params": chunk, "id": self.next_id}).to_string(),
            );
            self.next_id += 1;
        }
    }

    fn ping_text(&self) -> Option<String> {
        None // Binance pings us; tungstenite answers with pong.
    }

    fn on_text(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<MarketEvent>,
        _send: &mut Vec<String>,
    ) -> Flow {
        if let Err(e) = self.handle(text, recv, out) {
            self.parse_errors += 1;
            FeedCounters::inc(&self.counters.parse_errors, 1);
            if self.parse_errors <= 20 || self.parse_errors.is_multiple_of(1000) {
                let head: String = text.chars().take(300).collect();
                warn!(conn = %self.name, error = %e, raw = %head, "Binance frame could not be parsed");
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
        for t in self.targets.values() {
            out.push(MarketEvent::Status(FeedStatus {
                venue: Venue::Binance,
                conn: self.name.clone(),
                inst: Some(t.okx),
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

    fn proto(mult: f64) -> BinanceProto {
        BinanceProto::new(
            "binance-0".into(),
            vec![RefTarget {
                okx: arb_swap().id,
                ref_symbol: "ARBUSDT".into(),
                price_mult: mult,
            }],
            200,
            Arc::new(FeedCounters::default()),
        )
    }

    #[test]
    fn book_ticker_scaled_and_ordered() {
        let mut p = proto(1000.0);
        let mut send = Vec::new();
        p.on_connect(&mut send);
        assert!(send[0].contains("arbusdt@bookTicker") && send[0].contains("SUBSCRIBE"));
        let mut out = Vec::new();
        let m = r#"{"stream":"arbusdt@bookTicker","data":{"e":"bookTicker","u":400900217,"E":1568014460893,"T":1568014460891,"s":"ARBUSDT","b":"500.0","B":"2","a":"501.0","A":"3"}}"#;
        p.on_text(m, Nanos(1), &mut out, &mut send);
        let MarketEvent::Ref(q) = out[0] else {
            panic!()
        };
        assert_eq!((q.bid, q.ask, q.bid_qty), (0.5, 0.501, 2000.0));
        assert_eq!(q.exch_ts, Nanos::from_millis(1568014460891));
        // An older update id is dropped.
        let old = m.replace("400900217", "400900216");
        p.on_text(&old, Nanos(2), &mut out, &mut send);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn agg_trade_side_and_acks() {
        let mut p = proto(1.0);
        let (mut out, mut send) = (Vec::new(), Vec::new());
        let m = r#"{"stream":"arbusdt@aggTrade","data":{"e":"aggTrade","E":1,"a":5,"s":"ARBUSDT","p":"0.5","q":"100","f":1,"l":2,"T":1700000000000,"m":true}}"#;
        p.on_text(m, Nanos(1), &mut out, &mut send);
        let MarketEvent::RefTrade(t) = out[0] else {
            panic!()
        };
        assert_eq!((t.taker_side, t.px, t.qty_base), (Side::Sell, 0.5, 100.0));
        p.on_text(r#"{"result":null,"id":1}"#, Nanos(2), &mut out, &mut send);
        assert_eq!(FeedCounters::get(&p.counters.parse_errors), 0);
    }
}
