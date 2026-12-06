//! Live OKX public market data (books + trades) plus Binance/Bybit reference quotes, for
//! paper trading on the real market. Same feed code as `mm-recorder`; nothing is written to
//! disk here and nothing is ever sent to a private endpoint.

use crate::core::MarketSource;
use anyhow::{Context, Result, bail};
use mm_core::config::Config;
use mm_core::{Instrument, InstrumentId, InstrumentKind, MarketEvent, Nanos, Symbol, Venue};
use mm_exchange::okx::{OkxPublicCmd, OkxPublicProto, OkxRest};
use mm_exchange::reference::{RefTarget, binance, build_targets, bybit};
use mm_exchange::ws::{self, FeedCounters, WsLink, WsSpec};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

const EVENT_QUEUE: usize = 65_536;
/// Most events taken per engine step, so one burst cannot starve timers and exec reports.
const MAX_PER_POLL: usize = 20_000;

pub struct OkxMarket {
    pub instruments: Vec<Instrument>,
    /// Instruments with a working reference mapping (Binance or Bybit).
    pub has_ref: HashSet<Symbol>,
    pub clock_offset_ms: Option<f64>,
    /// Connection tasks; they stop when the shutdown watch turns true.
    _tasks: Vec<JoinHandle<()>>,
    events: mpsc::Receiver<MarketEvent>,
    resync: HashMap<Symbol, mpsc::Sender<OkxPublicCmd>>,
    _unit_cmds: Vec<mpsc::Sender<()>>,
}

impl MarketSource for OkxMarket {
    fn poll(&mut self, _now: Nanos, out: &mut Vec<MarketEvent>) {
        for _ in 0..MAX_PER_POLL {
            match self.events.try_recv() {
                Ok(e) => out.push(e),
                Err(_) => break,
            }
        }
    }
    fn resync(&mut self, inst: InstrumentId) {
        if let Some(tx) = self.resync.get(&inst.symbol) {
            // A full queue means a resync for that connection is already pending.
            if tx.try_send(OkxPublicCmd::Resync(inst.symbol)).is_err() {
                tracing::debug!(inst = %inst.symbol, "resync already queued");
            }
        }
    }
}

