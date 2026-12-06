//! SQLite (WAL mode) journals. One writer thread owns the connection and commits in batches;
//! the engine hands it records through a bounded channel and never waits on disk.
//!
//! Tables: `runs`, `orders` (every order the engine sent), `fills` (with markouts filled in as
//! they resolve), `round_trips`, `risk_events`, `pnl_points` (one a minute per run, for daily
//! P&L and Sharpe), `config_history`, `scanner_scores`, `ai_insights`.

use mm_analytics::{FillRecord, RoundTrip};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY, source TEXT NOT NULL, started_ns INTEGER NOT NULL,
  last_ns INTEGER NOT NULL, final_net REAL NOT NULL DEFAULT 0, config_json TEXT);
CREATE TABLE IF NOT EXISTS orders (
  cl_ord_id TEXT PRIMARY KEY, run_id INTEGER, ts_ns INTEGER NOT NULL, source TEXT NOT NULL,
  inst TEXT NOT NULL, side TEXT NOT NULL, ord_type TEXT NOT NULL, px REAL, qty_lots INTEGER NOT NULL,
  reduce_only INTEGER NOT NULL, reason TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS fills (
  id INTEGER PRIMARY KEY, run_id INTEGER, ts_ns INTEGER NOT NULL, exch_ts_ns INTEGER, source TEXT NOT NULL,
  venue TEXT, inst TEXT NOT NULL, side TEXT NOT NULL, px REAL NOT NULL, qty_base REAL NOT NULL,
  notional REAL NOT NULL, liquidity TEXT NOT NULL, fee REAL NOT NULL, reason TEXT NOT NULL,
  mid REAL, fair_value REAL, edge_bps REAL, edge_fv_bps REAL, inv_before REAL, inv_after REAL,
  regime TEXT, quote_age_ms REAL, ack_us INTEGER, cl_ord_id TEXT,
  m0 REAL, m1 REAL, m2 REAL, m3 REAL, m4 REAL);
CREATE INDEX IF NOT EXISTS fills_ts ON fills(source, ts_ns);
CREATE TABLE IF NOT EXISTS round_trips (
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER, source TEXT NOT NULL, opened_ns INTEGER NOT NULL,
  closed_ns INTEGER NOT NULL, inst TEXT NOT NULL, side TEXT NOT NULL, qty_base REAL, entry_vwap REAL,
  exit_vwap REAL, hold_ms REAL, gross REAL, fees REAL, net REAL, net_bps REAL, exit_reason TEXT, fills INTEGER);
CREATE INDEX IF NOT EXISTS rt_ts ON round_trips(source, closed_ns);
CREATE TABLE IF NOT EXISTS risk_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id INTEGER, ts_ns INTEGER NOT NULL, source TEXT,
  severity TEXT, trigger TEXT, scope TEXT, message TEXT, action TEXT);
CREATE TABLE IF NOT EXISTS pnl_points (
  run_id INTEGER NOT NULL, ts_ns INTEGER NOT NULL, source TEXT NOT NULL, net REAL NOT NULL,
  spread_income REAL NOT NULL, equity REAL NOT NULL);
CREATE INDEX IF NOT EXISTS pnl_ts ON pnl_points(source, ts_ns);
CREATE TABLE IF NOT EXISTS config_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ns INTEGER NOT NULL, key TEXT NOT NULL, old_value TEXT,
  new_value TEXT, applied_by TEXT, reason TEXT, reverted INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS scanner_scores (
  ts_ns INTEGER NOT NULL, inst TEXT NOT NULL, score REAL, components TEXT);
CREATE TABLE IF NOT EXISTS ai_insights (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ns INTEGER NOT NULL, kind TEXT NOT NULL, confidence REAL,
  finding TEXT, recommendation TEXT, applicable INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'new',
  payload TEXT);
";

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("sqlite: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("journal writer is gone")]
    Closed,
}

#[derive(Clone, Debug, Serialize)]
pub struct RiskRow {
    pub ts_ns: i64,
    pub severity: String,
    pub trigger: String,
    pub scope: String,
    pub message: String,
    pub action: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct OrderRow {
    pub cl_ord_id: String,
    pub ts_ns: i64,
    pub inst: String,
    pub side: String,
    pub ord_type: String,
    pub px: Option<f64>,
    pub qty_lots: i64,
    pub reduce_only: bool,
    pub reason: String,
}

/// One record for the writer.
#[derive(Clone, Debug)]
pub enum JournalMsg {
    Order(Box<OrderRow>),
    Fill(Box<FillRecord>),
    Markout {
        fill_id: u64,
        horizon: usize,
        bps: f64,
    },
    RoundTrip(Box<RoundTrip>),
    Risk(RiskRow),
    Pnl {
        ts_ns: i64,
        net: f64,
        spread_income: f64,
        equity: f64,
    },
    Scanner {
        ts_ns: i64,
        inst: String,
        score: f64,
        components: String,
    },
    Flush,
}

pub fn open(path: &Path) -> Result<Connection, JournalError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let c = Connection::open(path)?;
    c.execute_batch(SCHEMA)?;
    c.busy_timeout(Duration::from_secs(2))?;
    Ok(c)
}

