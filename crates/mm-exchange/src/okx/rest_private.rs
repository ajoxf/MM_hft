//! OKX signed REST: account configuration and key permissions, balances, positions, open
//! orders, fee rates, cancel-all-after (dead man's switch) and batch cancels.
//!
//! This client is also what the kill switch uses: it shares nothing with the WebSocket
//! sessions (own `reqwest::Client`, own credentials copy), so it works when the engine task
//! or the sockets are wedged. Every request has the shared 10 s timeout (`crate::http`).
//!
//! Field names verified against https://www.okx.com/docs-v5/en/ on 2026-12-06; see
//! `docs/10_OKX_TRADING.md` for the list and for what remains unverified.

use super::auth::{Credentials, rest_timestamp_now};
use super::convert::{InstTable, inst_type, lookup, lots, opt_f64, parse_u64};
use super::errors::OkxCode;
use crate::error::ExchangeError;
use mm_core::{AccountState, ClOrdId, InstrumentId, InstrumentKind, Qty, Symbol};
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};

/// Orders per `cancel-batch-orders` request (OKX maximum).
pub const CANCEL_BATCH_MAX: usize = 20;
/// `orders-pending` page size (OKX maximum).
const PENDING_PAGE: usize = 100;
/// OKX caps pending orders at 4,000 per account; 60 pages × 100 bounds the loop with margin.
const PENDING_MAX_PAGES: usize = 60;

#[derive(Deserialize)]
struct Resp<T> {
    code: String,
    #[serde(default)]
    msg: String,
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}

/// `GET /api/v5/account/config` (subset).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountConfig {
    #[serde(default)]
    pub uid: String,
    /// 1 spot, 2 futures (single-currency margin), 3 multi-currency, 4 portfolio margin.
    #[serde(default)]
    pub acct_lv: String,
    /// `net_mode` or `long_short_mode`.
    #[serde(default)]
    pub pos_mode: String,
    /// Comma-separated: `read_only`, `trade`, `withdraw`.
    #[serde(default)]
    pub perm: String,
    #[serde(default)]
    pub label: String,
}

impl AccountConfig {
    fn perms(&self) -> impl Iterator<Item = &str> {
        self.perm
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
    }

    /// The engine must refuse to run with a key that can withdraw (guardrail), and a
    /// trading key must have `trade`.
    pub fn check_permissions(&self) -> Result<(), ExchangeError> {
        if self.perms().any(|p| p.eq_ignore_ascii_case("withdraw")) {
            return Err(ExchangeError::Refused(
                "the OKX API key has WITHDRAW permission; create a key with read + trade only"
                    .into(),
            ));
        }
        if !self.perms().any(|p| p.eq_ignore_ascii_case("trade")) {
            return Err(ExchangeError::Refused(format!(
                "the OKX API key lacks trade permission (perm = '{}')",
                self.perm
            )));
        }
        Ok(())
    }

    /// The engine reasons in signed net positions; long/short mode needs `posSide` on every
    /// order and is not supported.
    pub fn check_net_mode(&self) -> Result<(), ExchangeError> {
        if self.pos_mode != "net_mode" {
            return Err(ExchangeError::Refused(format!(
                "OKX position mode is '{}'; switch the account to net_mode",
                self.pos_mode
            )));
        }
        Ok(())
    }
}

/// Equity summary in USD.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Balance {
    pub equity_usd: f64,
    pub available_usd: f64,
}

/// `GET /api/v5/account/balance` item; the `account` WS channel pushes the same shape.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawBalance {
    #[serde(default)]
    total_eq: String,
    #[serde(default)]
    avail_eq: String,
    #[serde(default)]
    details: Vec<RawBalanceDetail>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawBalanceDetail {
    #[serde(default)]
    ccy: String,
    #[serde(default)]
    avail_eq: String,
    #[serde(default)]
    avail_bal: String,
}

/// USD-pegged currencies whose available equity counts 1:1 as available USD when the
/// account-level `availEq` is empty (single-currency margin / futures mode).
const USD_LIKE: [&str; 3] = ["USDT", "USDC", "USD"];

