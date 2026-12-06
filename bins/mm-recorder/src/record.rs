//! `mm-recorder record`.

use anyhow::{Context, Result, bail};
use mm_book::{BookError, OrderBook, SeqRule};
use mm_core::config::Config;
use mm_core::{FeedState, Instrument, InstrumentKind, MarketEvent, Symbol, Venue};
use mm_exchange::okx::{OkxPublicCmd, OkxPublicProto, OkxRest};
use mm_exchange::reference::{RefTarget, binance, build_targets, bybit};
use mm_exchange::ws::{self, FeedCounters, RawFrame, WsLink, WsSpec};
use mm_storage::tick::{RecordKind, TickWriter};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

pub struct RecordArgs {
    pub config: PathBuf,
    pub data: Option<PathBuf>,
    pub inst: Vec<String>,
    pub count: Option<usize>,
    pub duration_secs: Option<u64>,
}

/// Bounded queue sizes. Large enough to ride out a slow disk for a few seconds.
const RAW_QUEUE: usize = 65_536;
const EVENT_QUEUE: usize = 65_536;

pub fn run(args: RecordArgs) -> Result<()> {
    let cfg = Config::load(&args.config, std::env::vars())
        .with_context(|| format!("loading config from {}", args.config.display()))?;
    let data_dir = args
        .data
        .clone()
        .unwrap_or_else(|| cfg.recorder.data_dir.clone());
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    let _log_guard = init_tracing(&data_dir)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("building tokio runtime")?;
    rt.block_on(record(cfg, data_dir, args))
}

fn init_tracing(data_dir: &Path) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};
    let logs = data_dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let (file, guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::daily(logs, "recorder.log"));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_target(false))
        .with(fmt::layer().with_ansi(false).with_writer(file))
        .try_init()
        .map_err(|e| anyhow::anyhow!("tracing init: {e}"))?;
    Ok(guard)
}

fn save_meta(data_dir: &Path, name: &str, body: &str) -> Result<PathBuf> {
    let now = chrono::Utc::now();
    let dir = data_dir
        .join("meta")
        .join(now.format("%Y-%m-%d").to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}-{}.json", now.format("%H%M%S")));
    std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Writer thread: drains one venue's raw queue into hourly tick files.
fn spawn_writer(
    handle: tokio::runtime::Handle,
    mut rx: mpsc::Receiver<RawFrame>,
    mut w: TickWriter,
    stats_every: Duration,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let venue = w.venue();
        let mut last_log = std::time::Instant::now();
        loop {
            // The timer must be created inside the runtime, hence the async block.
            let next = handle.block_on(async {
                tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
            });
            match next {
                Ok(Some(f)) => {
                    let kind = if f.marker {
                        RecordKind::Marker
                    } else {
                        RecordKind::WsText
                    };
                    if let Err(e) = w.append(f.recv, kind, f.conn_id, f.text.as_bytes()) {
                        error!(%venue, error = %e, "tick write failed; data for this frame lost");
                    }
                }
                Ok(None) => break,
                Err(_) => {} // idle: fall through to the periodic flush
            }
            if let Err(e) = w.maybe_flush() {
                error!(%venue, error = %e, "tick flush failed");
            }
            if last_log.elapsed() >= stats_every {
                last_log = std::time::Instant::now();
                let s = w.stats();
                info!(%venue, records = s.records, raw_mb = s.raw_bytes / 1_000_000,
                    zst_mb = s.compressed_bytes / 1_000_000, files = s.files_opened, "writer");
            }
        }
        match w.close() {
            Ok(s) => info!(%venue, records = s.records, "writer closed"),
            Err(e) => error!(%venue, error = %e, "writer close failed"),
        }
    })
}

