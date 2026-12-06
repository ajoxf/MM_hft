//! Synthetic market: the whole stack and the monitor run with no network.
//!
//! Per pair, a "true" price follows a random walk. The reference venue (labelled Binance) shows
//! it at once; the local OKX book follows it `local_lag_ms` later. Takers arrive as a Poisson
//! process; an `informed_frac` share of them trade in the direction the local book is about to
//! move (they see the reference first). That is exactly the adverse selection a market maker
//! faces, so markouts, toxicity and the regime logic all get exercised.

use super::rng::Rng;
use mm_core::config::SyntheticCfg;
use mm_core::{
    BookUpdate, BookUpdateKind, Dec, Grid, Instrument, InstrumentId, InstrumentKind,
    InstrumentState, MarketEvent, Nanos, Px, Qty, RefQuote, Side, Symbol, TradePrint, Venue,
};
use std::collections::VecDeque;

const LEVELS: usize = 10;

struct Pair {
    inst: Instrument,
    true_px: f64,
    lagged: VecDeque<(Nanos, f64)>,
    local: f64,
    seq: i64,
    trade_id: u64,
    vol_mult: f64,
}

pub struct Synthetic {
    cfg: SyntheticCfg,
    rng: Rng,
    pairs: Vec<Pair>,
    last: Nanos,
    /// Volatility multiplier applied to every pair (the monitor can inject a "spike").
    pub vol_shock: f64,
}

fn tick_grid(start: f64) -> Option<Grid> {
    let exp = start.log10().floor() as i32 - 4;
    let s = if exp >= 0 {
        format!("{}", 10f64.powi(exp))
    } else {
        format!("{:.*}", (-exp) as usize, 10f64.powi(exp))
    };
    Grid::parse(&s).ok()
}

impl Synthetic {
    pub fn new(cfg: &SyntheticCfg, seed: u64, start: Nanos) -> Option<Synthetic> {
        let tick = tick_grid(cfg.start_price)?;
        let mut rng = Rng::new(seed);
        let mut pairs = Vec::with_capacity(cfg.pairs);
        for i in 0..cfg.pairs {
            let letter = (b'A' + (i % 26) as u8) as char;
            let base = format!("SYN{letter}");
            let sym = Symbol::new(&format!("{base}-USDT-SWAP")).ok()?;
            let px = cfg.start_price * (1.0 + 0.1 * rng.uniform());
            pairs.push(Pair {
                inst: Instrument {
                    id: InstrumentId::new(Venue::Okx, sym),
                    kind: InstrumentKind::Swap,
                    base: Symbol::new(&base).ok()?,
                    quote: Symbol::new("USDT").ok()?,
                    settle: Symbol::new("USDT").ok(),
                    tick,
                    lot: Grid::parse("1").ok()?,
                    min_size: Qty(1),
                    contract_base: Dec::new(1, 0),
                    state: InstrumentState::Live,
                    list_time_ms: 0,
                    fee_group: Some(1),
                },
                true_px: px,
                lagged: VecDeque::with_capacity(1024),
                local: px,
                seq: 0,
                trade_id: 0,
                // Pairs differ a little in volatility so the regime percentiles are not identical.
                vol_mult: 0.7 + 0.6 * rng.uniform(),
            });
        }
        Some(Synthetic {
            cfg: cfg.clone(),
            rng,
            pairs,
            last: start,
            vol_shock: 1.0,
        })
    }

    pub fn instruments(&self) -> Vec<Instrument> {
        self.pairs.iter().map(|p| p.inst.clone()).collect()
    }

    pub fn step_ns(&self) -> i64 {
        self.cfg.step_ms as i64 * 1_000_000
    }

    /// Advance to `now` in fixed steps, appending market events.
    pub fn advance(&mut self, now: Nanos, out: &mut Vec<MarketEvent>) {
        let step = self.step_ns().max(1);
        // Never try to catch up more than 10 s (e.g. after a pause).
        if now.0 - self.last.0 > 10_000_000_000 {
            self.last = Nanos(now.0 - 10_000_000_000);
        }
        while self.last.0 + step <= now.0 {
            self.last = Nanos(self.last.0 + step);
            let t = self.last;
            for i in 0..self.pairs.len() {
                self.step_pair(i, t, step, out);
            }
        }
    }

