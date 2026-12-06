//! axum HTTP server, routes and templates (Dashboard, Analysis, Settings, Order Tests; brief §7
//! plus docs/09_UI_DASHBOARD.md additions such as the Fee Tier panel). Kill switch and cancel-all
//! are plain POSTs that work without the page WebSocket. Binds to loopback only.

use crate::live_ws;
use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use mm_core::config::Config;
use mm_desk::Command;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

const NS_PER_DAY: i64 = 86_400_000_000_000;

#[derive(Debug, thiserror::Error)]
pub enum MonitorError {
    #[error("monitor must bind to a loopback address, not {0} (put a tunnel or VPN in front)")]
    NotLoopback(std::net::SocketAddr),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("template {0}: {1}")]
    Template(String, minijinja::Error),
}

/// A command for the engine thread, with the channel for its answer.
pub struct CmdReq {
    pub cmd: Command,
    pub reply: oneshot::Sender<Result<String, String>>,
}

/// Something the monitor can call directly, without going through the engine loop (the
/// connector's REST cancel-all, so the kill switch works even if the loop is stuck).
pub type Hook = Arc<dyn Fn() + Send + Sync>;

/// Order test suite runner: `run()` starts it in the background and returns a message;
/// `status()` returns the contract JSON.
pub trait TestSuite: Send + Sync {
    fn run(&self) -> Result<String, String>;
    fn status(&self) -> Value;
}

/// The engine side of the monitor.
pub struct EngineLink {
    /// Latest `DeskSnapshot` as JSON, published by the engine at `snapshot_hz`.
    pub snapshot: watch::Receiver<Arc<Value>>,
    pub cmd: mpsc::Sender<CmdReq>,
    /// Checked by the engine loop every step, before anything else.
    pub kill_flag: Arc<AtomicBool>,
    pub kill_hook: Option<Hook>,
    /// `{"last_run_ms", "rows"}` for `/api/reconcile`, written by the engine.
    pub reconcile: Arc<Mutex<Value>>,
    pub tests: Option<Arc<dyn TestSuite>>,
}

/// Static settings of the monitor process.
pub struct AppCfg {
    pub assets_dir: PathBuf,
    pub db_path: PathBuf,
    pub config_dir: PathBuf,
    /// paper | live | backtest: the default source on the Analysis page.
    pub source: String,
    pub build: String,
    pub region: String,
    /// (enabled, reason) for the AI panel.
    pub ai: (bool, String),
    /// The `.env` file the Exchanges page tests and writes keys to.
    pub env_path: PathBuf,
}

/// Static files by name: (content type, bytes).
type Statics = HashMap<String, (&'static str, Vec<u8>)>;

pub struct AppState {
    pub cfg: Arc<Config>,
    pub app: AppCfg,
    pub link: EngineLink,
    pub snapshot_hz: u32,
    templates: minijinja::Environment<'static>,
    statics: Statics,
    conn: Arc<crate::connectivity::Connectivity>,
    shutdown: watch::Receiver<bool>,
}

impl AppState {
    pub(crate) async fn shutdown_rx(&self) {
        let mut rx = self.shutdown.clone();
        // An Err means the sender is gone: treat as shutdown too.
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

fn lock_value(m: &Mutex<Value>) -> Value {
    match m.lock() {
        Ok(g) => g.clone(),
        Err(p) => p.into_inner().clone(),
    }
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn load_assets(dir: &Path) -> Result<(minijinja::Environment<'static>, Statics), MonitorError> {
    let mut env = minijinja::Environment::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("templates")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".html") {
                let src = std::fs::read_to_string(e.path())?;
                env.add_template_owned(name.clone(), src)
                    .map_err(|err| MonitorError::Template(name, err))?;
            }
        }
    }
    let mut statics = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("static")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() {
                statics.insert(
                    name.clone(),
                    (content_type(&name), std::fs::read(e.path())?),
                );
            }
        }
    }
    Ok((env, statics))
}

