//! Exchanges page: every outside connection the desk depends on, each with a plain-English
//! "Test" and, where a key is needed, "Test & save".
//!
//! Rules (guardrails):
//! * Keys live only in `.env`, never in the journal or the logs, and are never sent back to the
//!   browser (only a masked preview).
//! * A key is saved only after it passed its test with exactly those values; an OKX key with
//!   withdraw permission, without trade permission, or in long/short mode is refused.
//! * The running engine keeps the keys it started with; the page says when a restart is needed.

use mm_core::config::Config;
use mm_exchange::okx::auth::Credentials;
use mm_exchange::okx::rest_private::OkxPrivateRest;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Field {
    env: &'static str,
    label: &'static str,
    secret: bool,
}

struct Conn {
    id: &'static str,
    name: &'static str,
    group: &'static str,
    what: &'static str,
    fields: &'static [Field],
}

const OKX_FIELDS: &[Field] = &[
    Field {
        env: "OKX_API_KEY",
        label: "API key",
        secret: false,
    },
    Field {
        env: "OKX_SECRET_KEY",
        label: "Secret key",
        secret: true,
    },
    Field {
        env: "OKX_PASSPHRASE",
        label: "Passphrase",
        secret: true,
    },
    Field {
        env: "OKX_DEMO_MODE",
        label: "Demo key? (true / false)",
        secret: false,
    },
];
const TG_FIELDS: &[Field] = &[
    Field {
        env: "TELEGRAM_BOT_TOKEN",
        label: "Bot token",
        secret: true,
    },
    Field {
        env: "TELEGRAM_CHAT_ID",
        label: "Chat id",
        secret: false,
    },
];
const AI_FIELDS: &[Field] = &[Field {
    env: "ANTHROPIC_API_KEY",
    label: "API key",
    secret: true,
}];

const CONNS: &[Conn] = &[
    Conn {
        id: "okx_market",
        name: "OKX market data",
        group: "Trading venue",
        what: "Public prices and order books from OKX. Needed for every mode. No key.",
        fields: &[],
    },
    Conn {
        id: "okx_account",
        name: "OKX trading account",
        group: "Trading venue",
        what: "Your OKX API key. Must be Read + Trade only (never Withdraw), IP-whitelisted to \
               this server, account in one-way (net) position mode.",
        fields: OKX_FIELDS,
    },
    Conn {
        id: "binance",
        name: "Binance reference prices",
        group: "Reference price feeds",
        what: "Binance futures prices lead OKX by milliseconds; the desk leans its quotes on them. \
               Without a reference feed pairs quote at a quarter size and wider. No key.",
        fields: &[],
    },
    Conn {
        id: "bybit",
        name: "Bybit reference prices",
        group: "Reference price feeds",
        what: "Second reference feed, used when Binance is unavailable. No key.",
        fields: &[],
    },
    Conn {
        id: "telegram",
        name: "Telegram alerts",
        group: "Alerts",
        what: "Kill-switch, risk and daily summary messages to your phone. The test sends one message.",
        fields: TG_FIELDS,
    },
    Conn {
        id: "anthropic",
        name: "AI analyst (Anthropic)",
        group: "AI",
        what: "Post-trade analysis and health checks. Optional: the desk trades without it.",
        fields: AI_FIELDS,
    },
];

pub struct Connectivity {
    cfg: Arc<Config>,
    env_path: PathBuf,
    results: Mutex<BTreeMap<String, Value>>,
    /// Keys saved since the engine started (a restart is needed to use them).
    saved: Mutex<Vec<String>>,
    http: Option<reqwest::Client>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn mask(v: &str) -> String {
    let n = v.chars().count();
    if n <= 8 {
        "set".into()
    } else {
        let head: String = v.chars().take(4).collect();
        let tail: String = v.chars().skip(n - 4).collect();
        format!("{head}…{tail}")
    }
}

/// One line of a test: a check, its outcome and a plain-English value or fix.
fn chk(check: &str, ok: bool, value: impl Into<String>) -> Value {
    json!({"check": check, "ok": ok, "value": value.into()})
}

/// Plain-English reason for an HTTP status from an exchange.
fn http_hint(status: u16) -> &'static str {
    match status {
        451 | 403 => {
            "blocked from this server's country: run the engine in a region the exchange serves (e.g. Tokyo or Singapore)"
        }
        401 => "the key was refused",
        429 => "rate limited: wait a minute and test again",
        500..=599 => "the exchange is having problems: try again later",
        _ => "unexpected answer",
    }
}