    fn step_pair(&mut self, i: usize, t: Nanos, step: i64, out: &mut Vec<MarketEvent>) {
        let dt = step as f64 / 1e9;
        let sigma = self.cfg.vol_bps_per_sqrt_s * self.pairs[i].vol_mult * self.vol_shock / 1e4;
        let z = self.rng.normal();
        let lag_ns = (self.cfg.local_lag_ms * 1e6) as i64;
        let p = &mut self.pairs[i];
        p.true_px *= (sigma * dt.sqrt() * z).exp();
        p.lagged.push_back((t, p.true_px));
        while let Some((ts, v)) = p.lagged.front().copied() {
            if t.0 - ts.0 >= lag_ns {
                p.local = v;
                p.lagged.pop_front();
            } else {
                break;
            }
        }
        let true_px = p.true_px;
        let id = p.inst.id;
        // Reference BBO (half a bp either side), every step.
        out.push(MarketEvent::Ref(RefQuote {
            ref_venue: Venue::Binance,
            inst: id,
            bid: true_px * (1.0 - 0.5e-4),
            bid_qty: 1e5,
            ask: true_px * (1.0 + 0.5e-4),
            ask_qty: 1e5,
            update_id: t.0,
            exch_ts: t,
            recv_ts: t,
        }));
        // Local book snapshot around the lagged price.
        let tick = p.inst.tick.step_f64();
        let mid_ticks = (p.local / tick).round() as i64;
        let half = (self.cfg.spread_ticks.max(1) + 1) / 2;
        let best_bid = mid_ticks - half;
        let best_ask = best_bid + self.cfg.spread_ticks.max(1);
        let lot_usd = p.local * p.inst.base_per_lot_f64();
        let base_lots = ((self.cfg.taker_size_usd * 1.5) / lot_usd.max(1e-12)).max(1.0);
        let mut bids = Vec::with_capacity(LEVELS);
        let mut asks = Vec::with_capacity(LEVELS);
        for k in 0..LEVELS as i64 {
            let q = (base_lots * (1.0 + 0.5 * k as f64)).round() as i64;
            bids.push((Px(best_bid - k), Qty(q.max(1))));
            asks.push((Px(best_ask + k), Qty(q.max(1))));
        }
        p.seq += 1;
        out.push(MarketEvent::Book(BookUpdate {
            inst: id,
            kind: BookUpdateKind::Snapshot,
            prev_seq: None,
            seq: p.seq,
            bids,
            asks,
            exch_ts: t,
            recv_ts: t,
        }));
        // Takers.
        let n_expected = self.cfg.taker_rate_per_s * dt;
        if self.rng.uniform() < n_expected {
            let informed = self.rng.uniform() < self.cfg.informed_frac;
            let p = &self.pairs[i];
            let side = if informed {
                if p.true_px >= p.local {
                    Side::Buy
                } else {
                    Side::Sell
                }
            } else if self.rng.uniform() < 0.5 {
                Side::Buy
            } else {
                Side::Sell
            };
            let usd = self.rng.exp(self.cfg.taker_size_usd);
            let lots = ((usd / lot_usd.max(1e-12)).round() as i64).max(1);
            let px = match side {
                Side::Buy => Px(best_ask),
                Side::Sell => Px(best_bid),
            };
            let p = &mut self.pairs[i];
            p.trade_id += 1;
            out.push(MarketEvent::Trade(TradePrint {
                inst: id,
                px,
                qty: Qty(lots),
                taker_side: side,
                trade_id: p.trade_id,
                exch_ts: t,
                recv_ts: t,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn cfg() -> SyntheticCfg {
        SyntheticCfg {
            pairs: 2,
            start_price: 1.0,
            vol_bps_per_sqrt_s: 3.0,
            spread_ticks: 8,
            taker_rate_per_s: 5.0,
            taker_size_usd: 400.0,
            informed_frac: 0.2,
            local_lag_ms: 150.0,
            step_ms: 10,
        }
    }

    #[test]
    fn generates_consistent_events() {
        let mut s = Synthetic::new(&cfg(), 3, Nanos(0)).unwrap();
        assert_eq!(s.instruments().len(), 2);
        assert_eq!(s.instruments()[0].tick.step_f64(), 0.0001);
        let mut out = Vec::new();
        s.advance(Nanos::from_secs(10), &mut out);
        let books = out
            .iter()
            .filter(|e| matches!(e, MarketEvent::Book(_)))
            .count();
        let trades = out
            .iter()
            .filter(|e| matches!(e, MarketEvent::Trade(_)))
            .count();
        assert_eq!(books, 2000);
        assert!(trades > 50 && trades < 150, "{trades}");
        for e in &out {
            if let MarketEvent::Book(b) = e {
                assert!(b.bids[0].0 < b.asks[0].0);
            }
        }
        assert!(tick_grid(25.0).unwrap().step_f64() == 0.001);
    }
}