pub(crate) fn balance_from(raw: &RawBalance) -> Result<Balance, ExchangeError> {
    let p =
        |s: &str, f: &'static str| opt_f64(s, f).map_err(|e| ExchangeError::parse("balance", e));
    let equity_usd = p(&raw.total_eq, "totalEq")?.unwrap_or(0.0);
    let available_usd = match p(&raw.avail_eq, "availEq")? {
        Some(v) => v,
        None => {
            let mut sum = 0.0;
            for d in raw
                .details
                .iter()
                .filter(|d| USD_LIKE.contains(&d.ccy.as_str()))
            {
                let v = match p(&d.avail_eq, "details.availEq")? {
                    Some(v) => v,
                    None => p(&d.avail_bal, "details.availBal")?.unwrap_or(0.0),
                };
                sum += v;
            }
            sum
        }
    };
    Ok(Balance {
        equity_usd,
        available_usd,
    })
}

/// Positions item (REST and the `positions` WS channel).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawPosition {
    pub(crate) inst_id: String,
    #[serde(default)]
    pub(crate) pos: String,
    #[serde(default)]
    pub(crate) pos_side: String,
}

/// Positions split into instruments we know and instruments we do not (the latter must be
/// surfaced: an unknown position is unmanaged risk).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Positions {
    /// Signed lots (positive = long).
    pub known: Vec<(InstrumentId, Qty)>,
    /// (instId, raw signed size) for instruments missing from our table.
    pub unknown: Vec<(String, String)>,
}

pub(crate) fn positions_from(
    insts: &InstTable,
    raw: &[RawPosition],
) -> Result<Positions, ExchangeError> {
    let mut acc: HashMap<InstrumentId, Qty> = HashMap::new();
    let mut out = Positions::default();
    for p in raw {
        let Ok(inst) = lookup(insts, &p.inst_id) else {
            if !p.pos.is_empty() && p.pos != "0" {
                out.unknown.push((p.inst_id.clone(), p.pos.clone()));
            }
            continue;
        };
        let q = lots(inst, &p.pos, "pos").map_err(|e| ExchangeError::parse("positions", e))?;
        // Net mode: pos is signed. Long/short mode: pos positive, side from posSide.
        let signed = match p.pos_side.as_str() {
            "short" => Qty(-q.0.abs()),
            "long" => Qty(q.0.abs()),
            _ => q,
        };
        *acc.entry(inst.id).or_default() += signed;
    }
    out.known = acc.into_iter().filter(|(_, q)| !q.is_zero()).collect();
    out.known.sort_by_key(|(i, _)| *i);
    Ok(out)
}

/// One open order on the venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOrder {
    pub inst_id: String,
    /// `None` when the instrument is not in our table.
    pub inst: Option<InstrumentId>,
    pub ord_id: u64,
    /// `None` for orders placed without a (valid) clOrdId, e.g. by hand on the website.
    pub cl_ord_id: Option<ClOrdId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPending {
    inst_id: String,
    ord_id: String,
    #[serde(default)]
    cl_ord_id: String,
}

fn pending_from(insts: &InstTable, raw: &[RawPending]) -> Result<Vec<PendingOrder>, ExchangeError> {
    raw.iter()
        .map(|r| {
            Ok(PendingOrder {
                inst_id: r.inst_id.clone(),
                inst: lookup(insts, &r.inst_id).ok().map(|i| i.id),
                ord_id: parse_u64(&r.ord_id, "ordId")
                    .map_err(|e| ExchangeError::parse("orders-pending", e))?,
                cl_ord_id: if r.cl_ord_id.is_empty() {
                    None
                } else {
                    ClOrdId::parse(&r.cl_ord_id).ok()
                },
            })
        })
        .collect()
}

