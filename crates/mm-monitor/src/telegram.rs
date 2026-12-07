//! Telegram alerts (§7): one-way messages to the operator's phone.
//!
//! What is sent:
//! * engine started / stopping;
//! * desk state changes (halts) and quoting switched on/off: critical;
//! * trading link down (after it stays down a few seconds) and restored;
//! * every WARN / CRITICAL line of the desk's event log (auto-drops, risk triggers, stress), with
//!   repeats of the same kind collapsed so a flapping trigger cannot flood the chat;
//! * drawdown and daily loss passing half and 80% of their limits;
//! * journal records dropped (storage cannot keep up);
//! * a daily summary at 00:00 UTC.
//!
//! Design rules: the alerter only reads the engine snapshot (never the hot path); the queue is
//! bounded and drops informational messages first; sends are rate limited and retried with
//! back-off; the bot token is never written to a log or an error (it is part of the URL).
//! Commands from Telegram (halt, flatten, ...) are deliberately not accepted: a phone message
//! must never be able to trade.

use mm_core::config::Config;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Seconds a trading-link outage must last before it is reported (reconnects are normal).
const LINK_DOWN_GRACE_MS: i64 = 5_000;
/// The same kind of event (source + instrument) is reported at most once per window; the
/// suppressed count is added to the next message of that kind.
const REPEAT_WINDOW_MS: i64 = 10 * 60_000;
/// Most messages waiting to be sent. Info is dropped first, critical last.
const QUEUE_MAX: usize = 200;
/// Telegram allows about one message per second per chat.
const MIN_GAP: Duration = Duration::from_millis(1_100);
/// Telegram's message length limit, with room for the header.
const MAX_LEN: usize = 3_900;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Warn,
    Critical,
}

impl Level {
    fn icon(self) -> &'static str {
        match self {
            Level::Info => "ℹ️",
            Level::Warn => "⚠️",
            Level::Critical => "🛑",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub level: Level,
    pub text: String,
}

fn alert(level: Level, text: impl Into<String>) -> Alert {
    Alert {
        level,
        text: text.into(),
    }
}

/// Bot credentials from the environment (`.env` is loaded by the engine at startup).
#[derive(Clone)]
pub struct Creds {
    pub token: String,
    pub chat_id: String,
}

impl std::fmt::Debug for Creds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Creds")
            .field("token", &"<redacted>")
            .field("chat_id", &self.chat_id)
            .finish()
    }
}

impl Creds {
    pub fn from_env() -> Option<Creds> {
        let token = std::env::var("TELEGRAM_BOT_TOKEN").ok()?.trim().to_owned();
        let chat_id = std::env::var("TELEGRAM_CHAT_ID").ok()?.trim().to_owned();
        (!token.is_empty() && !chat_id.is_empty()).then_some(Creds { token, chat_id })
    }
}

fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn usd(v: f64) -> String {
    let s = format!("{:.2}", v.abs());
    // thousands separators
    let (int, dec) = s.split_once('.').unwrap_or((&s, "00"));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{}${out}.{dec}", if v < 0.0 { "-" } else { "" })
}

/// Turns successive engine snapshots into alerts. Pure logic: no I/O, so it is unit-tested.
pub struct Alerter {
    label: String,
    capital: f64,
    max_dd_frac: f64,
    daily_loss_frac: f64,
    started: bool,
    desk_state: String,
    quoting_on: Option<bool>,
    link_up: Option<bool>,
    link_down_since: Option<i64>,
    link_reported_down: bool,
    last_event_ts: i64,
    seen_at_last_ts: Vec<String>,
    repeats: HashMap<String, (i64, u32)>,
    dd_band: u8,
    loss_band: u8,
    journal_dropped: u64,
    day: Option<i64>,
    last_snap: Option<Arc<Value>>,
}

