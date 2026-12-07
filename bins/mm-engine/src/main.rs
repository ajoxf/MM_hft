//! The trading process.
//!
//! * `paper` (default): the desk trades the paper exchange (queue-model fills). Market data
//!   comes from the synthetic market (`--market synthetic`, deterministic, no network).
//! * `live`: refused until the OKX order path has passed the demo order-test suite; needs
//!   `mode: live` and `MM_LIVE_CONFIRM=yes` in any case.
//! * `record`: served by `mm-recorder`.
//!
//! The monitor (Dashboard, Analysis, Settings, Order Tests) is served on the loopback address
//! in `monitor.bind` while the engine runs.

mod core;
mod okx_exec;
mod okx_market;
mod order_tests;
mod paper;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use mm_core::Nanos;
use mm_core::config::{Config, Mode};
use mm_desk::Desk;
use mm_exchange::sim::SimExchange;
use mm_exchange::sim::synthetic::Synthetic;
use mm_monitor::server::{AppCfg, EngineLink};
use mm_storage::intent::IntentLog;
use mm_storage::journal::{self, JournalWriter};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq)]
enum Market {
    /// Deterministic synthetic alt-coin market (config `sim.synthetic`).
    Synthetic,
    /// Live OKX public data (books + trades) with Binance/Bybit references; fills simulated.
    Okx,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq)]
enum Exec {
    /// Paper exchange: queue-model fills, nothing leaves this machine.
    Sim,
    /// Real OKX order path. Demo keys (OKX_DEMO_MODE=true) trade OKX demo; live keys need
    /// `mode: live` and MM_LIVE_CONFIRM=yes. The order test suite must pass before quoting.
    Okx,
}

#[derive(Parser, Debug)]
#[command(version, about = "MM_hft trading engine")]
struct Args {
    /// Directory holding default.yaml, venues.yaml and pairs.yaml.
    #[arg(long, default_value = "config")]
    config: PathBuf,
    /// Validate configuration and exit.
    #[arg(long)]
    check_config: bool,
    /// Market data source in paper mode.
    #[arg(long, value_enum, default_value = "synthetic")]
    market: Market,
    /// With `--market okx`: explicit OKX instIds (comma-separated) instead of auto-selection.
    #[arg(long, value_delimiter = ',')]
    inst: Vec<String>,
    /// With `--market okx`: number of auto-selected pairs.
    #[arg(long, default_value_t = 8)]
    pairs: usize,
    /// SQLite journal (fills, round trips, risk events, P&L).
    #[arg(long, default_value = "data/journal.sqlite")]
    db: PathBuf,
    /// Directory for the order-intent write-ahead log.
    #[arg(long, default_value = "data/intents")]
    intents: PathBuf,
    /// Monitor templates and static files.
    #[arg(long, default_value = "crates/mm-monitor/assets")]
    assets: PathBuf,
    /// Directory for daily log files.
    #[arg(long, default_value = "logs")]
    logs: PathBuf,
    /// Stop after this many seconds (smoke tests). Default: run until Ctrl-C / SIGTERM.
    #[arg(long)]
    duration_secs: Option<u64>,
    /// Where orders go.
    #[arg(long, value_enum, default_value = "sim")]
    exec: Exec,
    /// Run the order test suite before quoting (always on with `--exec okx`).
    #[arg(long)]
    order_tests: bool,
    /// Do not start the monitor web server.
    #[arg(long)]
    no_monitor: bool,
}

fn main() -> Result<()> {
    // A missing .env is fine (env may come from systemd); a malformed one is not.
    match dotenvy::dotenv() {
        Ok(_) => {}
        Err(e) if e.not_found() => {}
        Err(e) => return Err(e).context("reading .env"),
    }
    let args = Args::parse();
    let cfg = Config::load(&args.config, std::env::vars())
        .with_context(|| format!("loading config from {}", args.config.display()))?;
    let live_confirm = std::env::var("MM_LIVE_CONFIRM").ok();
    let live = cfg.live_orders_allowed(live_confirm.as_deref())?;
    println!(
        "config OK: mode={:?} capital=${:.0} live_orders={live}",
        cfg.mode, cfg.capital_usd
    );
    if args.check_config {
        return Ok(());
    }
    match cfg.mode {
        Mode::Record => bail!("record mode is served by the mm-recorder binary"),
        Mode::Live | Mode::Paper => {}
    }
    let _log_guard = init_logging(&args.logs)?;
    run(args, cfg, live)
}

fn init_logging(dir: &std::path::Path) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = tracing_appender::rolling::daily(dir, "engine.log");
    let (nb, guard) = tracing_appender::non_blocking(file);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(tracing_subscriber::fmt::layer().json().with_writer(nb))
        .try_init()
        .context("installing the log subscriber")?;
    Ok(guard)
}