/// Build the router (also used by tests without a socket).
pub fn router(
    cfg: Arc<Config>,
    app: AppCfg,
    link: EngineLink,
    shutdown: watch::Receiver<bool>,
) -> Result<Router, MonitorError> {
    let (templates, statics) = load_assets(&app.assets_dir)?;
    let snapshot_hz = cfg.monitor.snapshot_hz;
    let conn = Arc::new(crate::connectivity::Connectivity::new(
        cfg.clone(),
        app.env_path.clone(),
    ));
    let st = Arc::new(AppState {
        cfg,
        app,
        conn,
        link,
        snapshot_hz,
        templates,
        statics,
        shutdown,
    });
    Ok(Router::new()
        .route("/", get(page_dashboard))
        .route("/analysis", get(page_analysis))
        .route("/settings", get(page_settings))
        .route("/tests", get(page_tests))
        .route("/exchanges", get(page_exchanges))
        .route("/api/exchanges", get(exchanges_list))
        .route("/api/exchanges/{id}/test", post(exchange_test))
        .route("/api/exchanges/{id}/save", post(exchange_save))
        .route("/static/{name}", get(static_file))
        .route("/ws", get(live_ws::ws_handler))
        .route("/api/engine/status", get(engine_status))
        .route("/api/kill", post(kill))
        .route("/api/cancel-all", post(cancel_all))
        .route("/api/flatten", post(flatten))
        .route("/api/resume", post(resume))
        .route("/api/quoting", post(quoting))
        .route("/api/pair/{inst}/{action}", post(pair_action))
        .route("/api/analysis", get(analysis))
        .route("/api/round-trips", get(round_trips))
        .route("/api/round-trips/csv", get(round_trips_csv))
        .route("/api/fills/csv", get(fills_csv))
        .route("/api/fee-tier", get(fee_tier))
        .route("/api/reconcile", get(reconcile))
        .route("/api/ai-insights", get(ai_insights))
        .route("/api/ai-insights/{id}/{action}", post(ai_insight_action))
        .route("/api/ai/run", post(ai_run))
        .route("/api/risk-events", get(risk_events))
        .route("/api/config", get(config))
        .route("/api/test-suite/status", get(test_status))
        .route("/api/test-suite/run", post(test_run))
        .with_state(st))
}

/// Serve until `shutdown` turns true. Refuses a non-loopback bind address.
pub async fn serve(
    cfg: Arc<Config>,
    app: AppCfg,
    link: EngineLink,
    shutdown: watch::Receiver<bool>,
) -> Result<(), MonitorError> {
    let addr = cfg.monitor.bind;
    if !addr.ip().is_loopback() {
        return Err(MonitorError::NotLoopback(addr));
    }
    let r = router(cfg, app, link, shutdown.clone())?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "monitor listening");
    let mut sd = shutdown;
    axum::serve(listener, r)
        .with_graceful_shutdown(async move {
            while !*sd.borrow_and_update() {
                if sd.changed().await.is_err() {
                    return;
                }
            }
        })
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- pages

fn render(st: &AppState, page: &str, file: &str) -> Response {
    let ctx = minijinja::Value::from_pairs([
        ("page", page.to_owned()),
        ("app_name", "MM_hft".to_owned()),
        ("build", st.app.build.clone()),
        ("region", st.app.region.clone()),
    ]);
    match st.templates.get_template(file) {
        Ok(t) => match t.render(ctx) {
            Ok(html) => Html(html).into_response(),
            Err(e) => {
                tracing::error!(error = %e, file, "template render failed");
                (StatusCode::INTERNAL_SERVER_ERROR, format!("template error: {e}")).into_response()
            }
        },
        Err(_) => Html(format!(
            "<!doctype html><title>MM_hft</title><pre>MM_hft monitor ({page})\n\
             Templates not found in {}/templates.\n\
             API: /api/engine/status /ws /api/analysis /api/fee-tier /api/risk-events /api/config</pre>",
            st.app.assets_dir.display()
        ))
        .into_response(),
    }
}

async fn page_dashboard(State(st): State<Arc<AppState>>) -> Response {
    render(&st, "dashboard", "dashboard.html")
}
async fn page_analysis(State(st): State<Arc<AppState>>) -> Response {
    render(&st, "analysis", "analysis.html")
}
async fn page_settings(State(st): State<Arc<AppState>>) -> Response {
    render(&st, "settings", "settings.html")
}
async fn page_tests(State(st): State<Arc<AppState>>) -> Response {
    render(&st, "tests", "tests.html")
}
async fn page_exchanges(State(st): State<Arc<AppState>>) -> Response {
    render(&st, "exchanges", "exchanges.html")
}

// ---------------------------------------------------------------- exchanges (connectivity)

