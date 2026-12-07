//! Typed configuration loaded from `config/default.yaml`, `config/venues.yaml` and
//! `config/pairs.yaml`, overridable by environment variables.
//!
//! Environment overrides use `MM__` + a `__`-separated path, e.g.
//! `MM__risk__pair_inventory_usd=4000` or `MM__venues__okx__ws_public=wss://…`. Values are
//! parsed as YAML scalars. Unknown keys anywhere are an error, so a typo cannot silently
//! leave a risk limit at its default.
//!
//! Credentials are never part of this struct (guardrail §8.1): they live only in `.env`.

use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_yaml::Error,
    },
    #[error("environment override {key}: {reason}")]
    Override { key: String, reason: String },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Record public data only; never sends orders.
    Record,
    /// Full engine against live data with simulated fills (or OKX demo with demo keys).
    Paper,
    /// Real orders with real money. Also needs `MM_LIVE_CONFIRM=yes` (guardrail §8.3).
    Live,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub capital_usd: f64,
    pub universe: UniverseCfg,
    pub quoting: QuotingCfg,
    pub fair_value: FairValueCfg,
    pub regimes: RegimesCfg,
    pub hedging: HedgingCfg,
    pub risk: RiskCfg,
    pub portfolio: PortfolioCfg,
    pub analytics: AnalyticsCfg,
    pub monitor: MonitorCfg,
    pub ai: AiCfg,
    pub recorder: RecorderCfg,
    pub engine: EngineCfg,
    pub sim: SimCfg,
    pub venues: VenuesCfg,
    pub pairs: PairsCfg,
    #[serde(default)]
    pub early_warning: EarlyWarningCfg,
}

/// Early warning (optional, off by default): pull the side of our quotes that is about to be run
/// over, for `hold_ms`. Two triggers: a fast move in a leader (BTC/ETH) and a one-sided burst of
/// aggressive trades in the pair itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EarlyWarningCfg {
    pub enabled: bool,
    /// OKX instIds whose fast moves warn every quoted pair (e.g. BTC-USDT-SWAP).
    pub leaders: Vec<String>,
    pub leader_window_ms: u64,
    pub leader_move_bps: f64,
    /// The trade-burst trigger can be switched off on its own (leader trigger only).
    #[serde(default = "yes")]
    pub burst_enabled: bool,
    pub burst_window_ms: u64,
    /// Burst: one side's aggressive flow rate over the window ≥ this multiple of the pair's
    /// normal (5-minute) trading rate.
    pub burst_mult: f64,
    pub burst_min_usd: f64,
    /// ...and that side is at least this share of the window's aggressive flow.
    pub burst_side_share: f64,
    pub hold_ms: u64,
}

fn yes() -> bool {
    true
}