/// Read-only connection for the monitor (never blocks the writer for long).
pub fn open_read(path: &Path) -> Result<Connection, JournalError> {
    let c = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_secs(2))?;
    Ok(c)
}

/// Net P&L of earlier runs of `source` (for the cumulative loss budget).
pub fn carried_pnl(c: &Connection, source: &str) -> Result<f64, JournalError> {
    Ok(c.query_row(
        "SELECT COALESCE(SUM(final_net), 0) FROM runs WHERE source = ?1",
        params![source],
        |r| r.get(0),
    )?)
}

/// Handle for the engine: bounded, non-blocking.
#[derive(Clone)]
pub struct JournalTx {
    tx: SyncSender<JournalMsg>,
}

impl JournalTx {
    /// Never blocks. A full queue returns the message so the caller can retry next tick.
    // Handing the message back (not dropping it) is the point; it is moved, not copied.
    #[allow(clippy::result_large_err)]
    pub fn try_send(&self, m: JournalMsg) -> Result<(), JournalMsg> {
        match self.tx.try_send(m) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(m)) | Err(TrySendError::Disconnected(m)) => Err(m),
        }
    }
}

pub struct JournalWriter {
    pub path: PathBuf,
    pub run_id: i64,
    handle: Option<JoinHandle<Result<(), JournalError>>>,
}

impl JournalWriter {
    /// Open the database, register a run and start the writer thread.
    pub fn start(
        path: &Path,
        source: &str,
        started_ns: i64,
        config_json: &str,
        capacity: usize,
    ) -> Result<(JournalWriter, JournalTx), JournalError> {
        let c = open(path)?;
        c.execute(
            "INSERT INTO runs (source, started_ns, last_ns, config_json) VALUES (?1, ?2, ?2, ?3)",
            params![source, started_ns, config_json],
        )?;
        let run_id = c.last_insert_rowid();
        let (tx, rx) = sync_channel(capacity.max(16));
        let src = source.to_owned();
        let handle = std::thread::Builder::new()
            .name("journal".into())
            .spawn(move || writer_loop(c, rx, run_id, &src))?;
        Ok((
            JournalWriter {
                path: path.to_owned(),
                run_id,
                handle: Some(handle),
            },
            JournalTx { tx },
        ))
    }

    /// Wait for the writer to drain after every `JournalTx` is dropped.
    pub fn join(mut self) -> Result<(), JournalError> {
        match self.handle.take().map(|h| h.join()) {
            Some(Ok(r)) => r,
            Some(Err(_)) => Err(JournalError::Closed),
            None => Ok(()),
        }
    }
}

fn writer_loop(
    mut c: Connection,
    rx: Receiver<JournalMsg>,
    run_id: i64,
    source: &str,
) -> Result<(), JournalError> {
    let mut batch: Vec<JournalMsg> = Vec::with_capacity(1024);
    loop {
        let first = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) => Some(m),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                write_batch(&mut c, &batch, run_id, source)?;
                return Ok(());
            }
        };
        batch.extend(first);
        let deadline = Instant::now() + Duration::from_millis(200);
        while batch.len() < 4096 && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(m) => batch.push(m),
                Err(_) => break,
            }
        }
        if !batch.is_empty() {
            if let Err(e) = write_batch(&mut c, &batch, run_id, source) {
                tracing::error!(error = %e, n = batch.len(), "journal batch failed; retrying next cycle");
                if batch.len() > 100_000 {
                    // Never grow without bound: drop the oldest half and say so.
                    tracing::error!("journal backlog too large; dropping oldest records");
                    batch.drain(..batch.len() / 2);
                }
                continue;
            }
            batch.clear();
        }
    }
}