impl Connectivity {
    pub fn new(cfg: Arc<Config>, env_path: PathBuf) -> Connectivity {
        let http = mm_exchange::http::client().ok();
        Connectivity {
            cfg,
            env_path,
            results: Mutex::new(BTreeMap::new()),
            saved: Mutex::new(Vec::new()),
            http,
        }
    }

    /// Current values: process environment overlaid with the `.env` file as it is now.
    fn env_values(&self) -> HashMap<String, String> {
        let mut m: HashMap<String, String> = HashMap::new();
        for c in CONNS {
            for f in c.fields {
                if let Ok(v) = std::env::var(f.env) {
                    m.insert(f.env.to_owned(), v);
                }
            }
        }
        if let Ok(it) = dotenvy::from_path_iter(&self.env_path) {
            for (k, v) in it.flatten() {
                m.insert(k, v);
            }
        }
        m
    }

    pub fn list(&self) -> Value {
        let env = self.env_values();
        let results = match self.results.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        let saved = match self.saved.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        let items: Vec<Value> = CONNS
            .iter()
            .map(|c| {
                let fields: Vec<Value> = c
                    .fields
                    .iter()
                    .map(|f| {
                        let v = env.get(f.env).filter(|v| !v.is_empty());
                        json!({
                            "env": f.env, "label": f.label, "secret": f.secret,
                            "set": v.is_some(),
                            // Never the value itself: a masked preview, or the demo flag.
                            "preview": v.map(|v| if f.env == "OKX_DEMO_MODE" { v.clone() } else { mask(v) }),
                        })
                    })
                    .collect();
                let configured = c.fields.is_empty()
                    || c.fields.iter().all(|f| env.get(f.env).is_some_and(|v| !v.is_empty()));
                json!({
                    "id": c.id, "name": c.name, "group": c.group, "what": c.what,
                    "needs_key": !c.fields.is_empty(), "configured": configured,
                    "fields": fields,
                    "restart_needed": saved.iter().any(|s| s == c.id),
                    "last_test": results.get(c.id),
                })
            })
            .collect();
        json!({
            "items": items,
            "env_file": self.env_path.display().to_string(),
            "note": "Keys are kept only in the .env file on this server and never shown again. \
                     A key is saved only after it passes its test. The running engine keeps the \
                     keys it started with: restart it after saving.",
        })
    }

    /// Test a connection with `given` values (from the form) or, if empty, the saved ones.
    pub async fn test(&self, id: &str, given: &HashMap<String, String>) -> Value {
        let Some(conn) = CONNS.iter().find(|c| c.id == id) else {
            return json!({"ok": false, "summary": format!("unknown connection {id}"), "details": []});
        };
        let mut vals = self.env_values();
        for (k, v) in given {
            if conn.fields.iter().any(|f| f.env == k) && !v.trim().is_empty() {
                vals.insert(k.clone(), v.trim().to_owned());
            }
        }
        let t0 = Instant::now();
        let (ok, summary, details) = match id {
            "okx_market" => self.t_okx_market().await,
            "okx_account" => self.t_okx_account(&vals).await,
            "binance" => {
                let u = format!(
                    "{}/fapi/v1/time",
                    self.cfg.venues.binance.rest_url.trim_end_matches('/')
                );
                self.t_public(&u, "Binance").await
            }
            "bybit" => {
                let u = format!(
                    "{}/v5/market/time",
                    self.cfg.venues.bybit.rest_url.trim_end_matches('/')
                );
                self.t_public(&u, "Bybit").await
            }
            "telegram" => self.t_telegram(&vals).await,
            "anthropic" => self.t_anthropic(&vals).await,
            _ => (false, "not testable".into(), vec![]),
        };
        let r = json!({
            "ok": ok, "summary": summary, "details": details,
            "ts_ms": now_ms(), "took_ms": t0.elapsed().as_millis() as u64,
        });
        match self.results.lock() {
            Ok(mut g) => {
                g.insert(id.to_owned(), r.clone());
            }
            Err(p) => {
                p.into_inner().insert(id.to_owned(), r.clone());
            }
        }
        tracing::info!(connection = id, ok, summary = %summary, "connectivity test");
        r
    }