fn select_instruments(
    cfg: &Config,
    args: &RecordArgs,
    swaps: &[Instrument],
    vols: &HashMap<String, f64>,
) -> Result<Vec<Instrument>> {
    let explicit: Vec<String> = if !args.inst.is_empty() {
        args.inst.clone()
    } else {
        cfg.pairs.recorder.instruments.clone()
    };
    if !explicit.is_empty() {
        let mut out = Vec::new();
        for id in &explicit {
            match swaps.iter().find(|i| i.id.symbol.as_str() == id) {
                Some(i) => out.push(i.clone()),
                None => bail!("instrument {id} is not a live USDT linear swap on OKX"),
            }
        }
        info!(count = out.len(), "recording explicit instrument list");
        return Ok(out);
    }
    let count = args.count.unwrap_or(cfg.pairs.recorder.auto_count);
    let all: Vec<(Instrument, f64)> = swaps
        .iter()
        .map(|i| {
            (
                i.clone(),
                vols.get(i.id.symbol.as_str()).copied().unwrap_or(0.0),
            )
        })
        .collect();
    let sel = mm_scanner::universe::select_candidates(cfg, &all, count);
    let mut funnel: HashMap<String, usize> = HashMap::new();
    for (_, why) in &sel.excluded {
        *funnel.entry(format!("{why:?}")).or_default() += 1;
    }
    info!(
        chosen = sel.chosen.len(),
        ?funnel,
        "auto-selected candidates"
    );
    for (i, v) in &sel.chosen {
        info!(inst = %i.id.symbol, vol_24h_musd = format!("{:.1}", v / 1e6), "candidate");
    }
    if sel.chosen.is_empty() {
        bail!("no instrument passed the universe filters; check config/default.yaml universe");
    }
    Ok(sel.chosen.into_iter().map(|(i, _)| i).collect())
}