/// Account fee rates in bps, **positive = we pay** (OKX reports negative = charged).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FeeRates {
    pub level: String,
    /// (groupId, maker bps, taker bps).
    pub groups: Vec<(u32, f64, f64)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFee {
    #[serde(default)]
    level: String,
    #[serde(default)]
    fee_group: Vec<RawFeeGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFeeGroup {
    group_id: String,
    maker: String,
    taker: String,
}

fn fees_from(raw: &[RawFee]) -> Result<FeeRates, ExchangeError> {
    let r = raw
        .first()
        .ok_or_else(|| ExchangeError::parse("trade-fee", "empty data"))?;
    let mut groups = Vec::with_capacity(r.fee_group.len());
    for g in &r.fee_group {
        let bps = |s: &str, f| -> Result<f64, ExchangeError> {
            Ok(-opt_f64(s, f)
                .map_err(|e| ExchangeError::parse("trade-fee", e))?
                .unwrap_or(0.0)
                * 1e4)
        };
        let gid = g
            .group_id
            .parse::<u32>()
            .map_err(|e| ExchangeError::parse("trade-fee groupId", e))?;
        groups.push((gid, bps(&g.maker, "maker")?, bps(&g.taker, "taker")?));
    }
    Ok(FeeRates {
        level: r.level.clone(),
        groups,
    })
}

/// Per-item result of a batch cancel (sCode 0 = accepted for cancellation, not yet done).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CancelReport {
    pub requested: usize,
    pub accepted: usize,
    /// (clOrdId or ordId, sCode, sMsg) for items OKX refused.
    pub refused: Vec<(String, String, String)>,
    /// Whole requests that failed (HTTP/API errors), as text.
    pub errors: Vec<String>,
}

impl CancelReport {
    fn merge(&mut self, o: CancelReport) {
        self.requested += o.requested;
        self.accepted += o.accepted;
        self.refused.extend(o.refused);
        self.errors.extend(o.errors);
    }

    /// Everything we asked for was accepted (or was already gone: 51400/51401/51402/51410).
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
            && self
                .refused
                .iter()
                .all(|(_, c, _)| matches!(c.as_str(), "51400" | "51401" | "51402" | "51410"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCancelItem {
    #[serde(default)]
    ord_id: String,
    #[serde(default)]
    cl_ord_id: String,
    #[serde(default)]
    s_code: String,
    #[serde(default)]
    s_msg: String,
}

/// What to cancel: by client id when we have one, else by exchange id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelTarget {
    ClOrd { inst_id: String, cl_ord_id: ClOrdId },
    Ord { inst_id: String, ord_id: u64 },
}

impl CancelTarget {
    fn to_json(&self) -> serde_json::Value {
        match self {
            CancelTarget::ClOrd { inst_id, cl_ord_id } => {
                serde_json::json!({"instId": inst_id, "clOrdId": cl_ord_id.as_str()})
            }
            CancelTarget::Ord { inst_id, ord_id } => {
                serde_json::json!({"instId": inst_id, "ordId": ord_id.to_string()})
            }
        }
    }
}

impl From<&PendingOrder> for CancelTarget {
    fn from(p: &PendingOrder) -> CancelTarget {
        // ordId always identifies the order; clOrdId is only unique among pending orders.
        CancelTarget::Ord {
            inst_id: p.inst_id.clone(),
            ord_id: p.ord_id,
        }
    }
}

/// Request body for one cancel-batch chunk (≤ 20).
pub fn cancel_batch_body(chunk: &[CancelTarget]) -> String {
    serde_json::Value::Array(chunk.iter().map(CancelTarget::to_json).collect()).to_string()
}

fn cancel_report_from(
    code: &str,
    msg: &str,
    items: &[RawCancelItem],
    requested: usize,
) -> CancelReport {
    let mut r = CancelReport {
        requested,
        ..CancelReport::default()
    };
    for it in items {
        if it.s_code == "0" {
            r.accepted += 1;
        } else {
            let id = if it.cl_ord_id.is_empty() {
                it.ord_id.clone()
            } else {
                it.cl_ord_id.clone()
            };
            r.refused.push((id, it.s_code.clone(), it.s_msg.clone()));
        }
    }
    if items.is_empty() && code != "0" {
        r.errors.push(format!(
            "cancel-batch-orders code {code}: {msg} ({})",
            OkxCode::from_code(code)
        ));
    }
    r
}

/// Build a URL query string (`a=1&b=2`). Values here are instIds, types and numbers; anything
/// outside `[A-Za-z0-9-_.,]` is percent-encoded so the signed path equals the sent path.
fn query_string(q: &[(&str, &str)]) -> String {
    let mut s = String::new();
    for (i, (k, v)) in q.iter().enumerate() {
        if i > 0 {
            s.push('&');
        }
        s.push_str(k);
        s.push('=');
        for b in v.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b',') {
                s.push(b as char);
            } else {
                s.push_str(&format!("%{b:02X}"));
            }
        }
    }
    s
}