/// Form values from the Exchanges page, by env-variable name. Absent body = use saved values.
#[derive(serde::Deserialize, Default)]
struct KeyBody {
    #[serde(default)]
    values: HashMap<String, String>,
}

async fn exchanges_list(State(st): State<Arc<AppState>>) -> Response {
    axum::Json(st.conn.list()).into_response()
}

async fn exchange_test(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    body: Option<axum::Json<KeyBody>>,
) -> Response {
    let b = body.map(|j| j.0).unwrap_or_default();
    axum::Json(st.conn.test(&id, &b.values).await).into_response()
}

async fn exchange_save(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    axum::Json(b): axum::Json<KeyBody>,
) -> Response {
    let r = st.conn.save(&id, &b.values).await;
    let code = if r["ok"] == serde_json::json!(true) {
        StatusCode::OK
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    (code, axum::Json(r)).into_response()
}

async fn static_file(State(st): State<Arc<AppState>>, UrlPath(name): UrlPath<String>) -> Response {
    match st.statics.get(&name) {
        Some((ct, bytes)) => (
            [
                (header::CONTENT_TYPE, *ct),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            bytes.clone(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------- engine status & actions

async fn engine_status(State(st): State<Arc<AppState>>) -> Response {
    let snap = st.link.snapshot.borrow().clone();
    axum::Json((*snap).clone()).into_response()
}

fn reply(ok: bool, message: impl Into<String>) -> Response {
    let code = if ok {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    (
        code,
        axum::Json(json!({"ok": ok, "message": message.into()})),
    )
        .into_response()
}

async fn send_cmd(st: &AppState, cmd: Command) -> Result<String, String> {
    let (tx, rx) = oneshot::channel();
    let req = CmdReq { cmd, reply: tx };
    match tokio::time::timeout(Duration::from_secs(1), st.link.cmd.send(req)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err("engine is not running".into()),
        Err(_) => return Err("engine command queue is full".into()),
    }
    match tokio::time::timeout(Duration::from_secs(3), rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("engine dropped the command".into()),
        Err(_) => Err("engine did not answer within 3 s".into()),
    }
}

async fn run_cmd(st: &AppState, cmd: Command) -> Response {
    let what = format!("{cmd:?}");
    let r = send_cmd(st, cmd).await;
    tracing::warn!(command = %what, result = ?r, "operator command");
    match r {
        Ok(m) => reply(true, m),
        Err(m) => reply(false, m),
    }
}

async fn kill(State(st): State<Arc<AppState>>) -> Response {
    // Flag first (the loop checks it every step), then the direct connector cancel-all, then the
    // ordinary command for the flatten. Each works if the others fail.
    st.link.kill_flag.store(true, Ordering::SeqCst);
    if let Some(h) = &st.link.kill_hook {
        h();
    }
    tracing::error!("KILL SWITCH pressed");
    match send_cmd(&st, Command::Kill).await {
        Ok(m) => reply(true, m),
        Err(m) => reply(
            true,
            format!("kill flag set and cancel-all sent; engine: {m}"),
        ),
    }
}

async fn cancel_all(State(st): State<Arc<AppState>>) -> Response {
    run_cmd(&st, Command::CancelAll).await
}
async fn flatten(State(st): State<Arc<AppState>>) -> Response {
    run_cmd(&st, Command::FlattenAll).await
}
async fn resume(State(st): State<Arc<AppState>>) -> Response {
    let r = run_cmd(&st, Command::Resume).await;
    if r.status().is_success() {
        st.link.kill_flag.store(false, Ordering::SeqCst);
    }
    r
}

#[derive(Deserialize)]
struct OnBody {
    on: bool,
}

async fn quoting(State(st): State<Arc<AppState>>, axum::Json(b): axum::Json<OnBody>) -> Response {
    run_cmd(&st, Command::SetQuoting(b.on)).await
}

async fn pair_action(
    State(st): State<Arc<AppState>>,
    UrlPath((inst, action)): UrlPath<(String, String)>,
) -> Response {
    let cmd = match action.as_str() {
        "pause" => Command::PausePair(inst),
        "resume" => Command::ResumePair(inst),
        "flatten" => Command::FlattenPair(inst),
        _ => return reply(false, format!("unknown pair action {action}")),
    };
    run_cmd(&st, cmd).await
}

// ---------------------------------------------------------------- journal queries

#[derive(Deserialize, Default)]
struct PeriodQ {
    source: Option<String>,
    compare: Option<String>,
    from: Option<String>,
    to: Option<String>,
    inst: Option<String>,
    page: Option<i64>,
    limit: Option<i64>,
}

fn day_ns(s: &str) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp() * 1_000_000_000)
}

fn filter(st: &AppState, q: &PeriodQ, source: Option<&str>) -> mm_storage::analysis::Filter {
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let from = q
        .from
        .as_deref()
        .and_then(day_ns)
        .unwrap_or(now - 30 * NS_PER_DAY);
    // `to` is inclusive of that day.
    let to =
        q.to.as_deref()
            .and_then(day_ns)
            .map_or(i64::MAX, |t| t + NS_PER_DAY);
    mm_storage::analysis::Filter {
        source: source
            .map(str::to_owned)
            .or_else(|| q.source.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| st.app.source.clone()),
        from_ns: from,
        to_ns: to,
        inst: q.inst.clone().filter(|s| !s.is_empty()),
    }
}

/// Run a read query on a blocking thread with its own read-only connection.
async fn query<T: Send + 'static>(
    st: &Arc<AppState>,
    f: impl FnOnce(&mm_storage::Connection, &AppState) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let st2 = st.clone();
    let r = tokio::task::spawn_blocking(move || {
        let c = mm_storage::journal::open_read(&st2.app.db_path)
            .map_err(|e| format!("journal not available yet ({e})"))?;
        f(&c, &st2)
    })
    .await;
    match r {
        Ok(x) => x,
        Err(e) => Err(format!("query task failed: {e}")),
    }
}

fn json_or_err(r: Result<Value, String>) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": e})),
        )
            .into_response(),
    }
}

fn csv_or_err(r: Result<String, String>, name: &str) -> Response {
    match r {
        Ok(s) => (
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            s,
        )
            .into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    }
}

/// Fee rates of the tier above the configured one (for the "what-if" row).
fn next_tier(cfg: &Config) -> Option<&mm_core::config::FeeTier> {
    let cur = cfg.venues.okx.fees.vip_tier;
    cfg.venues
        .okx
        .fees
        .swap_tiers
        .iter()
        .filter(|t| t.tier > cur)
        .min_by_key(|t| t.tier)
}

async fn analysis(State(st): State<Arc<AppState>>, Query(q): Query<PeriodQ>) -> Response {
    let f = filter(&st, &q, None);
    let cmp = q
        .compare
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| filter(&st, &q, Some(s)));
    json_or_err(
        query(&st, move |c, st| {
            let next = next_tier(&st.cfg).map(|t| mm_storage::analysis::NextTierFees {
                maker_bps: t.maker_bps,
                taker_bps: t.taker_bps,
            });
            mm_storage::analysis::analysis(
                c,
                &f,
                cmp.as_ref(),
                st.cfg.capital_usd,
                &st.cfg.analytics.markout_horizons_ms,
                next,
            )
            .map_err(|e| e.to_string())
        })
        .await,
    )
}