    /// Test with the given values; write them to `.env` only if the test passed.
    pub async fn save(&self, id: &str, given: &HashMap<String, String>) -> Value {
        let Some(conn) = CONNS.iter().find(|c| c.id == id) else {
            return json!({"ok": false, "message": format!("unknown connection {id}")});
        };
        if conn.fields.is_empty() {
            return json!({"ok": false, "message": "this connection needs no key"});
        }
        // A field left empty keeps its saved value.
        let saved_vals = self.env_values();
        let mut to_write: Vec<(&str, String)> = Vec::new();
        for f in conn.fields {
            let v = given
                .get(f.env)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    saved_vals
                        .get(f.env)
                        .map(|v| v.trim())
                        .filter(|v| !v.is_empty())
                });
            match v {
                Some(v) => {
                    if let Err(e) = check_value(v) {
                        return json!({"ok": false, "message": format!("{}: {e}", f.label)});
                    }
                    to_write.push((f.env, v.to_owned()));
                }
                None => {
                    return json!({"ok": false, "message": format!("{} is empty and nothing is saved for it: fill it in", f.label)});
                }
            }
        }
        let r = self.test(id, given).await;
        if r["ok"] != json!(true) {
            return json!({
                "ok": false,
                "message": format!("not saved: the test failed ({})", r["summary"].as_str().unwrap_or("")),
                "test": r,
            });
        }
        match upsert_env(&self.env_path, &to_write) {
            Ok(()) => {
                match self.saved.lock() {
                    Ok(mut g) => g.push(id.to_owned()),
                    Err(p) => p.into_inner().push(id.to_owned()),
                }
                tracing::warn!(connection = id, file = %self.env_path.display(), "keys saved to .env (values not logged)");
                json!({
                    "ok": true,
                    "message": format!("tested and saved to {}. Restart the engine to use them.", self.env_path.display()),
                    "test": r,
                })
            }
            Err(e) => {
                json!({"ok": false, "message": format!("test passed but writing .env failed: {e}"), "test": r})
            }
        }
    }

    fn http(&self) -> Result<&reqwest::Client, String> {
        self.http
            .as_ref()
            .ok_or_else(|| "HTTP client unavailable".to_owned())
    }

    async fn t_public(&self, url: &str, name: &str) -> (bool, String, Vec<Value>) {
        let http = match self.http() {
            Ok(h) => h,
            Err(e) => return (false, e, vec![]),
        };
        let t0 = Instant::now();
        match http.get(url).send().await {
            Ok(r) if r.status().is_success() => {
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                (
                    true,
                    format!("{name} reachable ({ms:.0} ms)"),
                    vec![chk("REST reachable", true, format!("{ms:.0} ms"))],
                )
            }
            Ok(r) => {
                let st = r.status().as_u16();
                (
                    false,
                    format!("{name}: HTTP {st}: {}", http_hint(st)),
                    vec![chk(
                        "REST reachable",
                        false,
                        format!("HTTP {st}: {}", http_hint(st)),
                    )],
                )
            }
            Err(e) => (
                false,
                format!("{name} unreachable"),
                vec![chk("REST reachable", false, e.without_url().to_string())],
            ),
        }
    }

    async fn t_okx_market(&self) -> (bool, String, Vec<Value>) {
        let mut d = Vec::new();
        let mut ok = true;
        let http = match self.http() {
            Ok(h) => h,
            Err(e) => return (false, e, d),
        };
        let okx = mm_exchange::okx::OkxRest::new(http.clone(), &self.cfg.venues.okx.live.rest_url);
        match okx.server_time().await {
            Ok(c) => {
                let warn = c.offset_ms.abs() > self.cfg.risk.warn_clock_offset_ms as f64;
                d.push(chk(
                    "REST reachable",
                    true,
                    format!("{:.0} ms round trip", c.rtt_ms),
                ));
                d.push(chk(
                    "server clock vs OKX",
                    !warn,
                    if warn {
                        format!(
                            "{:+.0} ms: too far off; enable time sync (chrony) on this server",
                            c.offset_ms
                        )
                    } else {
                        format!("{:+.0} ms", c.offset_ms)
                    },
                ));
                ok &= !warn;
            }
            Err(e) => {
                ok = false;
                d.push(chk("REST reachable", false, e.to_string()));
            }
        }
        for (label, url) in [
            ("live price stream", &self.cfg.venues.okx.live.ws_public),
            ("order-entry stream", &self.cfg.venues.okx.live.ws_private),
        ] {
            match mm_exchange::ws::probe(url, Duration::from_secs(8)).await {
                Ok(t) => d.push(chk(
                    label,
                    true,
                    format!("connected in {} ms", t.as_millis()),
                )),
                Err(e) => {
                    ok = false;
                    d.push(chk(label, false, e));
                }
            }
        }
        let s = if ok {
            "OKX reachable".to_owned()
        } else {
            "OKX connection problem: see the failed check".to_owned()
        };
        (ok, s, d)
    }

    async fn t_okx_account(&self, v: &HashMap<String, String>) -> (bool, String, Vec<Value>) {
        let mut d = Vec::new();
        let get = |k: &str| v.get(k).cloned().filter(|s| !s.is_empty());
        let (Some(key), Some(secret), Some(pass)) = (
            get("OKX_API_KEY"),
            get("OKX_SECRET_KEY"),
            get("OKX_PASSPHRASE"),
        ) else {
            d.push(chk(
                "keys entered",
                false,
                "fill in API key, secret key and passphrase",
            ));
            return (false, "no OKX key".into(), d);
        };
        let demo_flag = match get("OKX_DEMO_MODE")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("true" | "1" | "yes") => true,
            Some("false" | "0" | "no") => false,
            _ => {
                d.push(chk(
                    "demo flag",
                    false,
                    "enter true (OKX demo trading key) or false (real-money key)",
                ));
                return (false, "demo flag missing".into(), d);
            }
        };
        let http = match self.http() {
            Ok(h) => h.clone(),
            Err(e) => return (false, e, d),
        };
        let rest_for = |demo: bool| {
            let ep = if demo {
                &self.cfg.venues.okx.demo
            } else {
                &self.cfg.venues.okx.live
            };
            OkxPrivateRest::new(
                http.clone(),
                &ep.rest_url,
                Arc::new(Credentials::new(
                    key.clone(),
                    secret.clone(),
                    pass.clone(),
                    demo,
                )),
                Arc::new(HashMap::new()),
            )
        };
        let rest = rest_for(demo_flag);
        let acct = match rest.account_config().await {
            Ok(a) => a,
            Err(e) => {
                // Which environment does this key belong to? (The classic 50101 confusion.)
                let other = rest_for(!demo_flag).account_config().await.is_ok();
                let env = |b: bool| if b { "DEMO" } else { "LIVE" };
                let hint = if other {
                    format!(
                        "this key belongs to OKX {} trading: set the demo flag to {}",
                        env(!demo_flag),
                        !demo_flag
                    )
                } else {
                    "OKX refused the key: check the three values, and that this server's IP is on the key's whitelist".into()
                };
                d.push(chk("OKX accepts the key", false, format!("{e}")));
                d.push(chk("what to do", false, hint.clone()));
                return (false, hint, d);
            }
        };
        d.push(chk(
            "OKX accepts the key",
            true,
            format!(
                "{} account{}",
                if demo_flag {
                    "DEMO"
                } else {
                    "LIVE (real money)"
                },
                if acct.label.is_empty() {
                    String::new()
                } else {
                    format!(", key '{}'", acct.label)
                }
            ),
        ));
        let perms: Vec<&str> = acct.perm.split(',').map(str::trim).collect();
        let withdraw = perms.iter().any(|p| p.eq_ignore_ascii_case("withdraw"));
        let trade = perms.iter().any(|p| p.eq_ignore_ascii_case("trade"));
        d.push(chk(
            "no withdraw permission",
            !withdraw,
            if withdraw { "REFUSED: this key can withdraw funds. Delete it on OKX and create one with Read + Trade only" } else { "correct" },
        ));
        d.push(chk(
            "trade permission",
            trade,
            if trade {
                "yes"
            } else {
                "missing: edit the key on OKX and tick Trade"
            },
        ));
        let net = acct.pos_mode == "net_mode";
        d.push(chk(
            "position mode",
            net,
            if net {
                "one-way (net)".to_owned()
            } else {
                format!(
                    "{}: switch to One-way mode in OKX → Trade settings",
                    acct.pos_mode
                )
            },
        ));
        let lvl_ok = matches!(acct.acct_lv.as_str(), "2" | "3" | "4");
        d.push(chk(
            "account mode allows perpetuals",
            lvl_ok,
            if lvl_ok {
                format!("level {}", acct.acct_lv)
            } else {
                "Spot mode: switch to Futures / Multi-currency margin in OKX settings".into()
            },
        ));
        let mut ok = !withdraw && trade && net && lvl_ok;
        match rest.balance().await {
            Ok(b) => {
                let low = b.equity_usd < self.cfg.capital_usd * 0.5;
                d.push(chk(
                    "balance",
                    true,
                    format!("equity ${:.2}, available ${:.2}{}", b.equity_usd, b.available_usd,
                        if low { format!(" (below half of capital_usd ${:.0}: lower capital_usd before trading)", self.cfg.capital_usd) } else { String::new() }),
                ));
            }
            Err(e) => {
                ok = false;
                d.push(chk("balance", false, e.to_string()));
            }
        }
        d.push(chk("IP whitelist", true, "OKX only accepts the key from whitelisted IPs; this test passing from this server means it is fine"));
        let s = if ok {
            format!("OKX {} key OK", if demo_flag { "demo" } else { "LIVE" })
        } else {
            "OKX key not usable: see the failed checks".into()
        };
        (ok, s, d)
    }

    async fn t_telegram(&self, v: &HashMap<String, String>) -> (bool, String, Vec<Value>) {
        let mut d = Vec::new();
        let (Some(tok), Some(chat)) = (v.get("TELEGRAM_BOT_TOKEN"), v.get("TELEGRAM_CHAT_ID"))
        else {
            d.push(chk("token and chat id", false, "fill in both"));
            return (false, "Telegram not set up".into(), d);
        };
        let http = match self.http() {
            Ok(h) => h,
            Err(e) => return (false, e, d),
        };
        let base = format!("https://api.telegram.org/bot{tok}");
        // Errors are printed without the URL: it contains the token.
        let me = http.get(format!("{base}/getMe")).send().await;
        let name = match me {
            Ok(r) if r.status().is_success() => {
                let j: Value = r.json().await.unwrap_or(Value::Null);
                j["result"]["username"].as_str().unwrap_or("?").to_owned()
            }
            Ok(r) => {
                d.push(chk(
                    "bot token",
                    false,
                    format!("HTTP {}: token refused", r.status().as_u16()),
                ));
                return (false, "bot token refused".into(), d);
            }
            Err(e) => {
                d.push(chk(
                    "Telegram reachable",
                    false,
                    e.without_url().to_string(),
                ));
                return (false, "Telegram unreachable".into(), d);
            }
        };
        d.push(chk("bot token", true, format!("bot @{name}")));
        let body =
            json!({"chat_id": chat, "text": "MM_hft: Telegram alerts connected (test message)."});
        match http
            .post(format!("{base}/sendMessage"))
            .json(&body)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                d.push(chk("test message sent", true, "check your Telegram"));
                (true, format!("Telegram OK (@{name})"), d)
            }
            Ok(r) => {
                d.push(chk(
                    "test message sent",
                    false,
                    format!(
                        "HTTP {}: wrong chat id, or open the bot in Telegram and press Start first",
                        r.status().as_u16()
                    ),
                ));
                (false, "message not delivered".into(), d)
            }
            Err(e) => {
                d.push(chk("test message sent", false, e.without_url().to_string()));
                (false, "message not delivered".into(), d)
            }
        }
    }

    async fn t_anthropic(&self, v: &HashMap<String, String>) -> (bool, String, Vec<Value>) {
        let mut d = Vec::new();
        let Some(key) = v.get("ANTHROPIC_API_KEY") else {
            d.push(chk(
                "API key",
                false,
                "fill in the key (starts with sk-ant-)",
            ));
            return (false, "no key".into(), d);
        };
        let http = match self.http() {
            Ok(h) => h,
            Err(e) => return (false, e, d),
        };
        // Listing models proves the key without spending tokens.
        let r = http
            .get("https://api.anthropic.com/v1/models")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await;
        match r {
            Ok(r) if r.status().is_success() => {
                let j: Value = r.json().await.unwrap_or(Value::Null);
                let n = j["data"].as_array().map_or(0, Vec::len);
                d.push(chk("key accepted", true, format!("{n} models available")));
                (true, "AI key OK".into(), d)
            }
            Ok(r) => {
                let st = r.status().as_u16();
                d.push(chk(
                    "key accepted",
                    false,
                    if st == 401 {
                        "key refused".to_owned()
                    } else {
                        format!("HTTP {st}: {}", http_hint(st))
                    },
                ));
                (false, "AI key not usable".into(), d)
            }
            Err(e) => {
                d.push(chk(
                    "Anthropic reachable",
                    false,
                    e.without_url().to_string(),
                ));
                (false, "Anthropic unreachable".into(), d)
            }
        }
    }
}