/// Signed OKX REST client.
#[derive(Clone)]
pub struct OkxPrivateRest {
    http: reqwest::Client,
    base: String,
    creds: Arc<Credentials>,
    insts: InstTable,
}

impl std::fmt::Debug for OkxPrivateRest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OkxPrivateRest")
            .field("base", &self.base)
            .field("creds", &self.creds)
            .field("instruments", &self.insts.len())
            .finish()
    }
}

impl OkxPrivateRest {
    pub fn new(
        http: reqwest::Client,
        base_url: &str,
        creds: Arc<Credentials>,
        insts: InstTable,
    ) -> OkxPrivateRest {
        OkxPrivateRest {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
            creds,
            insts,
        }
    }

    pub fn instruments(&self) -> &InstTable {
        &self.insts
    }

    pub fn is_demo(&self) -> bool {
        self.creds.is_demo()
    }

    /// One request. `signed = false` still sends `x-simulated-trading: 1` in demo (public
    /// endpoints answer with demo data, e.g. demo instIdCodes).
    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<String>,
        signed: bool,
    ) -> Result<Resp<T>, ExchangeError> {
        let qs = query_string(query);
        let request_path = if qs.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{qs}")
        };
        let url = format!("{}{}", self.base, request_path);
        let body = body.unwrap_or_default();
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Content-Type", "application/json");
        if signed {
            let ts = rest_timestamp_now();
            for (k, v) in self
                .creds
                .rest_headers(&ts, method.as_str(), &request_path, &body)?
            {
                req = req.header(k, v);
            }
        } else if self.creds.is_demo() {
            req = req.header("x-simulated-trading", "1");
        }
        if method == Method::POST {
            req = req.body(body);
        }
        let resp = req.send().await.map_err(|source| ExchangeError::Http {
            url: url.clone(),
            source,
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|source| ExchangeError::Http {
            url: url.clone(),
            source,
        })?;
        if !status.is_success() {
            let mut body = text;
            body.truncate(500);
            return Err(ExchangeError::Status {
                url,
                status: status.as_u16(),
                body,
            });
        }
        serde_json::from_str::<Resp<T>>(&text).map_err(|e| ExchangeError::parse(path, e))
    }

    /// Call and require `code == "0"`.
    async fn ok<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<Vec<T>, ExchangeError> {
        let r = self.call::<T>(method, path, query, body, true).await?;
        if r.code != "0" {
            return Err(ExchangeError::Api {
                venue: "okx",
                msg: format!("{} ({})", r.msg, OkxCode::from_code(&r.code)),
                code: r.code,
            });
        }
        Ok(r.data)
    }

    /// `GET /api/v5/account/config`.
    pub async fn account_config(&self) -> Result<AccountConfig, ExchangeError> {
        self.ok::<AccountConfig>(Method::GET, "/api/v5/account/config", &[], None)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ExchangeError::parse("account/config", "empty data"))
    }

    /// Fetch the account config and refuse withdraw-enabled keys, keys without trade, and
    /// long/short position mode.
    pub async fn check_permissions(&self) -> Result<AccountConfig, ExchangeError> {
        let cfg = self.account_config().await?;
        cfg.check_permissions()?;
        cfg.check_net_mode()?;
        info!(acct_lv = %cfg.acct_lv, pos_mode = %cfg.pos_mode, perm = %cfg.perm,
            demo = self.is_demo(), "OKX API key checked: no withdraw permission");
        Ok(cfg)
    }

    /// `GET /api/v5/account/balance`.
    pub async fn balance(&self) -> Result<Balance, ExchangeError> {
        let d = self
            .ok::<RawBalance>(Method::GET, "/api/v5/account/balance", &[], None)
            .await?;
        let raw = d
            .first()
            .ok_or_else(|| ExchangeError::parse("account/balance", "empty data"))?;
        balance_from(raw)
    }

    /// `GET /api/v5/account/positions?instType=…`, as signed lots.
    pub async fn positions(&self, kind: InstrumentKind) -> Result<Positions, ExchangeError> {
        let d = self
            .ok::<RawPosition>(
                Method::GET,
                "/api/v5/account/positions",
                &[("instType", inst_type(kind))],
                None,
            )
            .await?;
        let p = positions_from(&self.insts, &d)?;
        for (id, pos) in &p.unknown {
            warn!(inst_id = %id, pos = %pos, "OKX position on an instrument not in our table");
        }
        Ok(p)
    }

    /// `GET /api/v5/trade/orders-pending?instType=…`, all pages (`after` = last ordId).
    pub async fn pending_orders(
        &self,
        kind: InstrumentKind,
    ) -> Result<Vec<PendingOrder>, ExchangeError> {
        let mut out = Vec::new();
        let mut after = String::new();
        let limit = PENDING_PAGE.to_string();
        for _ in 0..PENDING_MAX_PAGES {
            let mut q = vec![("instType", inst_type(kind)), ("limit", limit.as_str())];
            if !after.is_empty() {
                q.push(("after", after.as_str()));
            }
            let page = self
                .ok::<RawPending>(Method::GET, "/api/v5/trade/orders-pending", &q, None)
                .await?;
            let n = page.len();
            let conv = pending_from(&self.insts, &page)?;
            if let Some(last) = conv.last() {
                after = last.ord_id.to_string();
            }
            out.extend(conv);
            if n < PENDING_PAGE {
                return Ok(out);
            }
        }
        warn!(
            count = out.len(),
            "orders-pending pagination hit the page cap"
        );
        Ok(out)
    }

    /// Open orders with our client ids, for reconciliation.
    pub async fn open_orders(
        &self,
        kind: InstrumentKind,
    ) -> Result<Vec<(InstrumentId, ClOrdId)>, ExchangeError> {
        Ok(self
            .pending_orders(kind)
            .await?
            .into_iter()
            .filter_map(|p| Some((p.inst?, p.cl_ord_id?)))
            .collect())
    }

    /// `GET /api/v5/account/trade-fee`. `inst_family` for SWAP (e.g. `BTC-USDT`), `inst_id`
    /// for SPOT; pass neither for the account default.
    pub async fn trade_fee(
        &self,
        kind: InstrumentKind,
        inst_family: Option<&str>,
        inst_id: Option<&str>,
    ) -> Result<FeeRates, ExchangeError> {
        let mut q = vec![("instType", inst_type(kind))];
        if let Some(f) = inst_family {
            q.push(("instFamily", f));
        }
        if let Some(i) = inst_id {
            q.push(("instId", i));
        }
        let d = self
            .ok::<RawFee>(Method::GET, "/api/v5/account/trade-fee", &q, None)
            .await?;
        fees_from(&d)
    }

    /// `POST /api/v5/trade/cancel-all-after`. `timeout_secs` must be 0 (disable) or 10–120.
    /// Returns OKX's `triggerTime` (Unix seconds; 0 = disabled).
    pub async fn cancel_all_after(&self, timeout_secs: u32) -> Result<i64, ExchangeError> {
        if timeout_secs != 0 && !(10..=120).contains(&timeout_secs) {
            return Err(ExchangeError::Config(format!(
                "cancel-all-after timeout must be 0 or 10..=120 s, got {timeout_secs}"
            )));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct R {
            #[serde(default)]
            trigger_time: String,
        }
        let body = serde_json::json!({"timeOut": timeout_secs.to_string()}).to_string();
        let d = self
            .ok::<R>(
                Method::POST,
                "/api/v5/trade/cancel-all-after",
                &[],
                Some(body),
            )
            .await?;
        let t = d.first().map(|r| r.trigger_time.as_str()).unwrap_or("0");
        if t.is_empty() {
            return Ok(0);
        }
        t.parse::<i64>()
            .map_err(|e| ExchangeError::parse("cancel-all-after triggerTime", e))
    }

    /// `POST /api/v5/trade/cancel-batch-orders`, chunked by 20. Never stops early: a failed
    /// chunk is recorded and the next one is still sent.
    pub async fn cancel_targets(&self, targets: &[CancelTarget]) -> CancelReport {
        let mut report = CancelReport::default();
        for chunk in targets.chunks(CANCEL_BATCH_MAX) {
            let body = cancel_batch_body(chunk);
            match self
                .call::<RawCancelItem>(
                    Method::POST,
                    "/api/v5/trade/cancel-batch-orders",
                    &[],
                    Some(body),
                    true,
                )
                .await
            {
                Ok(r) => report.merge(cancel_report_from(&r.code, &r.msg, &r.data, chunk.len())),
                Err(e) => report.merge(CancelReport {
                    requested: chunk.len(),
                    errors: vec![e.to_string()],
                    ..CancelReport::default()
                }),
            }
        }
        report
    }

    /// Cancel by client id. Instruments missing from the table are reported, not sent.
    pub async fn cancel_batch(&self, orders: &[(InstrumentId, ClOrdId)]) -> CancelReport {
        let targets: Vec<CancelTarget> = orders
            .iter()
            .map(|(inst, id)| CancelTarget::ClOrd {
                inst_id: inst.symbol.as_str().to_owned(),
                cl_ord_id: *id,
            })
            .collect();
        self.cancel_targets(&targets).await
    }

    /// Cancel every open order on one instrument (open orders from REST, then batch cancel).
    pub async fn cancel_all_for(&self, inst: InstrumentId) -> Result<CancelReport, ExchangeError> {
        let kind = self
            .insts
            .get(&inst.symbol)
            .map(|i| i.kind)
            .ok_or_else(|| ExchangeError::Config(format!("{inst} not in instrument table")))?;
        let targets: Vec<CancelTarget> = self
            .pending_orders(kind)
            .await?
            .iter()
            .filter(|p| p.inst_id == inst.symbol.as_str())
            .map(CancelTarget::from)
            .collect();
        Ok(self.cancel_targets(&targets).await)
    }

    /// Cancel every open order of the given kinds on the account, including orders on
    /// instruments we do not know and orders without a client id.
    pub async fn cancel_all(&self, kinds: &[InstrumentKind]) -> CancelReport {
        let mut report = CancelReport::default();
        for &k in kinds {
            match self.pending_orders(k).await {
                Ok(p) => {
                    let t: Vec<CancelTarget> = p.iter().map(CancelTarget::from).collect();
                    report.merge(self.cancel_targets(&t).await);
                }
                Err(e) => report
                    .errors
                    .push(format!("orders-pending {}: {e}", inst_type(k))),
            }
        }
        report
    }

    /// Reconciliation snapshot: open orders (with our ids), positions and equity.
    pub async fn account_state(
        &self,
        kinds: &[InstrumentKind],
    ) -> Result<AccountState, ExchangeError> {
        let mut st = AccountState::default();
        for &k in kinds {
            st.open_orders.extend(self.open_orders(k).await?);
            if k == InstrumentKind::Swap {
                st.positions.extend(self.positions(k).await?.known);
            }
        }
        let b = self.balance().await?;
        st.equity_usd = b.equity_usd;
        st.available_usd = b.available_usd;
        Ok(st)
    }

    /// instId → `instIdCode` from `GET /api/v5/public/instruments` (the WS order ops take
    /// `instIdCode`; codes differ between live and demo, hence the demo header).
    pub async fn inst_id_codes(
        &self,
        kind: InstrumentKind,
    ) -> Result<HashMap<Symbol, i64>, ExchangeError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct R {
            inst_id: String,
            #[serde(default)]
            inst_id_code: Option<serde_json::Value>,
        }
        let r = self
            .call::<R>(
                Method::GET,
                "/api/v5/public/instruments",
                &[("instType", inst_type(kind))],
                None,
                false,
            )
            .await?;
        if r.code != "0" {
            return Err(ExchangeError::Api {
                venue: "okx",
                msg: r.msg,
                code: r.code,
            });
        }
        Ok(codes_from(
            r.data
                .iter()
                .map(|x| (x.inst_id.as_str(), x.inst_id_code.as_ref())),
        ))
    }
}