async fn round_trips(State(st): State<Arc<AppState>>, Query(q): Query<PeriodQ>) -> Response {
    let f = filter(&st, &q, None);
    let (page, limit) = (q.page.unwrap_or(1), q.limit.unwrap_or(50));
    json_or_err(
        query(&st, move |c, _| {
            mm_storage::analysis::round_trips_page(c, &f, page, limit).map_err(|e| e.to_string())
        })
        .await,
    )
}

async fn round_trips_csv(State(st): State<Arc<AppState>>, Query(q): Query<PeriodQ>) -> Response {
    let f = filter(&st, &q, None);
    let name = format!("round_trips_{}.csv", f.source);
    csv_or_err(
        query(&st, move |c, _| {
            mm_storage::analysis::round_trips_csv(c, &f).map_err(|e| e.to_string())
        })
        .await,
        &name,
    )
}

async fn fills_csv(State(st): State<Arc<AppState>>, Query(q): Query<PeriodQ>) -> Response {
    let f = filter(&st, &q, None);
    let name = format!("fills_{}.csv", f.source);
    csv_or_err(
        query(&st, move |c, _| {
            mm_storage::analysis::fills_csv(c, &f).map_err(|e| e.to_string())
        })
        .await,
        &name,
    )
}

#[derive(Deserialize)]
struct LimitQ {
    limit: Option<i64>,
}