impl Alerter {
    pub fn new(cfg: &Config, label: impl Into<String>) -> Alerter {
        Alerter {
            label: label.into(),
            capital: cfg.capital_usd,
            max_dd_frac: cfg.risk.max_drawdown_frac,
            daily_loss_frac: cfg.risk.desk_daily_loss_frac,
            started: false,
            desk_state: String::new(),
            quoting_on: None,
            link_up: None,
            link_down_since: None,
            link_reported_down: false,
            last_event_ts: 0,
            seen_at_last_ts: Vec::new(),
            repeats: HashMap::new(),
            dd_band: 0,
            loss_band: 0,
            journal_dropped: 0,
            day: None,
            last_snap: None,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Alerts caused by this snapshot (`now_ms` is wall-clock UTC milliseconds).
    pub fn observe(&mut self, snap: &Arc<Value>, now_ms: i64) -> Vec<Alert> {
        let s = snap.as_ref();
        let mut out = Vec::new();
        let acct = s.get("account").cloned().unwrap_or(Value::Null);

        // Daily summary: the first snapshot of a new UTC day reports the previous day.
        let day = now_ms.div_euclid(86_400_000);
        match self.day {
            Some(d) if d != day => {
                if let Some(prev) = self.last_snap.take() {
                    out.push(self.summary(&prev, "Daily summary (UTC day just ended)"));
                }
                self.loss_band = 0;
            }
            _ => {}
        }
        self.day = Some(day);

        if !self.started {
            self.started = true;
            let pairs = s
                .get("pairs")
                .and_then(Value::as_array)
                .map(|p| p.iter().filter(|x| x["hedge"] != json!(true)).count())
                .unwrap_or(0);
            out.push(alert(
                Level::Info,
                format!(
                    "Engine started: {} mode, capital {}, {pairs} pairs.",
                    s["mode"].as_str().unwrap_or("?"),
                    usd(self.capital)
                ),
            ));
            // Events from before this alerter started are history, not news.
            let evs = s["events"].as_array().cloned().unwrap_or_default();
            self.last_event_ts = evs
                .iter()
                .filter_map(|x| x["ts_ms"].as_i64())
                .max()
                .unwrap_or(0);
            self.seen_at_last_ts = evs
                .iter()
                .filter(|x| x["ts_ms"].as_i64() == Some(self.last_event_ts))
                .filter_map(|x| x["message"].as_str().map(str::to_owned))
                .collect();
        }

        // Desk state.
        let state = s["desk_state"].as_str().unwrap_or("").to_owned();
        if !self.desk_state.is_empty() && state != self.desk_state {
            let reason = s["desk_reason"].as_str().unwrap_or("");
            let lvl = if state == "RUNNING" {
                Level::Info
            } else {
                Level::Critical
            };
            out.push(alert(
                lvl,
                format!(
                    "Desk {} → {state}{}",
                    self.desk_state,
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {reason}")
                    }
                ),
            ));
        }
        self.desk_state = state;

        // Quoting switch.
        if let Some(q) = s["quoting_on"].as_bool() {
            if let Some(prev) = self.quoting_on
                && prev != q
            {
                out.push(if q {
                    alert(Level::Info, "Quoting switched ON.")
                } else {
                    alert(
                        Level::Warn,
                        "Quoting switched OFF: no new quotes are being placed.",
                    )
                });
            }
            self.quoting_on = Some(q);
        }

        // Trading link, with a grace period for normal reconnects.
        if let Some(up) = s["latency"]["trading_link_up"].as_bool() {
            if up {
                if self.link_reported_down {
                    out.push(alert(Level::Info, "Trading link restored."));
                }
                self.link_down_since = None;
                self.link_reported_down = false;
            } else {
                let since = *self.link_down_since.get_or_insert(now_ms);
                if !self.link_reported_down && now_ms - since >= LINK_DOWN_GRACE_MS {
                    self.link_reported_down = true;
                    out.push(alert(
                        Level::Critical,
                        format!(
                            "Trading link DOWN for {} s: quotes are pulled until it reconnects.",
                            (now_ms - since) / 1000
                        ),
                    ));
                }
            }
            self.link_up = Some(up);
        }

        // New WARN / CRITICAL events from the desk's log.
        if let Some(evs) = s["events"].as_array() {
            let mut fresh: Vec<&Value> = evs
                .iter()
                .filter(|e| {
                    let ts = e["ts_ms"].as_i64().unwrap_or(0);
                    let msg = e["message"].as_str().unwrap_or("");
                    ts > self.last_event_ts
                        || (ts == self.last_event_ts
                            && !self.seen_at_last_ts.iter().any(|m| m == msg))
                })
                .collect();
            fresh.sort_by_key(|e| e["ts_ms"].as_i64().unwrap_or(0));
            for e in fresh {
                let ts = e["ts_ms"].as_i64().unwrap_or(0);
                let msg = e["message"].as_str().unwrap_or("").to_owned();
                if ts > self.last_event_ts {
                    self.last_event_ts = ts;
                    self.seen_at_last_ts.clear();
                }
                self.seen_at_last_ts.push(msg.clone());
                let lvl = match e["severity"].as_str().unwrap_or("") {
                    "CRITICAL" => Level::Critical,
                    "WARN" => Level::Warn,
                    _ => continue,
                };
                let source = e["source"].as_str().unwrap_or("desk");
                // Kind = source + the instrument the message starts with, if any.
                let inst = msg
                    .split(':')
                    .next()
                    .filter(|p| p.ends_with("-SWAP") || p.ends_with("-USDT"));
                let kind = format!("{source}|{}", inst.unwrap_or(""));
                let entry = self.repeats.entry(kind).or_insert((i64::MIN / 2, 0));
                if lvl != Level::Critical && now_ms - entry.0 < REPEAT_WINDOW_MS {
                    entry.1 += 1;
                    continue;
                }
                let extra = if entry.1 > 0 {
                    format!(" (+{} similar since the last alert)", entry.1)
                } else {
                    String::new()
                };
                *entry = (now_ms, 0);
                out.push(alert(lvl, format!("[{source}] {msg}{extra}")));
            }
        }

        // Drawdown and daily loss bands (50% and 80% of the limit).
        let band = |used: f64| -> u8 {
            if used >= 0.8 {
                2
            } else if used >= 0.5 {
                1
            } else {
                0
            }
        };
        if self.max_dd_frac > 0.0 {
            let used = f(&acct, "drawdown_frac") / self.max_dd_frac;
            let b = band(used);
            if b > self.dd_band {
                out.push(alert(
                    if b == 2 { Level::Critical } else { Level::Warn },
                    format!(
                        "Drawdown {} = {:.0}% of the {:.1}% limit (the desk halts at 100%).",
                        usd(-f(&acct, "drawdown")),
                        used * 100.0,
                        self.max_dd_frac * 100.0
                    ),
                ));
            }
            self.dd_band = b;
        }
        if self.daily_loss_frac > 0.0 && self.capital > 0.0 {
            let used = (-f(&acct, "day_pnl")).max(0.0) / (self.daily_loss_frac * self.capital);
            let b = band(used);
            if b > self.loss_band {
                out.push(alert(
                    if b == 2 { Level::Critical } else { Level::Warn },
                    format!(
                        "Today's loss {} = {:.0}% of the daily limit {} (quotes are pulled at 100%).",
                        usd(f(&acct, "day_pnl")),
                        used * 100.0,
                        usd(self.daily_loss_frac * self.capital)
                    ),
                ));
            }
            self.loss_band = self.loss_band.max(b);
        }

        // Storage falling behind.
        let dropped = s["journal_dropped"].as_u64().unwrap_or(0);
        if dropped > self.journal_dropped {
            out.push(alert(
                Level::Warn,
                format!(
                    "Journal dropped {} records (disk too slow?). Trading continues; analysis will have gaps.",
                    dropped - self.journal_dropped
                ),
            ));
        }
        self.journal_dropped = dropped;

        self.last_snap = Some(snap.clone());
        out
    }

    /// One-message summary of a snapshot (daily summary and the stop message).
    pub fn summary(&self, s: &Value, title: &str) -> Alert {
        let a = &s["account"];
        let trips: Vec<&Value> = s["round_trips"]
            .as_array()
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let wins = trips.iter().filter(|t| f(t, "net") > 0.0).count();
        let mut pairs: Vec<(String, f64)> = s["pairs"]
            .as_array()
            .map(|p| {
                p.iter()
                    .filter(|x| x["hedge"] != json!(true))
                    .map(|x| {
                        (
                            x["inst"]
                                .as_str()
                                .unwrap_or("?")
                                .trim_end_matches("-USDT-SWAP")
                                .to_owned(),
                            f(x, "pnl_day"),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        pairs.sort_by(|x, y| y.1.total_cmp(&x.1));
        let fmt_pairs = |v: &[(String, f64)]| {
            if v.is_empty() {
                "none".to_owned()
            } else {
                v.iter()
                    .map(|(n, p)| format!("{n} {}", usd(*p)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        let best: Vec<_> = pairs
            .iter()
            .filter(|p| p.1 > 0.0)
            .take(3)
            .cloned()
            .collect();
        let worst: Vec<_> = pairs
            .iter()
            .rev()
            .filter(|p| p.1 < 0.0)
            .take(3)
            .cloned()
            .collect();
        let capital = f(a, "capital").max(1.0);
        alert(
            Level::Info,
            format!(
                "{title}\nNet P&L {} ({:+.3}% of capital)\nRealised {} · unrealised {} · fees {}\n\
                 Volume {} · fills {} · max drawdown {}\nRecent trades: {} ({} won)\n\
                 Best pairs: {}\nWorst pairs: {}\nDesk {} · quoting {}",
                usd(f(a, "day_pnl")),
                f(a, "day_pnl") / capital * 100.0,
                usd(f(a, "realized")),
                usd(f(a, "unrealized")),
                usd(f(a, "fees")),
                usd(f(a, "volume_usd")),
                f(a, "fills") as u64,
                usd(-f(a, "drawdown")),
                trips.len(),
                wins,
                fmt_pairs(&best),
                fmt_pairs(&worst),
                s["desk_state"].as_str().unwrap_or("?"),
                if s["quoting_on"] == json!(true) {
                    "on"
                } else {
                    "off"
                },
            ),
        )
    }
}

/// Bounded outbox: when full, the lowest-level oldest message is dropped.
struct Outbox {
    q: VecDeque<Alert>,
    dropped: u32,
}

impl Outbox {
    fn push(&mut self, a: Alert) {
        if self.q.len() >= QUEUE_MAX {
            let lowest = self.q.iter().map(|x| x.level).min().unwrap_or(Level::Info);
            if a.level < lowest {
                self.dropped += 1;
                return;
            }
            if let Some(i) = self.q.iter().position(|x| x.level == lowest) {
                self.q.remove(i);
                self.dropped += 1;
            }
        }
        self.q.push_back(a);
    }

    /// Pop as many queued alerts as fit in one Telegram message, most severe first.
    fn take_batch(&mut self) -> Option<(Level, String)> {
        if self.q.is_empty() {
            return None;
        }
        let mut items: Vec<Alert> = self.q.drain(..).collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.level));
        let level = items[0].level;
        let mut text = String::new();
        let mut rest = Vec::new();
        for a in items {
            // A message put back after a failed send is already formatted.
            let line = if [Level::Info, Level::Warn, Level::Critical]
                .iter()
                .any(|l| a.text.starts_with(l.icon()))
            {
                format!("{}\n", a.text)
            } else {
                format!("{} {}\n", a.level.icon(), a.text)
            };
            if text.is_empty() || text.len() + line.len() <= MAX_LEN {
                text.push_str(&line);
            } else {
                rest.push(a);
            }
        }
        if self.dropped > 0 {
            text.push_str(&format!(
                "({} lower-priority alerts dropped: queue full)\n",
                self.dropped
            ));
            self.dropped = 0;
        }
        self.q.extend(rest);
        if text.len() > MAX_LEN {
            let mut cut = MAX_LEN;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push('…');
        }
        Some((level, text))
    }
}

/// Sends one message. Returns `Err(retry_after)` on a retryable failure.
async fn send(
    http: &reqwest::Client,
    api_base: &str,
    creds: &Creds,
    text: &str,
) -> Result<(), (Duration, String)> {
    let url = format!("{api_base}/bot{}/sendMessage", creds.token);
    let body = json!({"chat_id": creds.chat_id, "text": text, "disable_web_page_preview": true});
    match tokio::time::timeout(Duration::from_secs(10), http.post(url).json(&body).send()).await {
        Err(_) => Err((Duration::from_secs(5), "timeout".into())),
        // Never print the request error with its URL: it contains the token.
        Ok(Err(e)) => Err((Duration::from_secs(5), e.without_url().to_string())),
        Ok(Ok(r)) if r.status().is_success() => Ok(()),
        Ok(Ok(r)) => {
            let st = r.status().as_u16();
            let j: Value = r.json().await.unwrap_or(Value::Null);
            let wait = j["parameters"]["retry_after"]
                .as_u64()
                .unwrap_or(if st == 429 { 30 } else { 10 });
            let desc = j["description"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>();
            Err((
                Duration::from_secs(wait.clamp(1, 300)),
                format!("HTTP {st} {desc}"),
            ))
        }
    }
}

/// Run until `shutdown` turns true: watch snapshots, queue alerts, send them. On shutdown a
/// final summary is sent (best effort, a few seconds at most).
pub async fn run(
    cfg: Arc<Config>,
    creds: Creds,
    label: String,
    api_base: String,
    mut snapshot: watch::Receiver<Arc<Value>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let http = match mm_exchange::http::client() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(error = %e, "telegram: no HTTP client; alerts disabled");
            return;
        }
    };
    let mut alerter = Alerter::new(&cfg, label);
    let mut outbox = Outbox {
        q: VecDeque::new(),
        dropped: 0,
    };
    let mut next_send = tokio::time::Instant::now();
    let mut failures = 0u32;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tracing::info!(chat = %creds.chat_id, "telegram alerts on");
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let snap = snapshot.borrow_and_update().clone();
                let now_ms = chrono::Utc::now().timestamp_millis();
                for a in alerter.observe(&snap, now_ms) {
                    outbox.push(a);
                }
                if tokio::time::Instant::now() >= next_send
                    && let Some((level, text)) = outbox.take_batch()
                {
                    let msg = format!("{}\n{text}", alerter.label());
                    match send(&http, &api_base, &creds, &msg).await {
                        Ok(()) => {
                            failures = 0;
                            next_send = tokio::time::Instant::now() + MIN_GAP;
                        }
                        Err((wait, why)) => {
                            failures += 1;
                            tracing::warn!(error = %why, failures, "telegram send failed; will retry");
                            // Put it back (as one alert) unless it keeps failing and is only info.
                            if level > Level::Info || failures < 5 {
                                outbox.q.push_front(Alert { level, text: text.trim_end().to_owned() });
                            }
                            let backoff = wait.max(Duration::from_secs(u64::from(failures.min(6)) * 5));
                            next_send = tokio::time::Instant::now() + backoff;
                        }
                    }
                }
            }
            r = shutdown.changed() => {
                if r.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    // Final message: anything still queued plus a closing summary.
    let snap = snapshot.borrow().clone();
    let now_ms = chrono::Utc::now().timestamp_millis();
    for a in alerter.observe(&snap, now_ms) {
        outbox.push(a);
    }
    outbox.push(alerter.summary(
        &snap,
        "Engine stopping (orders are being cancelled). Session so far:",
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while let Some((_, text)) = outbox.take_batch() {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let msg = format!("{}\n{text}", alerter.label());
        if let Err((_, why)) = send(&http, &api_base, &creds, &msg).await {
            tracing::warn!(error = %why, "telegram: final message not sent");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::path::Path;

    fn cfg() -> Config {
        Config::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
            Vec::new(),
        )
        .unwrap()
    }

    fn snap(state: &str, link: bool, events: Value, dd_frac: f64, day_pnl: f64) -> Arc<Value> {
        Arc::new(json!({
            "mode": "PAPER", "desk_state": state, "desk_reason": "test reason", "quoting_on": true,
            "latency": {"trading_link_up": link},
            "events": events, "journal_dropped": 0,
            "account": {"capital": 50000.0, "drawdown_frac": dd_frac, "drawdown": dd_frac * 50000.0,
                        "day_pnl": day_pnl, "realized": 1.0, "unrealized": 0.0, "fees": 0.1,
                        "volume_usd": 1000.0, "fills": 3},
            "pairs": [{"inst": "ETH-USDT-SWAP", "hedge": false, "pnl_day": 1.5}],
            "round_trips": [{"net": 1.0}, {"net": -0.5}],
        }))
    }

    fn ev(ts: i64, sev: &str, src: &str, msg: &str) -> Value {
        json!({"ts_ms": ts, "severity": sev, "source": src, "message": msg})
    }

    #[test]
    fn startup_ignores_old_events_then_reports_new_warnings_once() {
        let mut a = Alerter::new(&cfg(), "MM_hft paper");
        let t0 = 1_800_000_000_000;
        let old = json!([ev(t0 - 5000, "WARN", "risk", "old news")]);
        let out = a.observe(&snap("RUNNING", true, old.clone(), 0.0, 0.0), t0);
        assert_eq!(out.len(), 1);
        assert!(out[0].text.starts_with("Engine started"));
        // Same snapshot again: nothing.
        assert!(
            a.observe(&snap("RUNNING", true, old, 0.0, 0.0), t0 + 1000)
                .is_empty()
        );
        let evs = json!([
            ev(t0 + 1500, "INFO", "hedger", "routine"),
            ev(
                t0 + 2000,
                "WARN",
                "toxicity_auto_drop",
                "SOL-USDT-SWAP: pair switched off"
            ),
        ]);
        let out = a.observe(&snap("RUNNING", true, evs.clone(), 0.0, 0.0), t0 + 2500);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].level, Level::Warn);
        assert!(out[0].text.contains("SOL-USDT-SWAP"));
        assert!(
            a.observe(&snap("RUNNING", true, evs, 0.0, 0.0), t0 + 3000)
                .is_empty()
        );
    }

    #[test]
    fn repeats_are_collapsed_but_critical_always_goes_through() {
        let mut a = Alerter::new(&cfg(), "x");
        let t0 = 1_800_000_000_000;
        a.observe(&snap("RUNNING", true, json!([]), 0.0, 0.0), t0);
        let mut sent = 0;
        for i in 1..=5 {
            let e = json!([ev(
                t0 + i * 1000,
                "WARN",
                "stale_book",
                "ETH-USDT-SWAP: book stale"
            )]);
            sent += a
                .observe(&snap("RUNNING", true, e, 0.0, 0.0), t0 + i * 1000)
                .len();
        }
        assert_eq!(
            sent, 1,
            "five stale-book warnings within 10 min → one alert"
        );
        // After the window, the next one carries the suppressed count.
        let late = t0 + REPEAT_WINDOW_MS + 10_000;
        let out = a.observe(
            &snap(
                "RUNNING",
                true,
                json!([ev(late, "WARN", "stale_book", "ETH-USDT-SWAP: book stale")]),
                0.0,
                0.0,
            ),
            late,
        );
        assert_eq!(out.len(), 1);
        assert!(out[0].text.contains("+4 similar"), "{}", out[0].text);
        for i in 1..=3 {
            let e = json!([ev(late + i, "CRITICAL", "kill_switch", "desk halted")]);
            assert_eq!(
                a.observe(&snap("RUNNING", true, e, 0.0, 0.0), late + i)
                    .len(),
                1
            );
        }
    }

    #[test]
    fn halts_link_outages_and_loss_bands() {
        let c = cfg();
        let mut a = Alerter::new(&c, "x");
        let t0 = 1_800_000_000_000;
        a.observe(&snap("RUNNING", true, json!([]), 0.0, 0.0), t0);
        let out = a.observe(&snap("HALTED", true, json!([]), 0.0, 0.0), t0 + 1000);
        assert_eq!(out[0].level, Level::Critical);
        assert!(out[0].text.contains("RUNNING → HALTED: test reason"));
        // A 2 s reconnect is not reported; a 6 s outage is, once, then the restore.
        assert!(
            a.observe(&snap("HALTED", false, json!([]), 0.0, 0.0), t0 + 2000)
                .is_empty()
        );
        assert!(
            a.observe(&snap("HALTED", false, json!([]), 0.0, 0.0), t0 + 4000)
                .is_empty()
        );
        let down = a.observe(&snap("HALTED", false, json!([]), 0.0, 0.0), t0 + 8000);
        assert_eq!(down.len(), 1);
        assert!(down[0].text.contains("DOWN"));
        assert!(
            a.observe(&snap("HALTED", false, json!([]), 0.0, 0.0), t0 + 9000)
                .is_empty()
        );
        let up = a.observe(&snap("HALTED", true, json!([]), 0.0, 0.0), t0 + 10_000);
        assert!(up[0].text.contains("restored"));
        // Drawdown: 60% of the limit → warn; 85% → critical; no repeat at the same band.
        let dd = c.risk.max_drawdown_frac;
        let w = a.observe(&snap("HALTED", true, json!([]), dd * 0.6, 0.0), t0 + 11_000);
        assert_eq!(w[0].level, Level::Warn);
        let cr = a.observe(
            &snap("HALTED", true, json!([]), dd * 0.85, 0.0),
            t0 + 12_000,
        );
        assert_eq!(cr[0].level, Level::Critical);
        assert!(
            a.observe(&snap("HALTED", true, json!([]), dd * 0.9, 0.0), t0 + 13_000)
                .is_empty()
        );
        // Daily loss at 55% of the limit.
        let lim = c.risk.desk_daily_loss_frac * c.capital_usd;
        let l = a.observe(
            &snap("HALTED", true, json!([]), dd * 0.9, -0.55 * lim),
            t0 + 14_000,
        );
        assert_eq!(l.len(), 1);
        assert!(l[0].text.contains("daily limit"));
    }

    #[test]
    fn daily_summary_at_utc_midnight() {
        let mut a = Alerter::new(&cfg(), "x");
        let midnight = 1_800_057_600_000; // a multiple of 86_400_000
        assert_eq!(midnight % 86_400_000, 0);
        a.observe(
            &snap("RUNNING", true, json!([]), 0.0, 12.5),
            midnight - 5000,
        );
        let out = a.observe(&snap("RUNNING", true, json!([]), 0.0, 0.0), midnight + 1000);
        assert_eq!(out.len(), 1);
        assert!(out[0].text.starts_with("Daily summary"));
        assert!(out[0].text.contains("$12.50"));
        assert!(out[0].text.contains("2 (1 won)"));
    }

    #[test]
    fn outbox_drops_info_first_and_batches_most_severe_first() {
        let mut o = Outbox {
            q: VecDeque::new(),
            dropped: 0,
        };
        for i in 0..QUEUE_MAX {
            o.push(alert(
                Level::Info,
                format!("info {i}: a routine message that is long enough to fill up a batch"),
            ));
        }
        o.push(alert(Level::Critical, "halt"));
        assert_eq!(o.q.len(), QUEUE_MAX);
        assert_eq!(o.dropped, 1);
        let (lvl, text) = o.take_batch().unwrap();
        assert_eq!(lvl, Level::Critical);
        assert!(text.starts_with("🛑 halt"));
        assert!(text.len() <= MAX_LEN + 3);
        assert!(!o.q.is_empty(), "the rest waits for the next message");
    }

    #[test]
    fn token_is_redacted_in_debug_and_money_is_formatted() {
        let c = Creds {
            token: "123:SECRET".into(),
            chat_id: "42".into(),
        };
        assert!(!format!("{c:?}").contains("SECRET"));
        assert_eq!(usd(-1234567.891), "-$1,234,567.89");
        assert_eq!(usd(0.5), "$0.50");
    }

    /// End to end against a local fake Telegram: messages arrive, a 429 is retried.
    #[tokio::test]
    async fn sends_to_a_fake_telegram_and_retries_rate_limits() {
        use axum::{Json, Router, extract::State, routing::post};
        use std::sync::Mutex;
        type Got = Arc<Mutex<Vec<Value>>>;
        let got: Got = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let app = Router::new()
            .route(
                "/{bot}/sendMessage",
                post(
                    |State((g, n)): State<(Got, Arc<std::sync::atomic::AtomicU32>)>,
                     Json(b): Json<Value>| async move {
                        if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            return (
                                axum::http::StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({"ok": false, "parameters": {"retry_after": 1}})),
                            );
                        }
                        g.lock().unwrap().push(b);
                        (axum::http::StatusCode::OK, Json(json!({"ok": true})))
                    },
                ),
            )
            .with_state((got.clone(), calls.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (snap_tx, snap_rx) = watch::channel(snap("RUNNING", true, json!([]), 0.0, 0.0));
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Arc::new(cfg()),
            Creds {
                token: "1:T".into(),
                chat_id: "42".into(),
            },
            "MM_hft test".into(),
            format!("http://{addr}"),
            snap_rx,
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(3500)).await;
        snap_tx
            .send(snap("HALTED", true, json!([]), 0.0, 0.0))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        sd_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(8), task)
            .await
            .unwrap()
            .unwrap();
        let msgs: Vec<String> = got
            .lock()
            .unwrap()
            .iter()
            .map(|b| b["text"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            msgs.iter().any(|m| m.contains("Engine started")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("RUNNING → HALTED")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("Engine stopping")),
            "{msgs:?}"
        );
        let n = calls.load(std::sync::atomic::Ordering::SeqCst) as usize;
        assert_eq!(
            n,
            msgs.len() + 1,
            "exactly one rate-limited call, then retried: {n} calls, {msgs:?}"
        );
        assert!(
            got.lock()
                .unwrap()
                .iter()
                .all(|b| b["chat_id"] == json!("42"))
        );
    }
}
