//! `mm-recorder`: records public market data from day 1 (brief §6 Phase 1 step 3).
//!
//! * `record`: OKX books + trades for ~50 candidate perps, plus Binance and Bybit reference
//!   top-of-book and trades for the same assets, written raw to hourly zstd tick files.
//! * `stats`: replay one instrument's recorded OKX book through the live parser and
//!   `mm-book`, and print spread, depth and update-rate statistics for review.

mod record;
mod stats;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(version, about = "MM_hft market-data recorder")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Record live public data until Ctrl-C / SIGTERM.
    Record {
        /// Directory with default.yaml, venues.yaml, pairs.yaml.
        #[arg(long, default_value = "config")]
        config: PathBuf,
        /// Override the data directory from config.
        #[arg(long)]
        data: Option<PathBuf>,
        /// Explicit OKX instIds (comma-separated); overrides pairs.yaml and auto-selection.
        #[arg(long, value_delimiter = ',')]
        inst: Vec<String>,
        /// Number of auto-selected instruments (overrides pairs.yaml recorder.auto_count).
        #[arg(long)]
        count: Option<usize>,
        /// Stop after this many seconds (smoke tests). Default: run until signalled.
        #[arg(long)]
        duration_secs: Option<u64>,
    },
    /// Summarise one instrument's recorded OKX book.
    Stats {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        /// OKX instId, e.g. ARB-USDT-SWAP.
        #[arg(long)]
        inst: String,
        /// UTC date YYYY-MM-DD; default: all recorded dates.
        #[arg(long)]
        date: Option<String>,
        /// Depth band around mid, in bps.
        #[arg(long, default_value_t = 10.0)]
        depth_bps: f64,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Record {
            config,
            data,
            inst,
            count,
            duration_secs,
        } => record::run(record::RecordArgs {
            config,
            data,
            inst,
            count,
            duration_secs,
        }),
        Cmd::Stats {
            data,
            inst,
            date,
            depth_bps,
        } => stats::run(&data, &inst, date.as_deref(), depth_bps),
    }
}