/// Values go into `.env` unquoted or single-quoted; anything that could break the file or
/// inject another variable is refused.
fn check_value(v: &str) -> Result<(), &'static str> {
    if v.len() > 512 {
        return Err("too long");
    }
    if v.chars()
        .any(|c| c.is_control() || c == '\'' || c == '"' || c == '\\' || c.is_whitespace())
    {
        return Err("contains spaces, quotes, backslashes or control characters");
    }
    Ok(())
}

/// Replace or append `KEY=value` lines, keep everything else, write atomically, mode 0600.
pub fn upsert_env(path: &Path, kv: &[(&str, String)]) -> std::io::Result<()> {
    let old = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let fmt = |v: &str| {
        if v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:/@+=".contains(c))
        {
            v.to_owned()
        } else {
            format!("'{v}'")
        }
    };
    let mut done = vec![false; kv.len()];
    let mut out = String::new();
    for line in old.lines() {
        let key = line
            .trim_start()
            .trim_start_matches("export ")
            .split('=')
            .next()
            .unwrap_or("")
            .trim();
        match kv.iter().position(|(k, _)| *k == key) {
            Some(i) => {
                if !done[i] {
                    out.push_str(&format!("{}={}\n", kv[i].0, fmt(&kv[i].1)));
                    done[i] = true;
                }
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for (i, (k, v)) in kv.iter().enumerate() {
        if !done[i] {
            out.push_str(&format!("{k}={}\n", fmt(v)));
        }
    }
    let tmp = path.with_extension("env.tmp");
    {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn env_upsert_keeps_other_lines_and_refuses_injection() {
        let dir = std::env::temp_dir().join(format!("mm-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".env");
        std::fs::write(&p, "# my notes\nOKX_API_KEY=old\nOTHER=1\n").unwrap();
        upsert_env(
            &p,
            &[
                ("OKX_API_KEY", "abc-123".into()),
                ("OKX_PASSPHRASE", "p#ss$1".into()),
            ],
        )
        .unwrap();
        let s = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            s,
            "# my notes\nOKX_API_KEY=abc-123\nOTHER=1\nOKX_PASSPHRASE='p#ss$1'\n"
        );
        let parsed: HashMap<String, String> =
            dotenvy::from_path_iter(&p).unwrap().flatten().collect();
        assert_eq!(parsed["OKX_PASSPHRASE"], "p#ss$1");
        assert!(check_value("a\nEVIL=1").is_err());
        assert!(check_value("a'b").is_err());
        assert!(check_value("ok-Value_1").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(mask("abcdefghijkl"), "abcd…ijkl");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
