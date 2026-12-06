//! OKX public WebSocket protocol: books + trades for a set of instruments on one connection.
//!
//! Resync (brief §4.1): when a consumer's book fails a sequence or crossed check it sends
//! [`OkxPublicCmd::Resync`]; we unsubscribe and resubscribe that instrument's book channel,
//! which makes OKX push a fresh snapshot. Resyncs are rate-limited per instrument and
//! against OKX's per-connection subscribe budget; if the budget runs out we reconnect, which
//! resnapshots everything on this connection.

use super::errors::OkxCode;
use super::parse::{OkxMsg, parse_public};
use crate::ws::{FeedCounters, Flow, WsProtocol};
use mm_core::{FeedState, FeedStatus, Instrument, MarketEvent, Nanos, Symbol, Venue};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Minimum gap between two resyncs of the same instrument.
const RESYNC_MIN_GAP: Duration = Duration::from_secs(2);
/// Log at most this many parse errors in full per connection before sampling.
const PARSE_ERR_LOG_FULL: u64 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxPublicCmd {
    /// Drop and re-request the book snapshot for one instrument.
    Resync(Symbol),
}

pub struct OkxPublicProto {
    name: String,
    insts: Arc<HashMap<Symbol, Instrument>>,
    subs: Vec<Symbol>,
    books_channel: String,
    trades_channel: String,
    counters: Arc<FeedCounters>,
    last_resync: HashMap<Symbol, Instant>,
    budget_window: Instant,
    budget_used: u32,
    budget_per_hour: u32,
    parse_errors: u64,
}

impl OkxPublicProto {
    pub fn new(
        name: String,
        insts: Arc<HashMap<Symbol, Instrument>>,
        subs: Vec<Symbol>,
        books_channel: String,
        trades_channel: String,
        subscribe_budget_per_hour: u32,
        counters: Arc<FeedCounters>,
    ) -> OkxPublicProto {
        OkxPublicProto {
            name,
            insts,
            subs,
            books_channel,
            trades_channel,
            counters,
            last_resync: HashMap::new(),
            budget_window: Instant::now(),
            budget_used: 0,
            // Keep headroom under OKX's limit for the initial subscribe and manual actions.
            budget_per_hour: subscribe_budget_per_hour.saturating_mul(4) / 5,
            parse_errors: 0,
        }
    }

    pub fn subs(&self) -> &[Symbol] {
        &self.subs
    }

    fn take_budget(&mut self, n: u32) -> bool {
        if self.budget_window.elapsed() >= Duration::from_secs(3600) {
            self.budget_window = Instant::now();
            self.budget_used = 0;
        }
        if self.budget_used + n > self.budget_per_hour {
            return false;
        }
        self.budget_used += n;
        true
    }

    fn status(&self, inst: Option<Symbol>, state: FeedState, detail: &str) -> MarketEvent {
        MarketEvent::Status(FeedStatus {
            venue: Venue::Okx,
            conn: self.name.clone(),
            inst: inst.map(|s| mm_core::InstrumentId::new(Venue::Okx, s)),
            state,
            detail: detail.to_owned(),
            ts: mm_core::clock::now(),
        })
    }
}

fn op(op: &str, args: Vec<serde_json::Value>) -> String {
    json!({ "op": op, "args": args }).to_string()
}

impl WsProtocol for OkxPublicProto {
    type Cmd = OkxPublicCmd;

    fn on_connect(&mut self, send: &mut Vec<String>) {
        // A fresh connection gets fresh snapshots for everything: forget resync history.
        self.last_resync.clear();
        self.budget_window = Instant::now();
        self.budget_used = 1;
        let mut args = Vec::with_capacity(self.subs.len() * 2);
        for s in &self.subs {
            args.push(json!({"channel": self.books_channel, "instId": s.as_str()}));
            args.push(json!({"channel": self.trades_channel, "instId": s.as_str()}));
        }
        info!(conn = %self.name, instruments = self.subs.len(), "subscribing books + trades");
        send.push(op("subscribe", args));
    }

    fn ping_text(&self) -> Option<String> {
        Some("ping".into())
    }