/// Accept `instIdCode` as a JSON integer or numeric string; skip null/absent.
fn codes_from<'a>(
    it: impl Iterator<Item = (&'a str, Option<&'a serde_json::Value>)>,
) -> HashMap<Symbol, i64> {
    let mut m = HashMap::new();
    for (id, code) in it {
        let n = match code {
            Some(serde_json::Value::Number(n)) => n.as_i64(),
            Some(serde_json::Value::String(s)) => s.parse::<i64>().ok(),
            _ => None,
        };
        if let (Some(n), Ok(sym)) = (n, Symbol::new(id)) {
            m.insert(sym, n);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::convert::tests::table;

    fn parse<T: DeserializeOwned>(s: &str) -> Resp<T> {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn permissions() {
        let r: Resp<AccountConfig> = parse(
            r#"{"code":"0","msg":"","data":[{"acctLv":"2","autoLoan":false,"label":"mm",
            "perm":"read_only,withdraw,trade","posMode":"net_mode","uid":"44705892343619584"}]}"#,
        );
        let cfg = &r.data[0];
        assert!(matches!(
            cfg.check_permissions(),
            Err(ExchangeError::Refused(_))
        ));
        assert!(cfg.check_net_mode().is_ok());
        let ok = AccountConfig {
            perm: "read_only,trade".into(),
            pos_mode: "long_short_mode".into(),
            ..cfg.clone()
        };
        assert!(ok.check_permissions().is_ok());
        assert!(ok.check_net_mode().is_err());
        let ro = AccountConfig {
            perm: "read_only".into(),
            ..ok
        };
        assert!(ro.check_permissions().is_err());
    }

    #[test]
    fn balance_parsing() {
        // Multi-currency style: account-level availEq present.
        let r: Resp<RawBalance> = parse(
            r#"{"code":"0","data":[{"adjEq":"55415.6","availEq":"55415.62","totalEq":"55837.43",
            "details":[{"ccy":"USDT","availBal":"4834.3","availEq":"4834.31","eq":"4992.8"}]}],"msg":""}"#,
        );
        let b = balance_from(&r.data[0]).unwrap();
        assert_eq!(b.equity_usd, 55837.43);
        assert_eq!(b.available_usd, 55415.62);
        // Futures mode: availEq empty at account level → USD-like details.
        let r: Resp<RawBalance> = parse(
            r#"{"code":"0","data":[{"availEq":"","totalEq":"1000.5","details":[
            {"ccy":"USDT","availBal":"700","availEq":"650"},{"ccy":"BTC","availEq":"0.1"},
            {"ccy":"USDC","availBal":"50","availEq":""}]}],"msg":""}"#,
        );
        let b = balance_from(&r.data[0]).unwrap();
        assert_eq!((b.equity_usd, b.available_usd), (1000.5, 700.0));
    }

    #[test]
    fn positions_to_lots() {
        let t = table();
        let r: Resp<RawPosition> = parse(
            r#"{"code":"0","msg":"","data":[
            {"instId":"BTC-USDT-SWAP","instType":"SWAP","pos":"-0.37","posSide":"net","mgnMode":"cross"},
            {"instId":"ARB-USDT-SWAP","instType":"SWAP","pos":"5","posSide":"short"},
            {"instId":"ARB-USDT-SWAP","instType":"SWAP","pos":"2","posSide":"long"},
            {"instId":"DOGE-USDT-SWAP","instType":"SWAP","pos":"12","posSide":"net"},
            {"instId":"ETH-USDT-SWAP","instType":"SWAP","pos":"0","posSide":"net"}]}"#,
        );
        let p = positions_from(&t, &r.data).unwrap();
        let arb = t[&Symbol::new("ARB-USDT-SWAP").unwrap()].id;
        let btc = t[&Symbol::new("BTC-USDT-SWAP").unwrap()].id;
        assert!(p.known.contains(&(btc, Qty(-37))));
        assert!(p.known.contains(&(arb, Qty(-3))));
        assert_eq!(
            p.unknown,
            vec![("DOGE-USDT-SWAP".to_owned(), "12".to_owned())]
        );
        // Off-grid size is an error, never rounded.
        let bad: Resp<RawPosition> =
            parse(r#"{"code":"0","data":[{"instId":"BTC-USDT-SWAP","pos":"0.375"}]}"#);
        assert!(positions_from(&t, &bad.data).is_err());
    }

    #[test]
    fn pending_and_cancel_bodies() {
        let t = table();
        let r: Resp<RawPending> = parse(
            r#"{"code":"0","msg":"","data":[
            {"instId":"BTC-USDT-SWAP","ordId":"590908157585625111","clOrdId":"mm0100a0000000000001","sz":"0.01"},
            {"instId":"BTC-USDT-SWAP","ordId":"590908157585625112","clOrdId":""},
            {"instId":"XYZ-USDT-SWAP","ordId":"7","clOrdId":"abc"}]}"#,
        );
        let p = pending_from(&t, &r.data).unwrap();
        assert_eq!(p.len(), 3);
        assert!(p[0].inst.is_some() && p[0].cl_ord_id.is_some());
        assert!(p[1].cl_ord_id.is_none());
        assert!(p[2].inst.is_none());
        let targets: Vec<CancelTarget> = p.iter().map(CancelTarget::from).collect();
        let body: serde_json::Value = serde_json::from_str(&cancel_batch_body(&targets)).unwrap();
        assert_eq!(body[0]["instId"], "BTC-USDT-SWAP");
        assert_eq!(body[0]["ordId"], "590908157585625111");
        assert_eq!(body[2]["instId"], "XYZ-USDT-SWAP");
        let by_cl = cancel_batch_body(&[CancelTarget::ClOrd {
            inst_id: "ARB-USDT-SWAP".into(),
            cl_ord_id: ClOrdId::parse("abc1").unwrap(),
        }]);
        assert_eq!(by_cl, r#"[{"clOrdId":"abc1","instId":"ARB-USDT-SWAP"}]"#);
    }

    #[test]
    fn cancel_report_partial() {
        let r: Resp<RawCancelItem> = parse(
            r#"{"code":"2","msg":"","data":[
            {"clOrdId":"a1","ordId":"1","sCode":"0","sMsg":""},
            {"clOrdId":"","ordId":"2","sCode":"51400","sMsg":"Order cancellation failed as the order has been filled, canceled or does not exist."}]}"#,
        );
        let rep = cancel_report_from(&r.code, &r.msg, &r.data, 2);
        assert_eq!((rep.requested, rep.accepted), (2, 1));
        assert_eq!(rep.refused[0].0, "2");
        assert!(rep.is_clean());
        let bad = cancel_report_from("50011", "Too Many Requests", &[], 5);
        assert!(!bad.is_clean() && bad.errors.len() == 1);
    }

    #[test]
    fn fees_sign_convention() {
        let r: Resp<RawFee> = parse(
            r#"{"code":"0","data":[{"category":"1","feeGroup":[{"rpiMaker":"","groupId":"1","maker":"-0.00008","taker":"-0.00027"},
            {"groupId":"2","maker":"0.00001","taker":"-0.0003"}],"instType":"SWAP","level":"Lv4","maker":"","taker":""}],"msg":""}"#,
        );
        let f = fees_from(&r.data).unwrap();
        assert_eq!(f.level, "Lv4");
        let (g, m, t) = f.groups[0];
        assert_eq!(g, 1);
        assert!((m - 0.8).abs() < 1e-9 && (t - 2.7).abs() < 1e-9);
        // Positive OKX rate = rebate = negative cost.
        assert!((f.groups[1].1 + 0.1).abs() < 1e-9);
    }

    #[test]
    fn query_and_codes() {
        assert_eq!(
            query_string(&[("instType", "SWAP"), ("after", "123"), ("x", "a b/c")]),
            "instType=SWAP&after=123&x=a%20b%2Fc"
        );
        let v: Vec<(String, Option<serde_json::Value>)> = vec![
            ("BTC-USDT-SWAP".into(), Some(serde_json::json!(10459))),
            ("ARB-USDT-SWAP".into(), Some(serde_json::json!("211874"))),
            ("ETH-USDT-SWAP".into(), Some(serde_json::Value::Null)),
            ("DOGE-USDT-SWAP".into(), None),
        ];
        let m = codes_from(v.iter().map(|(a, b)| (a.as_str(), b.as_ref())));
        assert_eq!(m.len(), 2);
        assert_eq!(m[&Symbol::new("ARB-USDT-SWAP").unwrap()], 211_874);
    }
}