fn write_batch(
    c: &mut Connection,
    batch: &[JournalMsg],
    run_id: i64,
    source: &str,
) -> Result<(), JournalError> {
    if batch.is_empty() {
        return Ok(());
    }
    let tx = c.transaction()?;
    for m in batch {
        match m {
            JournalMsg::Order(o) => {
                tx.execute(
                    "INSERT OR IGNORE INTO orders VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    params![
                        o.cl_ord_id,
                        run_id,
                        o.ts_ns,
                        source,
                        o.inst,
                        o.side,
                        o.ord_type,
                        o.px,
                        o.qty_lots,
                        o.reduce_only as i64,
                        o.reason
                    ],
                )?;
            }
            JournalMsg::Fill(f) => {
                tx.execute(
                    "INSERT OR REPLACE INTO fills VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,NULL,NULL,NULL,NULL,NULL)",
                    params![
                        f.id as i64,
                        run_id,
                        f.ts_ns,
                        f.exch_ts_ns,
                        f.source,
                        f.venue,
                        f.inst,
                        f.side.as_str(),
                        f.px,
                        f.qty_base,
                        f.notional,
                        format!("{:?}", f.liquidity).to_lowercase(),
                        f.fee,
                        format!("{:?}", f.reason).to_lowercase(),
                        f.mid_at_fill,
                        f.fair_value,
                        f.edge_bps,
                        f.edge_fv_bps,
                        f.inv_before,
                        f.inv_after,
                        f.regime,
                        f.quote_age_ms,
                        f.ack_latency_us.map(|v| v as i64),
                        f.cl_ord_id
                    ],
                )?;
            }
            JournalMsg::Markout {
                fill_id,
                horizon,
                bps,
            } => {
                let col = match horizon {
                    0 => "m0",
                    1 => "m1",
                    2 => "m2",
                    3 => "m3",
                    _ => "m4",
                };
                tx.execute(
                    &format!("UPDATE fills SET {col} = ?1 WHERE id = ?2"),
                    params![bps, *fill_id as i64],
                )?;
            }
            JournalMsg::RoundTrip(r) => {
                tx.execute(
                    "INSERT INTO round_trips (run_id, source, opened_ns, closed_ns, inst, side, qty_base, entry_vwap, exit_vwap, hold_ms, gross, fees, net, net_bps, exit_reason, fills) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                    params![
                        run_id, source, r.opened_ns, r.closed_ns, r.inst, r.side.as_str(), r.qty_base,
                        r.entry_vwap, r.exit_vwap, r.hold_ms, r.gross, r.fees, r.net, r.net_bps,
                        r.exit_reason, r.fills
                    ],
                )?;
            }
            JournalMsg::Risk(e) => {
                tx.execute(
                    "INSERT INTO risk_events (run_id, ts_ns, source, severity, trigger, scope, message, action) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![run_id, e.ts_ns, source, e.severity, e.trigger, e.scope, e.message, e.action],
                )?;
            }
            JournalMsg::Pnl {
                ts_ns,
                net,
                spread_income,
                equity,
            } => {
                tx.execute(
                    "INSERT INTO pnl_points VALUES (?1,?2,?3,?4,?5,?6)",
                    params![run_id, ts_ns, source, net, spread_income, equity],
                )?;
                tx.execute(
                    "UPDATE runs SET last_ns = ?1, final_net = ?2 WHERE id = ?3",
                    params![ts_ns, net, run_id],
                )?;
            }
            JournalMsg::Scanner {
                ts_ns,
                inst,
                score,
                components,
            } => {
                tx.execute(
                    "INSERT INTO scanner_scores VALUES (?1,?2,?3,?4)",
                    params![ts_ns, inst, score, components],
                )?;
            }
            JournalMsg::Flush => {}
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests_support {
    use mm_analytics::FillRecord;
    use mm_core::{Liquidity, OrderReason, Side};

    pub(crate) fn fill(id: u64, ts: i64, inst: &str, side: Side) -> FillRecord {
        FillRecord {
            id,
            ts_ns: ts,
            exch_ts_ns: ts,
            source: "paper".into(),
            venue: "okx".into(),
            inst: inst.into(),
            side,
            px: 1.0,
            qty_base: 100.0,
            notional: 100.0,
            liquidity: Liquidity::Maker,
            fee: 0.008,
            reason: OrderReason::Quote,
            mid_at_fill: 1.0003,
            fair_value: 1.0003,
            edge_bps: 3.0,
            edge_fv_bps: 3.0,
            inv_before: 0.0,
            inv_after: 100.0,
            regime: "CALM".into(),
            quote_age_ms: 1000.0,
            ack_latency_us: Some(8000),
            cl_ord_id: format!("x{id}"),
            markouts: vec![None; 5],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::tests_support::fill;
    use mm_core::Side;

    #[test]
    fn writes_and_carries() {
        let dir = std::env::temp_dir().join(format!("mmj-{}", std::process::id()));
        let path = dir.join("j.sqlite");
        let (w, tx) = JournalWriter::start(&path, "paper", 1, "{}", 64).unwrap();
        tx.try_send(JournalMsg::Fill(Box::new(fill(1, 10, "A", Side::Buy))))
            .unwrap();
        tx.try_send(JournalMsg::Markout {
            fill_id: 1,
            horizon: 2,
            bps: -1.5,
        })
        .unwrap();
        tx.try_send(JournalMsg::Pnl {
            ts_ns: 20,
            net: -12.5,
            spread_income: 1.0,
            equity: 1.0,
        })
        .unwrap();
        drop(tx);
        w.join().unwrap();
        let c = open(&path).unwrap();
        let m2: f64 = c
            .query_row("SELECT m2 FROM fills WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(m2, -1.5);
        assert_eq!(carried_pnl(&c, "paper").unwrap(), -12.5);
        assert_eq!(carried_pnl(&c, "live").unwrap(), 0.0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