    fn on_text(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<MarketEvent>,
        _send: &mut Vec<String>,
    ) -> Flow {
        match parse_public(text, recv, &self.insts, out) {
            Ok(OkxMsg::Data { .. } | OkxMsg::Pong) => Flow::Continue,
            Ok(OkxMsg::Ignored(ch)) => {
                debug!(conn = %self.name, channel = %ch, "push on unhandled channel");
                Flow::Continue
            }
            Ok(OkxMsg::Event {
                event,
                code,
                msg,
                channel,
                inst_id,
            }) => {
                let code_s = code.unwrap_or_default();
                let okx = OkxCode::from_code(&code_s);
                match event.as_str() {
                    "subscribe" | "unsubscribe" => {
                        debug!(conn = %self.name, %event, ?channel, ?inst_id, "ack");
                        Flow::Continue
                    }
                    "notice" if okx == OkxCode::WsServiceUpgradeNotice => {
                        warn!(conn = %self.name, msg = ?msg, "OKX upgrade notice; reconnecting now");
                        Flow::Reconnect(okx.explain())
                    }
                    _ => {
                        FeedCounters::inc(&self.counters.venue_errors, 1);
                        warn!(
                            conn = %self.name, %event, code = %code_s, meaning = %okx,
                            msg = ?msg, raw = %text, "OKX event"
                        );
                        Flow::Continue
                    }
                }
            }
            Err(e) => {
                self.parse_errors += 1;
                FeedCounters::inc(&self.counters.parse_errors, 1);
                if self.parse_errors <= PARSE_ERR_LOG_FULL || self.parse_errors.is_multiple_of(1000)
                {
                    let head: String = text.chars().take(400).collect();
                    warn!(conn = %self.name, error = %e, count = self.parse_errors, raw = %head,
                        "OKX frame could not be parsed; affected book will resync on its next gap");
                }
                Flow::Continue
            }
        }
    }

    fn on_command(
        &mut self,
        cmd: OkxPublicCmd,
        out: &mut Vec<MarketEvent>,
        send: &mut Vec<String>,
    ) -> Flow {
        let OkxPublicCmd::Resync(sym) = cmd;
        if !self.subs.contains(&sym) {
            warn!(conn = %self.name, inst = %sym, "resync for an instrument not on this connection");
            return Flow::Continue;
        }
        if let Some(t) = self.last_resync.get(&sym)
            && t.elapsed() < RESYNC_MIN_GAP
        {
            return Flow::Continue;
        }
        if !self.take_budget(2) {
            warn!(conn = %self.name, "hourly subscribe budget exhausted; reconnecting to resnapshot all");
            return Flow::Reconnect("resync budget exhausted".into());
        }
        self.last_resync.insert(sym, Instant::now());
        FeedCounters::inc(&self.counters.resyncs, 1);
        let arg = json!({"channel": self.books_channel, "instId": sym.as_str()});
        send.push(op("unsubscribe", vec![arg.clone()]));
        send.push(op("subscribe", vec![arg]));
        out.push(self.status(
            Some(sym),
            FeedState::Resyncing,
            "book resubscribed for a fresh snapshot",
        ));
        Flow::Continue
    }

    fn on_disconnect(&mut self, reason: &str, out: &mut Vec<MarketEvent>) {
        for s in self.subs.clone() {
            out.push(self.status(Some(s), FeedState::Disconnected, reason));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::parse::tests::table;

    fn proto() -> OkxPublicProto {
        let t = table();
        let subs: Vec<Symbol> = t.keys().copied().collect();
        OkxPublicProto::new(
            "okx-public-0".into(),
            Arc::new(t),
            subs,
            "books".into(),
            "trades".into(),
            10,
            Arc::new(FeedCounters::default()),
        )
    }

    #[test]
    fn subscribe_and_resync_rate_limits() {
        let mut p = proto();
        let mut send = Vec::new();
        p.on_connect(&mut send);
        assert!(send[0].contains("\"op\":\"subscribe\"") && send[0].contains("trades"));
        let sym = p.subs()[0];
        let (mut out, mut send) = (Vec::new(), Vec::new());
        assert_eq!(
            p.on_command(OkxPublicCmd::Resync(sym), &mut out, &mut send),
            Flow::Continue
        );
        assert_eq!(send.len(), 2);
        assert!(send[0].contains("unsubscribe") && send[1].contains("\"subscribe\""));
        // Second request within 2 s is suppressed.
        send.clear();
        p.on_command(OkxPublicCmd::Resync(sym), &mut out, &mut send);
        assert!(send.is_empty());
        // Budget: 10/h × 0.8 = 8; 1 used by connect, 2 by the resync → 5 left = 2 more resyncs.
        p.last_resync.clear();
        p.on_command(OkxPublicCmd::Resync(sym), &mut out, &mut send);
        p.last_resync.clear();
        p.on_command(OkxPublicCmd::Resync(sym), &mut out, &mut send);
        p.last_resync.clear();
        assert!(matches!(
            p.on_command(OkxPublicCmd::Resync(sym), &mut out, &mut send),
            Flow::Reconnect(_)
        ));
    }

    #[test]
    fn upgrade_notice_reconnects_and_disconnect_reports() {
        let mut p = proto();
        let (mut out, mut send) = (Vec::new(), Vec::new());
        let f = p.on_text(r#"{"event":"notice","code":"64008","msg":"The connection will soon be closed for a service upgrade."}"#, Nanos(0), &mut out, &mut send);
        assert!(matches!(f, Flow::Reconnect(_)));
        p.on_disconnect("test", &mut out);
        assert!(
            matches!(&out[0], MarketEvent::Status(s) if s.state == FeedState::Disconnected && s.inst.is_some())
        );
    }
}
