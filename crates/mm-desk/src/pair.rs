//! Per-pair state owned by the desk.

use crate::early::{FlowTrack, LeaderTrack};
use mm_analytics::RoundTripBuilder;
use mm_book::{OrderBook, SeqRule};
use mm_core::config::Config;
use mm_core::{Instrument, InstrumentKind, Nanos};
use mm_risk::Position;
use mm_strategy::lead_lag::LeadLag;
use mm_strategy::{FairValue, FvOutput, QuoteSet, RegimeTracker, Volatility};

pub struct PairState {
    pub inst: Instrument,
    pub idx: u16,
    pub book: OrderBook,
    pub fv: FairValue,
    pub vol: Volatility,
    pub regime: RegimeTracker,
    pub lead_lag: LeadLag,
    pub pos: Position,
    pub pos_lots: i64,
    pub rt: RoundTripBuilder,
    /// The portfolio hedge instrument: never quoted, only traded by the hedger.
    pub is_hedge: bool,
    pub operator_paused: bool,
    /// Daily-loss disable, until the next 00:00 UTC.
    pub disabled_until: Option<Nanos>,
    /// Switched off by the toxicity auto-drop; cleared by an operator resume.
    pub auto_dropped: bool,
    /// Maker fills / maker edge (USD) / 5 s markout (USD) at the last (re)enable.
    pub tox_base: (u32, f64, f64),
    pub maker_fills: u32,
    pub flatten: bool,
    pub stale_pulled: bool,
    pub quote: QuoteSet,
    pub last_fv: Option<FvOutput>,
    pub limit_usd: f64,
    pub beta: f64,
    pub maker_edge_usd: f64,
    pub taker_edge_usd: f64,
    pub maker_fees: f64,
    pub taker_fees: f64,
    pub last_aggr: Nanos,
    pub state: &'static str,
    pub note: &'static str,
    pub maker_fee_bps: f64,
    /// Early warning: a leader (BTC/ETH) whose fast moves warn every pair.
    pub is_leader: bool,
    pub leader: LeaderTrack,
    pub flow: FlowTrack,
    /// Early warning: this side of the quotes stays pulled until then.
    pub pull_bid_until: Nanos,
    pub pull_ask_until: Nanos,
}

impl PairState {
    pub fn new(inst: Instrument, idx: u16, cfg: &Config, has_ref: bool, is_hedge: bool) -> Self {
        let fvc = &cfg.fair_value;
        let sym = inst.id.symbol.as_str().to_owned();
        let ov = cfg.pairs.overrides.get(&sym);
        let mut limit = ov
            .and_then(|o| o.pair_inventory_usd)
            .unwrap_or(cfg.risk.pair_inventory_usd);
        if !has_ref && !is_hedge {
            // §5.3: a token with no other venue gets a fraction (default a quarter) of the limit.
            limit *= fvc.no_ref_limit_frac;
        }
        let fees = &cfg.venues.okx.fees;
        let maker_fee_bps = match inst.kind {
            InstrumentKind::Swap => fees.swap.maker_bps,
            InstrumentKind::Spot => fees.spot.maker_bps,
        };
        PairState {
            book: OrderBook::new(inst.id, SeqRule::PrevEquals),
            fv: FairValue::new(
                fvc.ref_weight,
                fvc.basis_halflife_secs,
                fvc.ref_stale_ms,
                has_ref,
            ),
            vol: Volatility::new(fvc.vol_halflife_secs, 2.0),
            regime: RegimeTracker::new(
                cfg.regimes.extreme_gap_sigmas,
                fvc.max_divergence_frac,
                cfg.regimes.cooloff_secs,
            ),
            lead_lag: LeadLag::new(2.0, 1000),
            pos: Default::default(),
            pos_lots: 0,
            rt: RoundTripBuilder::default(),
            is_hedge,
            operator_paused: ov.is_some_and(|o| o.disabled),
            disabled_until: None,
            auto_dropped: false,
            tox_base: (0, 0.0, 0.0),
            maker_fills: 0,
            flatten: false,
            stale_pulled: false,
            quote: QuoteSet::default(),
            last_fv: None,
            limit_usd: limit,
            beta: cfg.portfolio.default_beta,
            maker_edge_usd: 0.0,
            taker_edge_usd: 0.0,
            maker_fees: 0.0,
            taker_fees: 0.0,
            last_aggr: Nanos(0),
            is_leader: cfg.early_warning.leaders.contains(&sym),
            leader: LeaderTrack::default(),
            flow: FlowTrack::default(),
            pull_bid_until: Nanos(0),
            pull_ask_until: Nanos(0),
            state: "PULLED",
            note: "waiting for data",
            maker_fee_bps,
            inst,
            idx,
        }
    }

    pub fn tick(&self) -> f64 {
        self.inst.tick.step_f64()
    }

    pub fn mid(&self) -> Option<f64> {
        self.book.mid_ticks().map(|m| m * self.tick())
    }

    pub fn micro(&self) -> Option<f64> {
        self.book.microprice_ticks().map(|m| m * self.tick())
    }

    pub fn mark(&self) -> f64 {
        self.mid()
            .or(self.last_fv.map(|f| f.fair_value))
            .unwrap_or(self.pos.mark)
    }

    pub fn tick_decimals(&self) -> u32 {
        let t = self.tick();
        if t <= 0.0 {
            return 0;
        }
        (-t.log10()).ceil().max(0.0) as u32
    }
}