async fn record(cfg: Config, data_dir: PathBuf, args: RecordArgs) -> Result<()> {
    info!(data = %data_dir.display(), "mm-recorder starting (public data only; never trades)");
    let http = mm_exchange::http::client()?;
    let okx_cfg = &cfg.venues.okx;
    let okx = OkxRest::new(http.clone(), &okx_cfg.live.rest_url);

    match okx.server_time().await {
        Ok(c) => {
            let level_warn = c.offset_ms.abs() > cfg.risk.warn_clock_offset_ms as f64;
            if level_warn {
                warn!(
                    offset_ms = c.offset_ms,
                    rtt_ms = c.rtt_ms,
                    "clock offset to OKX is large; check chrony"
                );
            } else {
                info!(
                    offset_ms = format!("{:.1}", c.offset_ms),
                    rtt_ms = format!("{:.1}", c.rtt_ms),
                    "clock vs OKX"
                );
            }
        }
        Err(e) => warn!(error = %e, "could not read OKX server time"),
    }

    let swaps_resp = okx
        .instruments(InstrumentKind::Swap)
        .await
        .context("OKX SWAP instruments")?;
    save_meta(&data_dir, "okx-instruments-SWAP", &swaps_resp.raw)?;
    let (swaps, skipped) = swaps_resp.value;
    info!(
        usable = swaps.len(),
        skipped = skipped.len(),
        "OKX swaps loaded (inverse/non-USDT skipped)"
    );
    let tickers = okx
        .tickers(InstrumentKind::Swap)
        .await
        .context("OKX SWAP tickers")?;
    save_meta(&data_dir, "okx-tickers-SWAP", &tickers.raw)?;
    let vols: HashMap<String, f64> = tickers
        .value
        .iter()
        .map(|t| (t.inst_id.clone(), t.vol_usd_24h))
        .collect();

    let chosen = select_instruments(&cfg, &args, &swaps, &vols)?;
    let mut all_insts: Vec<Instrument> = chosen.clone();
    if cfg.pairs.recorder.include_spot {
        let spot_resp = okx
            .instruments(InstrumentKind::Spot)
            .await
            .context("OKX SPOT instruments")?;
        save_meta(&data_dir, "okx-instruments-SPOT", &spot_resp.raw)?;
        for s in spot_resp.value.0 {
            if s.quote.as_str() == "USDT" && s.is_live() && chosen.iter().any(|c| c.base == s.base)
            {
                all_insts.push(s);
            }
        }
    }
    let table: Arc<HashMap<Symbol, Instrument>> =
        Arc::new(all_insts.iter().map(|i| (i.id.symbol, i.clone())).collect());

    let override_for = |venue: Venue| {
        let pairs = cfg.pairs.overrides.clone();
        move |id: &str| {
            let o = pairs.get(id)?;
            match venue {
                Venue::Binance => o.binance.clone(),
                _ => o.bybit.clone(),
            }
        }
    };

    // Reference venues: failures disable the venue for this run, never the recorder.
    let mut binance_targets: Vec<RefTarget> = Vec::new();
    if cfg.venues.binance.enabled {
        match binance::perp_symbols(&http, &cfg.venues.binance.rest_url).await {
            Ok(r) => {
                save_meta(&data_dir, "binance-exchangeInfo", &r.raw)?;
                let (t, missing) = build_targets(&chosen, &r.value, override_for(Venue::Binance));
                info!(mapped = t.len(), ?missing, "Binance reference mapping");
                binance_targets = t;
            }
            Err(e) => warn!(error = %e, "Binance reference disabled for this run"),
        }
    }
    let mut bybit_targets: Vec<RefTarget> = Vec::new();
    let mut bybit_grids = HashMap::new();
    if cfg.venues.bybit.enabled {
        match bybit::linear_instruments(&http, &cfg.venues.bybit.rest_url).await {
            Ok(r) => {
                save_meta(&data_dir, "bybit-instruments-linear", &r.raw)?;
                let avail = r.value.keys().cloned().collect();
                let (t, missing) = build_targets(&chosen, &avail, override_for(Venue::Bybit));
                info!(mapped = t.len(), ?missing, "Bybit reference mapping");
                bybit_targets = t;
                bybit_grids = r.value;
            }
            Err(e) => warn!(error = %e, "Bybit reference disabled for this run"),
        }
    }
    let selection = serde_json::json!({
        "okx": all_insts.iter().map(|i| i.id.symbol.as_str()).collect::<Vec<_>>(),
        "binance": binance_targets.iter().map(|t| [t.okx.symbol.as_str().to_owned(), t.ref_symbol.clone(), t.price_mult.to_string()]).collect::<Vec<_>>(),
        "bybit": bybit_targets.iter().map(|t| [t.okx.symbol.as_str().to_owned(), t.ref_symbol.clone(), t.price_mult.to_string()]).collect::<Vec<_>>(),
    });
    save_meta(&data_dir, "selection", &selection.to_string())?;

    // ------------------------------------------------------------ plumbing
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ev_tx, ev_rx) = mpsc::channel::<MarketEvent>(EVENT_QUEUE);
    let handle = tokio::runtime::Handle::current();
    let stats_every = Duration::from_secs(cfg.recorder.stats_log_secs.max(5));
    let mut writers = Vec::new();
    let mut raw_tx: HashMap<Venue, mpsc::Sender<RawFrame>> = HashMap::new();
    let mut venues = vec![Venue::Okx];
    if !binance_targets.is_empty() {
        venues.push(Venue::Binance);
    }
    if !bybit_targets.is_empty() {
        venues.push(Venue::Bybit);
    }
    for v in &venues {
        let (tx, rx) = mpsc::channel(RAW_QUEUE);
        raw_tx.insert(*v, tx);
        let w = TickWriter::new(
            &data_dir,
            *v,
            cfg.recorder.zstd_level,
            cfg.recorder.flush_bytes,
            Duration::from_secs(cfg.recorder.flush_secs),
        );
        writers.push(spawn_writer(handle.clone(), rx, w, stats_every));
    }

    let link = |venue: Venue, counters: Arc<FeedCounters>| WsLink {
        events: ev_tx.clone(),
        raw: raw_tx.get(&venue).cloned(),
        shutdown: shutdown_rx.clone(),
        counters,
    };
    let mut tasks = Vec::new();
    let mut counters: Vec<(String, Venue, Arc<FeedCounters>)> = Vec::new();
    let mut resync_tx: HashMap<Symbol, mpsc::Sender<OkxPublicCmd>> = HashMap::new();
    // Keep unit command senders alive so reference loops don't see a closed channel.
    let mut unit_cmds: Vec<mpsc::Sender<()>> = Vec::new();

    let per_conn = okx_cfg.public_insts_per_conn.max(1);
    let syms: Vec<Symbol> = all_insts.iter().map(|i| i.id.symbol).collect();
    for (n, chunk) in syms.chunks(per_conn).enumerate() {
        let name = format!("okx-public-{n}");
        let c = Arc::new(FeedCounters::default());
        let (tx, rx) = mpsc::channel(1024);
        for s in chunk {
            resync_tx.insert(*s, tx.clone());
        }
        let proto = OkxPublicProto::new(
            name.clone(),
            table.clone(),
            chunk.to_vec(),
            okx_cfg.books_channel.clone(),
            okx_cfg.trades_channel.clone(),
            okx_cfg.rate_limits.ws_subscribe_per_hour,
            c.clone(),
        );
        let spec = WsSpec {
            name: name.clone(),
            venue: Venue::Okx,
            conn_id: n as u16,
            url: okx_cfg.live.ws_public.clone(),
            ping_every: Some(Duration::from_secs(okx_cfg.ws_ping_secs.max(1))),
            idle_timeout: Duration::from_secs(okx_cfg.ws_idle_timeout_secs.max(5)),
            connect_timeout: Duration::from_secs(10),
        };
        counters.push((name, Venue::Okx, c.clone()));
        tasks.push(tokio::spawn(ws::run(spec, proto, rx, link(Venue::Okx, c))));
    }

    let ref_spec = |venue: Venue, n: usize, rc: &mm_core::config::RefVenueCfg| WsSpec {
        name: format!("{venue}-{n}"),
        venue,
        conn_id: n as u16,
        url: rc.ws_public.clone(),
        ping_every: (rc.ws_ping_secs > 0).then(|| Duration::from_secs(rc.ws_ping_secs)),
        idle_timeout: Duration::from_secs(rc.ws_idle_timeout_secs.max(5)),
        connect_timeout: Duration::from_secs(10),
    };
    let bcfg = &cfg.venues.binance;
    for (n, chunk) in binance_targets
        .chunks((bcfg.max_streams_per_conn / 2).max(1))
        .enumerate()
    {
        let spec = ref_spec(Venue::Binance, n, bcfg);
        let c = Arc::new(FeedCounters::default());
        let proto = binance::BinanceProto::new(
            spec.name.clone(),
            chunk.to_vec(),
            bcfg.max_args_per_subscribe,
            c.clone(),
        );
        let (tx, rx) = mpsc::channel(1);
        unit_cmds.push(tx);
        counters.push((spec.name.clone(), Venue::Binance, c.clone()));
        tasks.push(tokio::spawn(ws::run(
            spec,
            proto,
            rx,
            link(Venue::Binance, c),
        )));
    }
    let ycfg = &cfg.venues.bybit;
    for (n, chunk) in bybit_targets
        .chunks((ycfg.max_streams_per_conn / 2).max(1))
        .enumerate()
    {
        let spec = ref_spec(Venue::Bybit, n, ycfg);
        let c = Arc::new(FeedCounters::default());
        let proto = bybit::BybitProto::new(
            spec.name.clone(),
            chunk.to_vec(),
            &bybit_grids,
            ycfg.strict_seq,
            ycfg.max_args_per_subscribe,
            c.clone(),
        );
        let (tx, rx) = mpsc::channel(1);
        unit_cmds.push(tx);
        counters.push((spec.name.clone(), Venue::Bybit, c.clone()));
        tasks.push(tokio::spawn(ws::run(
            spec,
            proto,
            rx,
            link(Venue::Bybit, c),
        )));
    }
    // Only connection tasks hold senders from here on, so queues close when they stop.
    drop(ev_tx);
    drop(raw_tx);

    let consumer = tokio::spawn(consume(
        ev_rx,
        all_insts.clone(),
        resync_tx,
        counters,
        stats_every,
    ));

    // ------------------------------------------------------------ run until signalled
    let stop = async {
        match args.duration_secs {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => {
            if let Err(e) = r { error!(error = %e, "signal handler failed; stopping"); }
            info!("Ctrl-C: stopping");
        }
        _ = sigterm() => info!("SIGTERM: stopping"),
        _ = stop => info!("duration elapsed: stopping"),
    }
    if shutdown_tx.send(true).is_err() {
        warn!("no connection task was listening for shutdown");
    }
    for t in tasks {
        match tokio::time::timeout(Duration::from_secs(5), t).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!(error = %e, "connection task panicked"),
            Err(_) => warn!("connection task did not stop within 5 s"),
        }
    }
    drop(unit_cmds);
    match tokio::time::timeout(Duration::from_secs(5), consumer).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => error!(error = %e, "consumer task panicked"),
        Err(_) => warn!("consumer did not stop within 5 s"),
    }
    let mut writer_failed = false;
    for w in writers {
        if w.join().is_err() {
            error!("writer thread panicked; data since its last flush is lost");
            writer_failed = true;
        }
    }
    if writer_failed {
        bail!("a tick writer failed; see log");
    }
    info!("mm-recorder stopped cleanly");
    Ok(())
}