async fn risk_events(State(st): State<Arc<AppState>>, Query(q): Query<LimitQ>) -> Response {
    let limit = q.limit.unwrap_or(100);
    json_or_err(
        query(&st, move |c, _| {
            mm_storage::analysis::risk_events(c, limit).map_err(|e| e.to_string())
        })
        .await,
    )
}

/// Fee Tier panel (docs/09_UI_DASHBOARD.md): 30-day volume from the journal against the OKX
/// VIP table in venues.yaml (converted from its currency to USD).
pub fn fee_tier_rows(cfg: &Config, vol30: (f64, f64), vol7: (f64, f64)) -> Value {
    let fees = &cfg.venues.okx.fees;
    let fx = if fees.tier_fx_per_usd > 0.0 {
        fees.tier_fx_per_usd
    } else {
        1.0
    };
    let cur_tier = fees.vip_tier;
    let cur = fees.swap_tiers.iter().find(|t| t.tier == cur_tier);
    let next = next_tier(cfg);
    let v30 = vol30.0 + vol30.1;
    let pace = (vol7.0 + vol7.1) / 7.0;
    let (next_name, needed, progress, days, saving, assets_route) = match next {
        Some(n) => {
            let target = n.volume_30d / fx;
            let needed = (target - v30).max(0.0);
            let saving = (fees.swap.maker_bps - n.maker_bps) * vol30.0 / 1e4
                + (fees.swap.taker_bps - n.taker_bps) * vol30.1 / 1e4;
            (
                json!(format!("VIP{}", n.tier)),
                json!(needed),
                json!(if target > 0.0 {
                    (v30 / target).min(1.0)
                } else {
                    1.0
                }),
                if pace > 0.0 {
                    json!(needed / pace)
                } else {
                    Value::Null
                },
                json!(saving),
                json!(format!("or hold ≥ ${:.0} in assets", n.assets / fx)),
            )
        }
        None => (
            Value::Null,
            Value::Null,
            json!(1.0),
            Value::Null,
            Value::Null,
            Value::Null,
        ),
    };
    let status = match cur {
        Some(c)
            if (c.maker_bps - fees.swap.maker_bps).abs() > 1e-9
                || (c.taker_bps - fees.swap.taker_bps).abs() > 1e-9 =>
        {
            "FEE MISMATCH"
        }
        Some(c) if v30 < c.volume_30d / fx => "TIER AT RISK",
        _ => "OK",
    };
    json!({"rows": [{
        "product": "USDT perpetuals",
        "current_tier": format!("VIP{cur_tier}"),
        "maker_bps": fees.swap.maker_bps,
        "taker_bps": fees.swap.taker_bps,
        "vol_30d_usd": v30,
        "next_tier": next_name,
        "volume_needed_usd": needed,
        "progress": progress,
        "pace_usd_per_day": pace,
        "days_to_next": days,
        "next_tier_saving_usd_30d": saving,
        "assets_route": assets_route,
        "status": status,
    }]})
}

async fn fee_tier(State(st): State<Arc<AppState>>) -> Response {
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    let r = query(&st, move |c, st| {
        // The live tier is set by live volume; paper volume would flatter it.
        let src = if st.app.source == "live" {
            "live"
        } else {
            st.app.source.as_str()
        };
        let v30 = mm_storage::analysis::volume(c, src, now - 30 * NS_PER_DAY, now)
            .map_err(|e| e.to_string())?;
        let v7 = mm_storage::analysis::volume(c, src, now - 7 * NS_PER_DAY, now)
            .map_err(|e| e.to_string())?;
        Ok(fee_tier_rows(&st.cfg, v30, v7))
    })
    .await;
    // No journal yet: still show the tier table with zero volume.
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(_) => axum::Json(fee_tier_rows(&st.cfg, (0.0, 0.0), (0.0, 0.0))).into_response(),
    }
}

async fn reconcile(State(st): State<Arc<AppState>>) -> Response {
    axum::Json(lock_value(&st.link.reconcile)).into_response()
}

// ---------------------------------------------------------------- AI insights

