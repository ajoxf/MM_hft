//! The trading process. Phase 0: loads and validates configuration and enforces the live
//! gate, then exits. The engine loop (brief §2.1) arrives in Phase 2.

use anyhow::{Context, Result, bail};
use clap::Parser;
use mm_core::config::{Config, Mode};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(version, about = "MM_hft trading engine")]
struct Args {
    /// Directory holding default.yaml, venues.yaml and pairs.yaml.
    #[arg(long, default_value = "config")]
    config: PathBuf,
    /// Validate configuration and exit.
    #[arg(long)]
    check_config: bool,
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
    if cfg.mode == Mode::Record {
        bail!("record mode is served by the mm-recorder binary");
    }
    bail!("the trading engine is not built yet (Status: Phase 0). Use mm-recorder to collect data.")
}