/// Pick instruments, map references and start every public connection.
pub async fn start(
    cfg: &Config,
    explicit: &[String],
    count: usize,
    shutdown: watch::Receiver<bool>,
) -> Result<OkxMarket> {
    let http = mm_exchange::http::client()?;
    let okx_cfg = &cfg.venues.okx;
    let okx = OkxRest::new(http.clone(), &okx_cfg.live.rest_url);
    let clock_offset_ms = match okx.server_time().await {
        Ok(c) => {
            info!(
                offset_ms = format!("{:.1}", c.offset_ms),
                rtt_ms = format!("{:.1}", c.rtt_ms),
                "clock vs OKX"
            );
            Some(c.offset_ms)
        }
        Err(e) => {
            warn!(error = %e, "could not read OKX server time");
            None
        }
    };
    let (swaps, _skipped) = okx
        .instruments(InstrumentKind::Swap)
        .await
        .context("OKX SWAP instruments")?
        .value;
    let vols: HashMap<String, f64> = okx
        .tickers(InstrumentKind::Swap)
        .await
        .context("OKX SWAP tickers")?
        .value
        .iter()
        .map(|t| (t.inst_id.clone(), t.vol_usd_24h))
        .collect();
    let mut chosen: Vec<Instrument> = if explicit.is_empty() {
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
        for (i, v) in &sel.chosen {
            info!(inst = %i.id.symbol, vol_24h_musd = format!("{:.1}", v / 1e6), "selected");
        }
        sel.chosen.into_iter().map(|(i, _)| i).collect()
    } else {
        let mut out = Vec::new();
        for id in explicit {
            match swaps.iter().find(|i| i.id.symbol.as_str() == id) {
                Some(i) => out.push(i.clone()),
                None => bail!("instrument {id} is not a live USDT linear swap on OKX"),
            }
        }
        out
    };
    if chosen.is_empty() {
        bail!("no instrument passed the universe filters");
    }
    // The hedge instrument is subscribed too (never quoted).
    let hedge = &cfg.portfolio.hedge_instrument;
    if !chosen.iter().any(|i| i.id.symbol.as_str() == hedge)
        && let Some(h) = swaps.iter().find(|i| i.id.symbol.as_str() == hedge)
    {
        chosen.push(h.clone());
    }
    let alts: Vec<Instrument> = chosen
        .iter()
        .filter(|i| i.id.symbol.as_str() != hedge)
        .cloned()
        .collect();

    // References: a failure disables that venue for this run, never the engine.
    let ov = |venue: Venue| {
        let pairs = cfg.pairs.overrides.clone();
        move |id: &str| {
            let o = pairs.get(id)?;
            match venue {
                Venue::Binance => o.binance.clone(),
                _ => o.bybit.clone(),
            }
        }
    };
    let mut binance_targets: Vec<RefTarget> = Vec::new();
    if cfg.venues.binance.enabled {
        match tokio::time::timeout(
            Duration::from_secs(10),
            binance::perp_symbols(&http, &cfg.venues.binance.rest_url),
        )
        .await
        {
            Ok(Ok(r)) => binance_targets = build_targets(&alts, &r.value, ov(Venue::Binance)).0,
            Ok(Err(e)) => warn!(error = %e, "Binance reference disabled for this run"),
            Err(_) => warn!("Binance reference disabled: timeout"),
        }
    }
    let mut bybit_targets: Vec<RefTarget> = Vec::new();
    let mut bybit_grids = HashMap::new();
    if cfg.venues.bybit.enabled {
        match tokio::time::timeout(
            Duration::from_secs(10),
            bybit::linear_instruments(&http, &cfg.venues.bybit.rest_url),
        )
        .await
        {
            Ok(Ok(r)) => {
                let avail = r.value.keys().cloned().collect();
                bybit_targets = build_targets(&alts, &avail, ov(Venue::Bybit)).0;
                bybit_grids = r.value;
            }
            Ok(Err(e)) => warn!(error = %e, "Bybit reference disabled for this run"),
            Err(_) => warn!("Bybit reference disabled: timeout"),
        }
    }
    let has_ref: HashSet<Symbol> = binance_targets
        .iter()
        .chain(bybit_targets.iter())
        .map(|t| t.okx.symbol)
        .collect();
    info!(
        pairs = alts.len(),
        binance = binance_targets.len(),
        bybit = bybit_targets.len(),
        "reference mapping (pairs without one quote at a quarter of the limit, wider)"
    );

    let table: Arc<HashMap<Symbol, Instrument>> =
        Arc::new(chosen.iter().map(|i| (i.id.symbol, i.clone())).collect());
    let (ev_tx, ev_rx) = mpsc::channel::<MarketEvent>(EVENT_QUEUE);
    let link = |c: Arc<FeedCounters>| WsLink {
        events: ev_tx.clone(),
        raw: None,
        shutdown: shutdown.clone(),
        counters: c,
    };
    let mut tasks = Vec::new();
    let mut resync = HashMap::new();
    let mut unit_cmds = Vec::new();
    let per_conn = okx_cfg.public_insts_per_conn.max(1);
    let syms: Vec<Symbol> = chosen.iter().map(|i| i.id.symbol).collect();
    for (n, chunk) in syms.chunks(per_conn).enumerate() {
        let name = format!("okx-public-{n}");
        let c = Arc::new(FeedCounters::default());
        let (tx, rx) = mpsc::channel(1024);
        for s in chunk {
            resync.insert(*s, tx.clone());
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
            name,
            venue: Venue::Okx,
            conn_id: u16::try_from(n).unwrap_or(u16::MAX),
            url: okx_cfg.live.ws_public.clone(),
            ping_every: Some(Duration::from_secs(okx_cfg.ws_ping_secs.max(1))),
            idle_timeout: Duration::from_secs(okx_cfg.ws_idle_timeout_secs.max(5)),
            connect_timeout: Duration::from_secs(10),
        };
        tasks.push(tokio::spawn(ws::run(spec, proto, rx, link(c))));
    }
    let ref_spec = |venue: Venue, n: usize, rc: &mm_core::config::RefVenueCfg| WsSpec {
        name: format!("{venue}-{n}"),
        venue,
        conn_id: u16::try_from(n).unwrap_or(u16::MAX),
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
        tasks.push(tokio::spawn(ws::run(spec, proto, rx, link(c))));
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
        tasks.push(tokio::spawn(ws::run(spec, proto, rx, link(c))));
    }
    drop(ev_tx);
    Ok(OkxMarket {
        instruments: chosen,
        has_ref,
        clock_offset_ms,
        _tasks: tasks,
        events: ev_rx,
        resync,
        _unit_cmds: unit_cmds,
    })
}