async fn ai_insights(State(st): State<Arc<AppState>>) -> Response {
    let (enabled, reason) = st.app.ai.clone();
    let rows = query(&st, |c, _| {
        mm_storage::analysis::ai_insights(c, 100).map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|_| json!([]));
    axum::Json(json!({"enabled": enabled, "reason": reason, "rows": rows})).into_response()
}

async fn ai_insight_action(
    State(st): State<Arc<AppState>>,
    UrlPath((id, action)): UrlPath<(i64, String)>,
) -> Response {
    let status = match action.as_str() {
        // Applying is a record of the operator's decision: the AI never changes limits itself,
        // and configuration changes go through the YAML files.
        "apply" => "accepted",
        "dismiss" => "dismissed",
        _ => return reply(false, format!("unknown action {action}")),
    };
    let path = st.app.db_path.clone();
    let r = tokio::task::spawn_blocking(move || {
        mm_storage::analysis::set_ai_insight_status(&path, id, status)
    })
    .await;
    match r {
        Ok(Ok(true)) => reply(
            true,
            format!(
                "insight {id} marked {status}; edit config/*.yaml and restart to change a parameter"
            ),
        ),
        Ok(Ok(false)) => reply(false, format!("no insight {id}")),
        Ok(Err(e)) => reply(false, e.to_string()),
        Err(e) => reply(false, e.to_string()),
    }
}

async fn ai_run(State(st): State<Arc<AppState>>) -> Response {
    let (enabled, reason) = st.app.ai.clone();
    if enabled {
        reply(
            true,
            "analysis requested; results appear in the AI Insights panel",
        )
    } else {
        reply(false, format!("AI analyzer disabled: {reason}"))
    }
}

// ---------------------------------------------------------------- config & tests

/// `# comment` lines directly above a YAML key, keyed by dotted path ("risk.max_leverage").
pub fn yaml_explanations(text: &str, out: &mut serde_json::Map<String, Value>) {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if t.is_empty() {
            pending.clear();
            continue;
        }
        if let Some(c) = t.strip_prefix('#') {
            pending.push(c.trim().to_owned());
            continue;
        }
        if t.starts_with('-') {
            pending.clear();
            continue;
        }
        let Some((key, _)) = t.split_once(':') else {
            pending.clear();
            continue;
        };
        if key.contains(' ') || key.contains('{') {
            pending.clear();
            continue;
        }
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        stack.push((indent, key.to_owned()));
        if !pending.is_empty() {
            let path = stack
                .iter()
                .map(|(_, k)| k.as_str())
                .collect::<Vec<_>>()
                .join(".");
            out.insert(path, Value::String(pending.join(" ")));
            pending.clear();
        }
    }
}

async fn config(State(st): State<Arc<AppState>>) -> Response {
    let files = ["default.yaml", "venues.yaml", "pairs.yaml"];
    let mut expl = serde_json::Map::new();
    let mut listed = Vec::new();
    for f in files {
        let p = st.app.config_dir.join(f);
        if let Ok(t) = std::fs::read_to_string(&p) {
            // venues.yaml keys live under `venues.` in the merged config.
            let mut m = serde_json::Map::new();
            yaml_explanations(&t, &mut m);
            for (k, v) in m {
                let k = if f == "venues.yaml" {
                    format!("venues.{k}")
                } else if f == "pairs.yaml" {
                    format!("pairs.{k}")
                } else {
                    k
                };
                expl.insert(k, v);
            }
            listed.push(p.display().to_string());
        }
    }
    let cfg = serde_json::to_value(&*st.cfg).unwrap_or(Value::Null);
    axum::Json(json!({
        "config": cfg,
        "explanations": expl,
        "files": listed,
        "note": "Read-only. To change a value edit the YAML file (or set MM__section__key in the \
                 environment) and restart the engine. Credentials live only in .env and are never shown.",
    }))
    .into_response()
}

async fn test_status(State(st): State<Arc<AppState>>) -> Response {
    match &st.link.tests {
        Some(t) => axum::Json(t.status()).into_response(),
        None => axum::Json(json!({
            "running": false, "target": "not available in this mode",
            "scenarios": [],
            "summary": {"pass": 0, "fail": 0, "expected": 0, "total": 0, "p50_ms": null, "p99_ms": null},
        }))
        .into_response(),
    }
}

async fn test_run(State(st): State<Arc<AppState>>) -> Response {
    match &st.link.tests {
        Some(t) => match t.run() {
            Ok(m) => reply(true, m),
            Err(m) => reply(false, m),
        },
        None => reply(
            false,
            "the order test suite runs in paper mode or against OKX demo; not available here",
        ),
    }
}