#[cfg(unix)]
async fn sigterm() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(e) => {
            error!(error = %e, "cannot install SIGTERM handler; use Ctrl-C");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(not(unix))]
async fn sigterm() {
    std::future::pending::<()>().await;
}

#[derive(Default)]
struct VenueTally {
    books: u64,
    trades: u64,
    refs: u64,
    ref_trades: u64,
    statuses: u64,
}

/// Keeps live OKX books so sequence gaps are detected and resynced *during* recording; the
/// recorded file then always contains a fresh snapshot after a gap, so replay can recover.
async fn consume(
    mut rx: mpsc::Receiver<MarketEvent>,
    insts: Vec<Instrument>,
    resync_tx: HashMap<Symbol, mpsc::Sender<OkxPublicCmd>>,
    counters: Vec<(String, Venue, Arc<FeedCounters>)>,
    stats_every: Duration,
) {
    let mut books: HashMap<Symbol, OrderBook> = insts
        .iter()
        .map(|i| (i.id.symbol, OrderBook::new(i.id, SeqRule::PrevEquals)))
        .collect();
    let mut tally: HashMap<Venue, VenueTally> = HashMap::new();
    let (mut gaps, mut crossed, mut resync_req) = (0u64, 0u64, 0u64);
    let mut last = std::time::Instant::now();
    let mut prev_frames: HashMap<String, u64> = HashMap::new();
    let mut tick = tokio::time::interval(stats_every);
    tick.tick().await;
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    MarketEvent::Book(u) => {
                        tally.entry(Venue::Okx).or_default().books += 1;
                        let Some(book) = books.get_mut(&u.inst.symbol) else { continue };
                        if let Err(e) = book.apply(&u) {
                            match e {
                                BookError::Gap { .. } => gaps += 1,
                                BookError::Crossed { .. } => crossed += 1,
                                _ => {}
                            }
                            if e.is_fatal()
                                && let Some(tx) = resync_tx.get(&u.inst.symbol)
                            {
                                resync_req += 1;
                                // Full queue means a resync for this connection is already
                                // pending; the next delta will ask again if still needed.
                                if tx.try_send(OkxPublicCmd::Resync(u.inst.symbol)).is_err() {
                                    tracing::debug!(inst = %u.inst.symbol, "resync queue full");
                                }
                            }
                        }
                    }
                    MarketEvent::Trade(_) => tally.entry(Venue::Okx).or_default().trades += 1,
                    MarketEvent::Ref(q) => tally.entry(q.ref_venue).or_default().refs += 1,
                    MarketEvent::RefTrade(t) => tally.entry(t.ref_venue).or_default().ref_trades += 1,
                    MarketEvent::Status(s) => {
                        tally.entry(s.venue).or_default().statuses += 1;
                        if s.venue == Venue::Okx
                            && s.state == FeedState::Disconnected
                            && let Some(b) = s.inst.and_then(|i| books.get_mut(&i.symbol))
                        {
                            b.invalidate();
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let secs = last.elapsed().as_secs_f64().max(1e-3);
                last = std::time::Instant::now();
                let live = books.values().filter(|b| b.is_live()).count();
                info!(books_live = live, books = books.len(), gaps, crossed, resync_req, "okx books");
                for (v, t) in &tally {
                    info!(venue = %v, books = t.books, trades = t.trades, ref_quotes = t.refs,
                        ref_trades = t.ref_trades, statuses = t.statuses, "events (cumulative)");
                }
                for (name, _v, c) in &counters {
                    let frames = FeedCounters::get(&c.frames);
                    let prev = prev_frames.insert(name.clone(), frames).unwrap_or(0);
                    info!(
                        conn = %name,
                        msgs_per_s = format!("{:.1}", (frames - prev) as f64 / secs),
                        parse_errors = FeedCounters::get(&c.parse_errors),
                        venue_errors = FeedCounters::get(&c.venue_errors),
                        connects = FeedCounters::get(&c.connects),
                        disconnects = FeedCounters::get(&c.disconnects),
                        resyncs = FeedCounters::get(&c.resyncs),
                        dropped = FeedCounters::get(&c.dropped_events) + FeedCounters::get(&c.dropped_raw),
                        "feed"
                    );
                }
            }
        }
    }
}