impl Default for EarlyWarningCfg {
    fn default() -> Self {
        EarlyWarningCfg {
            enabled: false,
            leaders: vec!["BTC-USDT-SWAP".into(), "ETH-USDT-SWAP".into()],
            leader_window_ms: 1000,
            leader_move_bps: 5.0,
            burst_enabled: true,
            burst_window_ms: 500,
            burst_mult: 12.0,
            burst_min_usd: 30_000.0,
            burst_side_share: 0.85,
            hold_ms: 1500,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniverseCfg {
    pub max_pairs: usize,
    pub min_volume_24h_usd: f64,
    pub max_volume_24h_usd: f64,
    pub majors_denylist_top_n: usize,
    /// `alts` (default): mid-cap alts only, majors denied. `majors`: the most liquid swaps only
    /// (an explicit operator choice; the alt band and denylist do not apply).
    #[serde(default)]
    pub mode: UniverseMode,
    /// In `majors` mode: how many of the most liquid swaps (stablecoins and the hedge excluded).
    #[serde(default = "default_majors_count")]
    pub majors_count: usize,
}

fn default_majors_count() -> usize {
    10
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UniverseMode {
    #[default]
    Alts,
    Majors,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotingCfg {
    pub quote_size_usd: f64,
    pub gamma: f64,
    pub tau_secs: f64,
    pub k_sigma: f64,
    pub k_tox: f64,
    pub min_edge_bps: f64,
    pub levels: usize,
    pub level_spacing_bps: f64,
    pub size_ladder: Vec<f64>,
    pub requote_frac_of_half_spread: f64,
    pub inventory_pull_frac: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FairValueCfg {
    pub ref_weight: f64,
    pub basis_halflife_secs: f64,
    pub vol_halflife_secs: f64,
    pub ref_stale_ms: u64,
    pub max_divergence_frac: f64,
    pub no_ref_spread_mult: f64,
    /// Inventory-limit fraction for pairs with no reference venue (§5.3 default 0.25).
    #[serde(default = "default_no_ref_limit_frac")]
    pub no_ref_limit_frac: f64,
}

fn default_no_ref_limit_frac() -> f64 {
    0.25
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioCfg {
    pub net_alt_delta_frac: f64,
    pub hedge_instrument: String,
    pub default_beta: f64,
    pub stress_move_frac: f64,
    pub stress_single_gap_frac: f64,
    pub stress_warn_frac: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineCfg {
    pub strategy_tag: String,
    pub timer_ms: u64,
    pub reconcile_secs: u64,
    pub cancel_all_after_secs: u64,
    pub order_error_rate_max: f64,
    pub venue_pause_secs: u64,
    pub ack_timeouts_max: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimCfg {
    pub latency_ms: f64,
    pub seed: u64,
    pub synthetic: SyntheticCfg,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticCfg {
    pub pairs: usize,
    pub start_price: f64,
    pub vol_bps_per_sqrt_s: f64,
    pub spread_ticks: i64,
    pub taker_rate_per_s: f64,
    pub taker_size_usd: f64,
    pub informed_frac: f64,
    pub local_lag_ms: f64,
    pub step_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegimesCfg {
    pub elevated_vol_percentile: f64,
    pub elevated_spread_mult: f64,
    pub extreme_gap_sigmas: f64,
    pub cooloff_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HedgingCfg {
    pub passive_at_frac: f64,
    pub aggressive_at_frac: f64,
    pub max_inventory_age_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskCfg {
    pub max_order_frac: f64,
    pub pair_inventory_usd: f64,
    pub max_leverage: f64,
    pub loss_budget_frac: f64,
    pub gross_inventory_frac: f64,
    pub pair_daily_loss_frac: f64,
    pub desk_daily_loss_frac: f64,
    pub max_drawdown_frac: f64,
    pub venue_capital_frac: f64,
    pub stale_book_ms: u64,
    pub max_ack_ms: u64,
    pub max_clock_offset_ms: u64,
    pub warn_clock_offset_ms: u64,
    /// Per-pair auto-drop: after this many maker fills since the pair was (re)enabled…
    pub auto_drop_min_fills: u32,
    /// …drop it when 5 s adverse selection exceeds this multiple of its spread income.
    pub auto_drop_markout_ratio: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsCfg {
    pub markout_horizons_ms: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorCfg {
    pub bind: SocketAddr,
    pub snapshot_hz: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiCfg {
    pub model: String,
    pub analyze_every_round_trips: u32,
    pub health_check_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecorderCfg {
    pub data_dir: PathBuf,
    pub flush_secs: u64,
    pub flush_bytes: usize,
    pub zstd_level: i32,
    pub stats_log_secs: u64,
}

// ---------------------------------------------------------------- venues.yaml

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenuesCfg {
    pub okx: OkxCfg,
    pub binance: RefVenueCfg,
    pub bybit: RefVenueCfg,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OkxEndpoints {
    pub rest_url: String,
    pub ws_public: String,
    pub ws_private: String,
    pub ws_business: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeePair {
    pub maker_bps: f64,
    pub taker_bps: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OkxFees {
    pub vip_tier: u32,
    pub swap: FeePair,
    pub spot: FeePair,
    /// Thresholds are published in this currency (AED on okx.com/en-ae).
    pub tier_currency: String,
    /// Units of `tier_currency` per USD.
    pub tier_fx_per_usd: f64,
    /// Futures (swap) VIP ladder, ascending.
    pub swap_tiers: Vec<FeeTier>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeTier {
    pub tier: u32,
    /// Asset balance threshold, in `tier_currency`.
    pub assets: f64,
    /// 30-day volume threshold, in `tier_currency`.
    pub volume_30d: f64,
    pub maker_bps: f64,
    pub taker_bps: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateRule {
    pub requests: u32,
    pub window_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OkxRateLimits {
    pub order_per_inst: RateRule,
    pub batch_orders_per_inst: RateRule,
    pub max_batch_size: u32,
    pub subaccount_orders: RateRule,
    pub ws_subscribe_per_hour: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OkxCfg {
    pub verified_on: String,
    pub live: OkxEndpoints,
    pub demo: OkxEndpoints,
    pub fees: OkxFees,
    pub rate_limits: OkxRateLimits,
    pub ws_ping_secs: u64,
    pub ws_idle_timeout_secs: u64,
    pub public_insts_per_conn: usize,
    pub books_channel: String,
    pub trades_channel: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefVenueCfg {
    pub verified_on: String,
    pub enabled: bool,
    pub rest_url: String,
    pub ws_public: String,
    pub ws_ping_secs: u64,
    pub ws_idle_timeout_secs: u64,
    pub max_streams_per_conn: usize,
    pub max_args_per_subscribe: usize,
    /// Expected one-way latency from Tokyo, used to weight this venue in fair value.
    pub expected_latency_ms: f64,
    /// Require consecutive book update ids (Bybit `u`). See docs before turning off.
    pub strict_seq: bool,
}

// ---------------------------------------------------------------- pairs.yaml

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefOverride {
    pub symbol: String,
    /// Reference price = OKX price × price_mult (e.g. 1000 for `1000PEPEUSDT`).
    pub price_mult: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairOverride {
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub pair_inventory_usd: Option<f64>,
    #[serde(default)]
    pub binance: Option<RefOverride>,
    #[serde(default)]
    pub bybit: Option<RefOverride>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecorderPairsCfg {
    /// Explicit OKX instIds. Empty = auto-select by the universe rules.
    pub instruments: Vec<String>,
    pub auto_count: usize,
    pub include_spot: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairsCfg {
    /// Base assets never quoted regardless of volume ranking.
    pub majors_denylist: Vec<String>,
    /// Established large caps eligible in `universe.mode: majors` (never meme or trending
    /// tokens, never stablecoins).
    #[serde(default)]
    pub majors_allowlist: Vec<String>,
    #[serde(default)]
    pub overrides: std::collections::BTreeMap<String, PairOverride>,
    pub recorder: RecorderPairsCfg,
}

// ---------------------------------------------------------------- loading

/// False for NaN as well as for ≤ 0.
fn positive(v: f64) -> bool {
    v > 0.0
}

fn read_yaml(path: &Path) -> Result<Value, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })?;
    serde_yaml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_owned(),
        source,
    })
}

fn apply_override(root: &mut Value, key: &str, raw: &str) -> Result<(), ConfigError> {
    let path: Vec<&str> = key.split("__").filter(|s| !s.is_empty()).collect();
    let err = |reason: &str| ConfigError::Override {
        key: key.to_owned(),
        reason: reason.to_owned(),
    };
    let Some((last, parents)) = path.split_last() else {
        return Err(err("empty path"));
    };
    let mut node = root;
    for p in parents {
        node = node
            .get_mut(*p)
            .ok_or_else(|| err(&format!("no section '{p}'")))?;
    }
    let map = node
        .as_mapping_mut()
        .ok_or_else(|| err("parent is not a mapping"))?;
    let k = Value::String((*last).to_owned());
    if !map.contains_key(&k) {
        return Err(err(&format!("no key '{last}'")));
    }
    let v: Value = serde_yaml::from_str(raw).map_err(|e| err(&e.to_string()))?;
    map.insert(k, v);
    Ok(())
}

impl Config {
    /// Load the three files from `dir`, apply `MM__…` overrides from `env`, then validate.
    pub fn load<I>(dir: &Path, env: I) -> Result<Config, ConfigError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut root = read_yaml(&dir.join("default.yaml"))?;
        let venues = read_yaml(&dir.join("venues.yaml"))?;
        let pairs = read_yaml(&dir.join("pairs.yaml"))?;
        let map = root
            .as_mapping_mut()
            .ok_or_else(|| ConfigError::Invalid("default.yaml must be a mapping".into()))?;
        map.insert(Value::String("venues".into()), venues);
        map.insert(Value::String("pairs".into()), pairs);
        let mut overrides: Vec<(String, String)> = env
            .into_iter()
            .filter_map(|(k, v)| k.strip_prefix("MM__").map(|p| (p.to_owned(), v)))
            .collect();
        overrides.sort();
        for (k, v) in &overrides {
            apply_override(&mut root, k, v)?;
        }
        let cfg: Config = serde_yaml::from_value(root).map_err(|source| ConfigError::Parse {
            path: dir.to_owned(),
            source,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Sanity checks that turn a bad edit into a refusal to start rather than a bad trade.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut errs: Vec<String> = Vec::new();
        fn frac(errs: &mut Vec<String>, name: &str, v: f64) {
            if !(v > 0.0 && v <= 1.0) {
                errs.push(format!("{name} must be in (0, 1], got {v}"));
            }
        }
        let r = &self.risk;
        frac(&mut errs, "risk.max_order_frac", r.max_order_frac);
        frac(&mut errs, "risk.loss_budget_frac", r.loss_budget_frac);
        frac(
            &mut errs,
            "risk.gross_inventory_frac",
            r.gross_inventory_frac,
        );
        frac(
            &mut errs,
            "risk.pair_daily_loss_frac",
            r.pair_daily_loss_frac,
        );
        frac(
            &mut errs,
            "risk.desk_daily_loss_frac",
            r.desk_daily_loss_frac,
        );
        frac(&mut errs, "risk.max_drawdown_frac", r.max_drawdown_frac);
        frac(&mut errs, "risk.venue_capital_frac", r.venue_capital_frac);
        frac(
            &mut errs,
            "quoting.inventory_pull_frac",
            self.quoting.inventory_pull_frac,
        );
        frac(
            &mut errs,
            "quoting.requote_frac_of_half_spread",
            self.quoting.requote_frac_of_half_spread,
        );
        frac(
            &mut errs,
            "hedging.passive_at_frac",
            self.hedging.passive_at_frac,
        );
        frac(
            &mut errs,
            "hedging.aggressive_at_frac",
            self.hedging.aggressive_at_frac,
        );
        frac(
            &mut errs,
            "regimes.elevated_vol_percentile",
            self.regimes.elevated_vol_percentile,
        );

        if !positive(self.capital_usd) {
            errs.push("capital_usd must be positive".into());
        }
        if !(r.max_leverage > 0.0 && r.max_leverage <= 3.0) {
            errs.push(format!(
                "risk.max_leverage must be in (0, 3] (brief §0.2 #6), got {}",
                r.max_leverage
            ));
        }
        if r.pair_inventory_usd <= 0.0 {
            errs.push("risk.pair_inventory_usd must be positive".into());
        }
        if r.pair_daily_loss_frac > r.desk_daily_loss_frac {
            errs.push("risk.pair_daily_loss_frac must not exceed desk_daily_loss_frac".into());
        }
        if r.desk_daily_loss_frac > r.max_drawdown_frac {
            errs.push("risk.desk_daily_loss_frac must not exceed max_drawdown_frac".into());
        }
        if r.max_clock_offset_ms > 1000 || r.warn_clock_offset_ms > r.max_clock_offset_ms {
            errs.push("risk clock offsets: need warn ≤ max ≤ 1000 ms".into());
        }
        if r.auto_drop_min_fills == 0
            || !(r.auto_drop_markout_ratio > 0.0 && r.auto_drop_markout_ratio <= 3.0)
        {
            errs.push(
                "risk.auto_drop_min_fills must be > 0 and auto_drop_markout_ratio in (0, 3]".into(),
            );
        }
        if self.hedging.passive_at_frac >= self.hedging.aggressive_at_frac {
            errs.push("hedging.passive_at_frac must be below aggressive_at_frac".into());
        }
        let q = &self.quoting;
        if !(1..=5).contains(&q.levels) {
            errs.push(format!("quoting.levels must be 1–5, got {}", q.levels));
        }
        if q.size_ladder.len() != q.levels {
            errs.push("quoting.size_ladder must have one entry per level".into());
        }
        if q.size_ladder.iter().any(|m| !positive(*m)) {
            errs.push("quoting.size_ladder entries must be positive".into());
        }
        if q.gamma < 0.0 || q.k_sigma < 0.0 || q.k_tox < 0.0 || q.min_edge_bps < 0.0 {
            errs.push("quoting gamma/k_sigma/k_tox/min_edge_bps must be ≥ 0".into());
        }
        if !positive(q.quote_size_usd) {
            errs.push("quoting.quote_size_usd must be positive".into());
        }
        let fv = &self.fair_value;
        if !(0.0..=1.0).contains(&fv.ref_weight) {
            errs.push("fair_value.ref_weight must be in [0, 1]".into());
        }
        if !positive(fv.basis_halflife_secs) || !positive(fv.vol_halflife_secs) {
            errs.push("fair_value half-lives must be positive".into());
        }
        if !(fv.max_divergence_frac > 0.0 && fv.max_divergence_frac < 0.2) {
            errs.push("fair_value.max_divergence_frac must be in (0, 0.2)".into());
        }
        if fv.no_ref_spread_mult < 1.0 {
            errs.push("fair_value.no_ref_spread_mult must be ≥ 1".into());
        }
        if !(fv.no_ref_limit_frac > 0.0 && fv.no_ref_limit_frac <= 1.0) {
            errs.push("fair_value.no_ref_limit_frac must be in (0, 1]".into());
        }
        let pf = &self.portfolio;
        frac(
            &mut errs,
            "portfolio.net_alt_delta_frac",
            pf.net_alt_delta_frac,
        );
        frac(&mut errs, "portfolio.stress_move_frac", pf.stress_move_frac);
        frac(
            &mut errs,
            "portfolio.stress_single_gap_frac",
            pf.stress_single_gap_frac,
        );
        frac(&mut errs, "portfolio.stress_warn_frac", pf.stress_warn_frac);
        if !positive(pf.default_beta) {
            errs.push("portfolio.default_beta must be positive".into());
        }
        let e = &self.engine;
        if e.strategy_tag.is_empty()
            || e.strategy_tag.len() > 4
            || !e.strategy_tag.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            errs.push("engine.strategy_tag must be 1–4 ASCII alphanumerics".into());
        }
        if e.timer_ms == 0 || e.timer_ms > 100 {
            errs.push("engine.timer_ms must be 1–100".into());
        }
        if !(e.cancel_all_after_secs == 0 || (10..=120).contains(&e.cancel_all_after_secs)) {
            errs.push("engine.cancel_all_after_secs must be 0 (off) or 10–120 (OKX range)".into());
        }
        frac(
            &mut errs,
            "engine.order_error_rate_max",
            e.order_error_rate_max,
        );
        let sy = &self.sim.synthetic;
        frac(
            &mut errs,
            "sim.synthetic.informed_frac",
            sy.informed_frac.max(1e-12),
        );
        if sy.pairs == 0 || sy.step_ms == 0 || !positive(sy.start_price) || sy.spread_ticks < 1 {
            errs.push(
                "sim.synthetic: pairs, step_ms, start_price, spread_ticks must be positive".into(),
            );
        }
        if self.sim.latency_ms < 0.0 {
            errs.push("sim.latency_ms must be ≥ 0".into());
        }
        let u = &self.universe;
        if u.mode == UniverseMode::Majors && !(1..=30).contains(&u.majors_count) {
            errs.push("universe.majors_count must be 1..=30".into());
        }
        if u.mode == UniverseMode::Majors && self.pairs.majors_allowlist.is_empty() {
            errs.push("universe.mode majors needs pairs.majors_allowlist".into());
        }
        if u.min_volume_24h_usd >= u.max_volume_24h_usd {
            errs.push("universe.min_volume_24h_usd must be below max_volume_24h_usd".into());
        }
        let h = &self.analytics.markout_horizons_ms;
        if h.is_empty() || h.windows(2).any(|w| w[0] >= w[1]) {
            errs.push("analytics.markout_horizons_ms must be non-empty and ascending".into());
        }
        if !self.monitor.bind.ip().is_loopback() {
            errs.push(format!(
                "monitor.bind {} is not loopback; the monitor must never face the internet \
                 (use an SSH tunnel or an authenticated reverse proxy on the host)",
                self.monitor.bind
            ));
        }
        if self.recorder.flush_secs == 0 || self.recorder.flush_bytes == 0 {
            errs.push("recorder.flush_secs and flush_bytes must be positive".into());
        }
        let ew = &self.early_warning;
        if ew.enabled {
            if !(100..=1500).contains(&ew.leader_window_ms) {
                errs.push("early_warning.leader_window_ms must be in [100, 1500]".into());
            }
            if !(50..=5000).contains(&ew.burst_window_ms) {
                errs.push("early_warning.burst_window_ms must be in [50, 5000]".into());
            }
            if !(100..=30_000).contains(&ew.hold_ms) {
                errs.push("early_warning.hold_ms must be in [100, 30000]".into());
            }
            if !positive(ew.leader_move_bps) || !positive(ew.burst_mult) || ew.burst_min_usd < 0.0 {
                errs.push("early_warning thresholds must be positive".into());
            }
            frac(
                &mut errs,
                "early_warning.burst_side_share",
                ew.burst_side_share,
            );
        }
        if self.pairs.majors_denylist.is_empty() && u.majors_denylist_top_n == 0 {
            errs.push("majors must be excluded: set pairs.majors_denylist or universe.majors_denylist_top_n".into());
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid(errs.join("; ")))
        }
    }

    /// Guardrail §8.3: live orders need both `mode: live` and `MM_LIVE_CONFIRM=yes`.
    pub fn live_orders_allowed(&self, live_confirm: Option<&str>) -> Result<bool, ConfigError> {
        match (self.mode, live_confirm) {
            (Mode::Live, Some("yes")) => Ok(true),
            (Mode::Live, _) => Err(ConfigError::Invalid(
                "mode is live but MM_LIVE_CONFIRM is not 'yes'; refusing to start".into(),
            )),
            _ => Ok(false),
        }
    }

    /// On the curated large-cap list used by `universe.mode: majors`.
    pub fn is_established_major(&self, base: &str) -> bool {
        self.pairs
            .majors_allowlist
            .iter()
            .any(|m| m.eq_ignore_ascii_case(base))
    }

    pub fn is_major(&self, base: &str) -> bool {
        self.pairs
            .majors_denylist
            .iter()
            .any(|m| m.eq_ignore_ascii_case(base))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
    }

    #[test]
    fn repo_config_loads_and_validates() {
        let cfg = Config::load(&config_dir(), Vec::new()).unwrap();
        assert_eq!(cfg.mode, Mode::Paper);
        assert_eq!(cfg.quoting.levels, cfg.quoting.size_ladder.len());
        assert!(cfg.is_major("btc"));
        assert!(!cfg.live_orders_allowed(None).unwrap());
    }

    #[test]
    fn env_override_and_typos_rejected() {
        let env = vec![
            ("MM__risk__pair_inventory_usd".to_owned(), "2500".to_owned()),
            ("UNRELATED".to_owned(), "x".to_owned()),
        ];
        let cfg = Config::load(&config_dir(), env).unwrap();
        assert_eq!(cfg.risk.pair_inventory_usd, 2500.0);

        let typo = vec![("MM__risk__pair_inventry_usd".to_owned(), "1".to_owned())];
        assert!(matches!(
            Config::load(&config_dir(), typo),
            Err(ConfigError::Override { .. })
        ));
    }

    #[test]
    fn unsafe_values_refused() {
        for (k, v) in [
            ("MM__risk__max_leverage", "5"),
            ("MM__monitor__bind", "0.0.0.0:8080"),
            ("MM__risk__max_drawdown_frac", "1.5"),
            ("MM__quoting__levels", "4"),
        ] {
            let env = vec![(k.to_owned(), v.to_owned())];
            assert!(
                matches!(
                    Config::load(&config_dir(), env),
                    Err(ConfigError::Invalid(_))
                ),
                "{k}={v} should be refused"
            );
        }
        let env = vec![("MM__mode".to_owned(), "live".to_owned())];
        let cfg = Config::load(&config_dir(), env).unwrap();
        assert!(cfg.live_orders_allowed(None).is_err());
        assert!(cfg.live_orders_allowed(Some("YES")).is_err());
        assert!(cfg.live_orders_allowed(Some("yes")).unwrap());
    }
}
