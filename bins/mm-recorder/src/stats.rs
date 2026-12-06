//! `mm-recorder stats`: replay one OKX instrument's recorded book through the live parser
//! and `mm-book`, then print what the operator needs to judge the book: spread, depth near
//! mid, update rate, trade flow and data quality (gaps, time live).

use anyhow::{Context, Result, bail};
use mm_book::{BookSide, OrderBook, SeqRule};
use mm_core::{Instrument, MarketEvent, Nanos, Symbol, Venue};
use mm_exchange::okx::parse::parse_public;
use mm_exchange::okx::rest::parse_instruments_body;
use mm_storage::tick::{RecordKind, TickReader, list_files};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Newest saved OKX instruments body (any kind) whose file name matches `prefix`.
fn latest_meta(data: &Path, prefix: &str) -> Result<Option<PathBuf>> {
    let meta = data.join("meta");
    let mut found: Vec<PathBuf> = Vec::new();
    if !meta.exists() {
        return Ok(None);
    }
    for day in std::fs::read_dir(&meta)? {
        let day = day?.path();
        if !day.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&day)? {
            let f = f?.path();
            if f.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
            {
                found.push(f);
            }
        }
    }
    found.sort();
    Ok(found.pop())
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

pub fn run(data: &Path, inst: &str, date: Option<&str>, depth_bps: f64) -> Result<()> {
    let sym = Symbol::new(inst).map_err(|e| anyhow::anyhow!("{e}"))?;
    let kind = if inst.ends_with("-SWAP") {
        "SWAP"
    } else {
        "SPOT"
    };
    let meta = latest_meta(data, &format!("okx-instruments-{kind}"))?.with_context(|| {
        format!(
            "no okx-instruments-{kind} snapshot under {}/meta",
            data.display()
        )
    })?;
    let body = std::fs::read_to_string(&meta)?;
    let (all, _) = parse_instruments_body(&body)?;
    let table: HashMap<Symbol, Instrument> = all.into_iter().map(|i| (i.id.symbol, i)).collect();
    let Some(instrument) = table.get(&sym).cloned() else {
        bail!("{inst} not found in {}", meta.display());
    };
    let files = list_files(data, Venue::Okx, date)?;
    if files.is_empty() {
        bail!("no OKX tick files under {}/ticks/okx", data.display());
    }

    let tick = instrument.tick.step_f64();
    let per_lot = instrument.base_per_lot_f64();
    let mut book = OrderBook::new(instrument.id, SeqRule::PrevEquals);
    let mut out: Vec<MarketEvent> = Vec::new();
    let (mut first, mut last) = (Nanos(i64::MAX), Nanos(i64::MIN));
    let (mut updates, mut gaps, mut parse_errs, mut truncated) = (0u64, 0u64, 0u64, 0u64);
    let (mut trades, mut trade_usd, mut buy_usd) = (0u64, 0.0f64, 0.0f64);
    let (mut spreads, mut depth_bid, mut depth_ask) = (Vec::new(), Vec::new(), Vec::new());
    let (mut next_sample, mut samples_total, mut samples_live) = (Nanos(0), 0u64, 0u64);
    let mut lat_ms: Vec<f64> = Vec::new();

    for f in &files {
        for rec in TickReader::open(f)? {
            let rec = match rec {
                Ok(r) => r,
                Err(e) => {
                    truncated += 1;
                    eprintln!("note: {}: {e}", f.display());
                    break;
                }
            };
            if rec.kind != RecordKind::WsText {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&rec.payload) else {
                parse_errs += 1;
                continue;
            };
            // Cheap prefilter: most frames are other instruments.
            if !text.contains(inst) {
                continue;
            }
            out.clear();
            if parse_public(text, rec.recv, &table, &mut out).is_err() {
                parse_errs += 1;
                continue;
            }
            for ev in &out {
                match ev {
                    MarketEvent::Book(u) if u.inst.symbol == sym => {
                        first = first.min(u.recv_ts);
                        last = last.max(u.recv_ts);
                        updates += 1;
                        lat_ms.push((u.recv_ts.0 - u.exch_ts.0) as f64 / 1e6);
                        if let Err(e) = book.apply(u)
                            && e.is_fatal()
                            && e != mm_book::BookError::NotLive
                        {
                            gaps += 1;
                        }
                        // One sample per second of receive time.
                        while next_sample <= u.recv_ts {
                            if next_sample.0 == 0 {
                                next_sample = u.recv_ts;
                            }
                            samples_total += 1;
                            if let Some(s) = book.spread_bps() {
                                samples_live += 1;
                                spreads.push(s);
                                let usd = |side| {
                                    book.notional_within_bps(side, depth_bps).unwrap_or(0.0)
                                        * tick
                                        * per_lot
                                };
                                depth_bid.push(usd(BookSide::Bid));
                                depth_ask.push(usd(BookSide::Ask));
                            }
                            next_sample = Nanos(next_sample.0 + 1_000_000_000);
                        }
                    }
                    MarketEvent::Trade(t) if t.inst.symbol == sym => {
                        trades += 1;
                        let usd = instrument.notional(t.px, t.qty);
                        trade_usd += usd;
                        if t.taker_side == mm_core::Side::Buy {
                            buy_usd += usd;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if updates == 0 {
        bail!("no book updates for {inst} in {} file(s)", files.len());
    }
    for v in [&mut spreads, &mut depth_bid, &mut depth_ask, &mut lat_ms] {
        v.sort_by(f64::total_cmp);
    }
    let hours = (last.0 - first.0) as f64 / 3.6e12;
    println!(
        "{inst}  ({} file(s), {} → {}, {:.2} h)",
        files.len(),
        first,
        last,
        hours
    );
    println!(
        "  tick {}  base/lot {}  instruments snapshot {}",
        instrument.tick.step(),
        per_lot,
        meta.display()
    );
    println!(
        "  book updates      {updates}  ({:.1}/s)",
        updates as f64 / (hours * 3600.0).max(1e-9)
    );
    println!(
        "  spread bps        p10 {:.2}  p50 {:.2}  p90 {:.2}  p99 {:.2}",
        pct(&spreads, 0.10),
        pct(&spreads, 0.5),
        pct(&spreads, 0.9),
        pct(&spreads, 0.99)
    );
    println!(
        "  depth ±{depth_bps} bps  bid p50 ${:.0} (p10 ${:.0})   ask p50 ${:.0} (p10 ${:.0})",
        pct(&depth_bid, 0.5),
        pct(&depth_bid, 0.1),
        pct(&depth_ask, 0.5),
        pct(&depth_ask, 0.1)
    );
    println!(
        "  trades            {trades}  ${:.0}  ({:.0}% taker buys)  ~${:.0}/h",
        trade_usd,
        100.0 * buy_usd / trade_usd.max(1e-9),
        trade_usd / hours.max(1e-9)
    );
    println!(
        "  exch→recv ms      p50 {:.1}  p99 {:.1}  (includes clock offset)",
        pct(&lat_ms, 0.5),
        pct(&lat_ms, 0.99)
    );
    println!(
        "  data quality      gaps/crossed {gaps}  parse errors {parse_errs}  truncated files {truncated}  book live {:.1}% of seconds",
        100.0 * samples_live as f64 / samples_total.max(1) as f64
    );
    Ok(())
}
