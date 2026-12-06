//! Parser for OKX public WebSocket messages (books, trades, events).
//!
//! One function used by the live connector, the recorder's stats tool and (later) the
//! backtester's replay, so recorded data always goes through the live code path.
//!
//! Shapes (OKX v5):
//! * push:  `{"arg":{"channel":"books","instId":"X"},"action":"snapshot"|"update","data":[{
//!   "asks":[["px","sz","0","n"],…],"bids":[…],"ts":"ms","checksum":i,"prevSeqId":i,"seqId":i}]}`
//! * trade: `{"arg":{"channel":"trades","instId":"X"},"data":[{"instId":"X","tradeId":"1",
//!   "px":"…","sz":"…","side":"buy","ts":"ms"}]}`
//! * event: `{"event":"subscribe"|"unsubscribe"|"error"|"notice","arg":{…},"code":"…","msg":"…"}`
//! * the literal text `pong`.
//!
//! Book sizes for SWAP are in contracts; they become lots of the instrument here.
//! The OKX CRC32 checksum is not verified: it must be computed over OKX's original price and
//! size strings, which we do not keep on the hot path. Sequence chaining (`prevSeqId`) plus the
//! crossed-book check in `mm-book` are the integrity guard; see docs/00_SYSTEM_OVERVIEW.md.

use mm_core::{
    BookUpdate, BookUpdateKind, Instrument, MarketEvent, Nanos, Px, Qty, Rounding, Side, Symbol,
    TradePrint,
};
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParseError {
    #[error("malformed JSON: {0}")]
    Json(String),
    #[error("instrument {0} not in our instrument table")]
    UnknownInstrument(String),
    #[error("bad number in {field}: {detail}")]
    Number { field: &'static str, detail: String },
    #[error("unexpected message shape: {0}")]
    Shape(String),
}

/// What a frame turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum OkxMsg {
    Pong,
    /// Subscription ack, error or notice. `code` is OKX's string code when present.
    Event {
        event: String,
        code: Option<String>,
        msg: Option<String>,
        channel: Option<String>,
        inst_id: Option<String>,
    },
    /// Data was pushed; this many events were appended to `out`.
    Data {
        channel: Channel,
        events: usize,
    },
    /// A data push on a channel we do not handle.
    Ignored(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Books,
    Trades,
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
    action: Option<&'a str>,
    #[serde(borrow, default)]
    data: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Arg<'a> {
    #[serde(borrow)]
    channel: &'a str,
    #[serde(borrow, default, rename = "instId")]
    inst_id: Option<&'a str>,
}

/// One book level: first two string fields of the array (px, sz); the rest is ignored so a
/// change in trailing fields (deprecated "0", order count) cannot break parsing.
struct RawLevel<'a>(&'a str, &'a str);

impl<'de: 'a, 'a> Deserialize<'de> for RawLevel<'a> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = RawLevel<'a>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[px, sz, ...]")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let px: &'a str = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let sz: &'a str = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawLevel(px, sz))
            }
        }
        d.deserialize_seq(V(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct RawBook<'a> {
    #[serde(borrow, default)]
    asks: Vec<RawLevel<'a>>,
    #[serde(borrow, default)]
    bids: Vec<RawLevel<'a>>,
    #[serde(borrow)]
    ts: &'a str,
    #[serde(rename = "seqId")]
    seq_id: i64,
    #[serde(rename = "prevSeqId", default)]
    prev_seq_id: Option<i64>,
}

#[derive(Deserialize)]
struct RawTrade<'a> {
    #[serde(borrow, rename = "instId")]
    inst_id: &'a str,
    #[serde(borrow, rename = "tradeId")]
    trade_id: &'a str,
    #[serde(borrow)]
    px: &'a str,
    #[serde(borrow)]
    sz: &'a str,
    #[serde(borrow)]
    side: &'a str,
    #[serde(borrow)]
    ts: &'a str,
}

fn ms_to_nanos(s: &str, field: &'static str) -> Result<Nanos, ParseError> {
    s.parse::<i64>()
        .map(Nanos::from_millis)
        .map_err(|e| ParseError::Number {
            field,
            detail: format!("'{s}': {e}"),
        })
}