fn run(args: Args, cfg: Config, live_allowed: bool) -> Result<()> {
    let now = Nanos(
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .context("system clock out of range")?,
    );
    // Which orders go where, and the live gate (guardrail: real orders need mode: live AND
    // MM_LIVE_CONFIRM=yes AND live keys; demo keys are always safe).
    let creds = match args.exec {
        Exec::Sim => None,
        Exec::Okx => Some(okx_exec::credentials()?),
    };
    let source = match (&creds, cfg.mode) {
        (None, Mode::Paper) => "paper",
        (None, _) => bail!("mode: live needs --exec okx (the paper exchange never sends orders)"),
        (Some(c), _) if c.is_demo() => "demo",
        (Some(_), Mode::Live) if live_allowed => "live",
        (Some(_), _) => bail!(
            "these are LIVE OKX keys (OKX_DEMO_MODE=false): real orders need `mode: live` in \
             config/default.yaml and MM_LIVE_CONFIRM=yes in the environment"
        ),
    };
    if creds.is_some() && args.market != Market::Okx {
        bail!("--exec okx needs --market okx");
    }
    if source == "live" {
        tracing::warn!("LIVE TRADING: real orders, real money");
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("building the tokio runtime")?;
    let (sd_tx, sd_rx) = watch::channel(false);
    // Journal + loss budget carried over from earlier paper runs.
    let carried = {
        let c = journal::open(&args.db).context("opening the journal")?;
        journal::carried_pnl(&c, source).context("reading carried P&L")?
    };
    let cfg_json = serde_json::to_string(&cfg).context("serialising config")?;
    let (writer, jtx) =
        JournalWriter::start(&args.db, source, now.0, &cfg_json, 65_536).context("journal")?;
    let intents = IntentLog::new(&args.intents).context("intent log")?;
    tracing::info!(db = %args.db.display(), run = writer.run_id, carried_pnl = carried, "journal open");

    // Market + venue.
    let mut sim = SimExchange::new(
        cfg.sim.latency_ms,
        cfg.venues.okx.fees.swap.maker_bps,
        cfg.venues.okx.fees.swap.taker_bps,
    );
    let epoch_ms = u64::try_from(now.0 / 1_000_000).unwrap_or(0);
    let mut desk = Desk::new(cfg.clone(), source, epoch_ms, carried, now);
    let mut clock_offset = 0.0;
    let market: Box<dyn core::MarketSource + Send> = match args.market {
        Market::Synthetic => {
            let syn = Synthetic::new(&cfg.sim.synthetic, cfg.sim.seed, now)
                .context("synthetic market config is invalid")?;
            for i in syn.instruments() {
                sim.add_instrument(i.clone());
                desk.add_pair(i, true);
            }
            Box::new(paper::SyntheticSource(syn))
        }
        Market::Okx => {
            let m = rt
                .block_on(okx_market::start(
                    &cfg,
                    &args.inst,
                    args.pairs,
                    sd_rx.clone(),
                ))
                .context("starting OKX market data")?;
            for i in &m.instruments {
                sim.add_instrument(i.clone());
                desk.add_pair(i.clone(), m.has_ref.contains(&i.id.symbol));
            }
            clock_offset = m.clock_offset_ms.unwrap_or(0.0);
            Box::new(m)
        }
    };
    let mut market = market;
    let mut kill_hook: Option<mm_monitor::server::Hook> = None;
    let mut venue: Box<dyn core::ExecVenue + Send> = match creds {
        None => Box::new(paper::SimVenue(sim)),
        Some(c) => {
            let insts: Vec<_> = desk.pairs.iter().map(|p| p.inst.clone()).collect();
            let v = rt
                .block_on(okx_exec::start(&cfg, c, &insts, sd_rx.clone()))
                .context("starting the OKX order path")?;
            let k = v.kill_handle();
            let h = rt.handle().clone();
            // The kill switch reaches OKX REST directly, whatever the engine loop is doing.
            kill_hook = Some(Arc::new(move || {
                let k = k.clone();
                h.spawn(async move {
                    let r = k.cancel_all().await;
                    tracing::warn!(report = ?r, "kill switch: REST cancel-all done");
                });
            }));
            Box::new(v)
        }
    };
    let preflight = args.order_tests || args.exec == Exec::Okx;

    // Shared with the monitor.
    let first = serde_json::to_value(desk.snapshot(now)).unwrap_or(Value::Null);
    let (snap_tx, snap_rx) = watch::channel(Arc::new(first));
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let kill_flag = Arc::new(AtomicBool::new(false));
    let reconcile = Arc::new(Mutex::new(json!({"last_run_ms": null, "rows": []})));
    let shutdown = Arc::new(AtomicBool::new(false));
    let tests_status = Arc::new(Mutex::new(order_tests::idle_status()));
    let tests_requested = Arc::new(AtomicBool::new(false));

    let mut io = core::LoopIo {
        snap_tx,
        cmd_rx,
        kill_flag: kill_flag.clone(),
        reconcile: reconcile.clone(),
        shutdown: shutdown.clone(),
        journal: jtx,
        intents,
        tests: tests_status.clone(),
        tests_requested: tests_requested.clone(),
    };
    let loop_cfg = core::LoopCfg {
        step: Duration::from_millis(cfg.sim.synthetic.step_ms.max(1)),
        snapshot_every_ms: i64::from(1000 / cfg.monitor.snapshot_hz.max(1)),
        reconcile_every_ms: i64::try_from(cfg.engine.reconcile_secs * 1000).unwrap_or(5000),
        pnl_every_ms: 10_000,
        duration: args.duration_secs.map(Duration::from_secs),
        preflight,
    };

    let engine = std::thread::Builder::new()
        .name("engine".into())
        .spawn(move || {
            core::startup(&mut desk, &mut venue, &io, clock_offset);
            let net = core::run(&mut desk, &mut market, &mut venue, &mut io, &loop_cfg);
            drop(io); // closes the journal sender so the writer can finish
            net
        })
        .context("spawning the engine thread")?;

    let ai = match std::env::var("ANTHROPIC_API_KEY") {
        Ok(k) if !k.is_empty() => (false, "AI analyzer not running in this build".to_owned()),
        _ => (false, "ANTHROPIC_API_KEY is not set".to_owned()),
    };
    let app = AppCfg {
        assets_dir: args.assets.clone(),
        db_path: args.db.clone(),
        config_dir: args.config.clone(),
        source: source.to_owned(),
        build: env!("CARGO_PKG_VERSION").to_owned(),
        region: std::env::var("MM_REGION").unwrap_or_else(|_| "local".into()),
        ai,
        env_path: std::path::PathBuf::from(".env"),
    };
    let tg_snap = snap_rx.clone();
    let link = EngineLink {
        snapshot: snap_rx,
        cmd: cmd_tx,
        kill_flag,
        kill_hook,
        reconcile,
        tests: Some(Arc::new(order_tests::EngineTests {
            status: tests_status,
            requested: tests_requested,
        })),
    };
    let cfg_arc = Arc::new(cfg);
    let no_monitor = args.no_monitor;
    let sd_flag = shutdown.clone();
    rt.block_on(async move {
        let monitor = if no_monitor {
            None
        } else {
            let (c, s) = (cfg_arc.clone(), sd_rx.clone());
            Some(tokio::spawn(async move {
                if let Err(e) = mm_monitor::server::serve(c, app, link, s).await {
                    tracing::error!(error = %e, "monitor stopped");
                }
            }))
        };
        // Telegram alerts: on when TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID are set (.env).
        let telegram = match mm_monitor::telegram::Creds::from_env() {
            Some(creds) => {
                let label = format!(
                    "MM_hft · {} · {}",
                    source.to_uppercase(),
                    std::env::var("MM_REGION").unwrap_or_else(|_| "local".into())
                );
                let api = std::env::var("MM_TELEGRAM_API")
                    .unwrap_or_else(|_| "https://api.telegram.org".into());
                Some(tokio::spawn(mm_monitor::telegram::run(
                    cfg_arc.clone(),
                    creds,
                    label,
                    api,
                    tg_snap,
                    sd_rx.clone(),
                )))
            }
            None => {
                tracing::info!("telegram alerts off (TELEGRAM_BOT_TOKEN / TELEGRAM_CHAT_ID not set)");
                None
            }
        };
        // Wait for Ctrl-C / SIGTERM, or the engine finishing on its own (duration).
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        loop {
            tokio::select! {
                r = tokio::signal::ctrl_c() => {
                    if let Err(e) = r { tracing::error!(error = %e, "signal handler"); }
                    break;
                }
                _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if engine.is_finished() { break; }
                }
            }
        }
        tracing::warn!("shutting down: cancelling all orders");
        sd_flag.store(true, Ordering::SeqCst);
        if sd_tx.send(true).is_err() {
            tracing::debug!("no shutdown listeners");
        }
        if let Some(m) = monitor
            && tokio::time::timeout(Duration::from_secs(5), m).await.is_err()
        {
            tracing::warn!("monitor did not stop within 5 s");
        }
        if let Some(t) = telegram
            && tokio::time::timeout(Duration::from_secs(6), t).await.is_err()
        {
            tracing::warn!("telegram did not finish its stop message within 6 s");
        }
        engine
    })
    .join()
    .map_err(|_| anyhow::anyhow!("engine thread panicked"))
    .and_then(|net| {
        println!("session net P&L: {net:+.2} USD");
        writer.join().context("journal writer")
    })
}