fn levels(inst: &Instrument, raw: &[RawLevel<'_>]) -> Result<Vec<(Px, Qty)>, ParseError> {
    let mut out = Vec::with_capacity(raw.len());
    for l in raw {
        let px = inst
            .tick
            .parse_units(l.0, Rounding::Exact)
            .map_err(|e| ParseError::Number {
                field: "book px",
                detail: e.to_string(),
            })?;
        let qty = inst
            .lot
            .parse_units(l.1, Rounding::Exact)
            .map_err(|e| ParseError::Number {
                field: "book sz",
                detail: e.to_string(),
            })?;
        out.push((Px(px), Qty(qty)));
    }
    Ok(out)
}

fn lookup<'m>(
    insts: &'m HashMap<Symbol, Instrument>,
    id: &str,
) -> Result<&'m Instrument, ParseError> {
    Symbol::new(id)
        .ok()
        .and_then(|s| insts.get(&s))
        .ok_or_else(|| ParseError::UnknownInstrument(id.to_owned()))
}

/// Parse one public frame, appending normalised events to `out`.
pub fn parse_public(
    text: &str,
    recv: Nanos,
    insts: &HashMap<Symbol, Instrument>,
    out: &mut Vec<MarketEvent>,
) -> Result<OkxMsg, ParseError> {
    if text == "pong" {
        return Ok(OkxMsg::Pong);
    }
    let env: Envelope<'_> =
        serde_json::from_str(text).map_err(|e| ParseError::Json(e.to_string()))?;
    if let Some(event) = env.event {
        return Ok(OkxMsg::Event {
            event: event.to_owned(),
            code: env.code,
            msg: env.msg,
            channel: env.arg.as_ref().map(|a| a.channel.to_owned()),
            inst_id: env.arg.as_ref().and_then(|a| a.inst_id.map(str::to_owned)),
        });
    }
    let (Some(arg), Some(data)) = (env.arg, env.data) else {
        return Err(ParseError::Shape("neither event nor arg+data".into()));
    };
    let channel = arg.channel;
    if channel.starts_with("books") {
        let inst_id = arg
            .inst_id
            .ok_or_else(|| ParseError::Shape("book push without instId".into()))?;
        let inst = lookup(insts, inst_id)?;
        let kind = match env.action {
            Some("snapshot") => BookUpdateKind::Snapshot,
            Some("update") => BookUpdateKind::Delta,
            // books5 / bbo-tbt push full snapshots without an action.
            None => BookUpdateKind::Snapshot,
            Some(a) => return Err(ParseError::Shape(format!("unknown book action {a}"))),
        };
        let books: Vec<RawBook<'_>> =
            serde_json::from_str(data.get()).map_err(|e| ParseError::Json(e.to_string()))?;
        let n = books.len();
        for b in books {
            out.push(MarketEvent::Book(BookUpdate {
                inst: inst.id,
                kind,
                // OKX sends -1 on snapshots.
                prev_seq: b.prev_seq_id.filter(|p| *p >= 0),
                seq: b.seq_id,
                bids: levels(inst, &b.bids)?,
                asks: levels(inst, &b.asks)?,
                exch_ts: ms_to_nanos(b.ts, "book ts")?,
                recv_ts: recv,
            }));
        }
        return Ok(OkxMsg::Data {
            channel: Channel::Books,
            events: n,
        });
    }
    if channel == "trades" || channel == "trades-all" {
        let trades: Vec<RawTrade<'_>> =
            serde_json::from_str(data.get()).map_err(|e| ParseError::Json(e.to_string()))?;
        let n = trades.len();
        for t in trades {
            let inst = lookup(insts, t.inst_id)?;
            let taker_side = match t.side {
                "buy" => Side::Buy,
                "sell" => Side::Sell,
                s => return Err(ParseError::Shape(format!("trade side '{s}'"))),
            };
            out.push(MarketEvent::Trade(TradePrint {
                inst: inst.id,
                px: Px(inst.tick.parse_units(t.px, Rounding::Exact).map_err(|e| {
                    ParseError::Number {
                        field: "trade px",
                        detail: e.to_string(),
                    }
                })?),
                qty: Qty(inst.lot.parse_units(t.sz, Rounding::Exact).map_err(|e| {
                    ParseError::Number {
                        field: "trade sz",
                        detail: e.to_string(),
                    }
                })?),
                taker_side,
                trade_id: t.trade_id.parse().map_err(|e| ParseError::Number {
                    field: "tradeId",
                    detail: format!("{e}"),
                })?,
                exch_ts: ms_to_nanos(t.ts, "trade ts")?,
                recv_ts: recv,
            }));
        }
        return Ok(OkxMsg::Data {
            channel: Channel::Trades,
            events: n,
        });
    }
    Ok(OkxMsg::Ignored(channel.to_owned()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::okx::instruments::RawInstrument;

    pub(crate) fn arb_swap() -> Instrument {
        let r: RawInstrument = serde_json::from_str(
            r#"{"instType":"SWAP","instId":"ARB-USDT-SWAP","instFamily":"ARB-USDT","ctType":"linear","ctVal":"10","ctMult":"1","ctValCcy":"ARB","settleCcy":"USDT","tickSz":"0.0001","lotSz":"1","minSz":"1","state":"live","listTime":"0","groupId":"1"}"#,
        )
        .unwrap();
        r.to_instrument().unwrap()
    }

    pub(crate) fn table() -> HashMap<Symbol, Instrument> {
        let i = arb_swap();
        HashMap::from([(i.id.symbol, i)])
    }

    #[test]
    fn book_snapshot_and_update() {
        let snap = r#"{"arg":{"channel":"books","instId":"ARB-USDT-SWAP"},"action":"snapshot","data":[{"asks":[["0.5001","120","0","3"],["0.5002","10","0","1"]],"bids":[["0.5000","15","0","2"]],"ts":"1796576400123","checksum":-1200119424,"prevSeqId":-1,"seqId":1000}]}"#;
        let mut out = Vec::new();
        let m = parse_public(snap, Nanos(5), &table(), &mut out).unwrap();
        assert_eq!(
            m,
            OkxMsg::Data {
                channel: Channel::Books,
                events: 1
            }
        );
        let MarketEvent::Book(b) = &out[0] else {
            panic!()
        };
        assert_eq!(b.kind, BookUpdateKind::Snapshot);
        assert_eq!(b.prev_seq, None);
        assert_eq!(b.seq, 1000);
        assert_eq!(b.asks, vec![(Px(5001), Qty(120)), (Px(5002), Qty(10))]);
        assert_eq!(b.bids, vec![(Px(5000), Qty(15))]);
        assert_eq!(b.exch_ts, Nanos::from_millis(1_796_576_400_123));
        assert_eq!(b.recv_ts, Nanos(5));

        let upd = r#"{"arg":{"channel":"books","instId":"ARB-USDT-SWAP"},"action":"update","data":[{"asks":[["0.5001","0","0","0"]],"bids":[],"ts":"1796576400223","checksum":1,"prevSeqId":1000,"seqId":1001}]}"#;
        out.clear();
        parse_public(upd, Nanos(6), &table(), &mut out).unwrap();
        let MarketEvent::Book(b) = &out[0] else {
            panic!()
        };
        assert_eq!(
            (b.kind, b.prev_seq, b.seq),
            (BookUpdateKind::Delta, Some(1000), 1001)
        );
        assert_eq!(b.asks, vec![(Px(5001), Qty(0))]);
    }

    #[test]
    fn trades_events_and_pong() {
        let t = r#"{"arg":{"channel":"trades","instId":"ARB-USDT-SWAP"},"data":[{"instId":"ARB-USDT-SWAP","tradeId":"130639474","px":"0.5001","sz":"7","side":"sell","ts":"1796576400999","count":"2"}]}"#;
        let mut out = Vec::new();
        parse_public(t, Nanos(1), &table(), &mut out).unwrap();
        let MarketEvent::Trade(tp) = out[0] else {
            panic!()
        };
        assert_eq!(
            (tp.px, tp.qty, tp.taker_side, tp.trade_id),
            (Px(5001), Qty(7), Side::Sell, 130639474)
        );

        assert_eq!(
            parse_public("pong", Nanos(0), &table(), &mut out).unwrap(),
            OkxMsg::Pong
        );
        let ev = r#"{"event":"error","code":"60018","msg":"Wrong URL or channel:books,instId:NOPE-USDT-SWAP doesn't exist.","connId":"a4d3ae55"}"#;
        let OkxMsg::Event { event, code, .. } =
            parse_public(ev, Nanos(0), &table(), &mut out).unwrap()
        else {
            panic!()
        };
        assert_eq!((event.as_str(), code.as_deref()), ("error", Some("60018")));
    }

    #[test]
    fn rejects_bad_input() {
        let mut out = Vec::new();
        assert!(matches!(
            parse_public("{nope", Nanos(0), &table(), &mut out),
            Err(ParseError::Json(_))
        ));
        let unknown = r#"{"arg":{"channel":"books","instId":"XYZ-USDT-SWAP"},"action":"snapshot","data":[{"asks":[],"bids":[],"ts":"1","seqId":1,"prevSeqId":-1}]}"#;
        assert!(matches!(
            parse_public(unknown, Nanos(0), &table(), &mut out),
            Err(ParseError::UnknownInstrument(_))
        ));
        let off_tick = r#"{"arg":{"channel":"books","instId":"ARB-USDT-SWAP"},"action":"snapshot","data":[{"asks":[["0.50015","1","0","1"]],"bids":[],"ts":"1","seqId":1,"prevSeqId":-1}]}"#;
        assert!(matches!(
            parse_public(off_tick, Nanos(0), &table(), &mut out),
            Err(ParseError::Number { .. })
        ));
    }
}
