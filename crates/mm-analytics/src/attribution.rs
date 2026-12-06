//! P&L attribution per pair (summed for the desk):
//! spread capture (maker fills' edge vs mid), maker fees, inventory mark-to-market (what the
//! position made or lost while held), hedging (taker fills' edge plus taker fees), funding, net.
//! `net = spread + inventory_mtm + hedging_edge − fees − funding`.

use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Attribution {
    pub spread_capture: f64,
    pub maker_fees: f64,
    pub taker_fees: f64,
    /// Taker fills' edge vs mid (negative: we paid the spread to hedge).
    pub hedge_edge: f64,
    pub inventory_mtm: f64,
    pub funding: f64,
    pub net: f64,
}

impl Attribution {
    /// Build from running totals: `gross` = realised + unrealised before fees.
    pub fn compute(
        gross: f64,
        maker_edge_usd: f64,
        taker_edge_usd: f64,
        maker_fees: f64,
        taker_fees: f64,
        funding: f64,
    ) -> Attribution {
        Attribution {
            spread_capture: maker_edge_usd,
            maker_fees,
            taker_fees,
            hedge_edge: taker_edge_usd,
            inventory_mtm: gross - maker_edge_usd - taker_edge_usd,
            funding,
            net: gross - maker_fees - taker_fees - funding,
        }
    }

    pub fn hedging_cost(&self) -> f64 {
        self.hedge_edge - self.taker_fees
    }

    pub fn add(&mut self, o: &Attribution) {
        self.spread_capture += o.spread_capture;
        self.maker_fees += o.maker_fees;
        self.taker_fees += o.taker_fees;
        self.hedge_edge += o.hedge_edge;
        self.inventory_mtm += o.inventory_mtm;
        self.funding += o.funding;
        self.net += o.net;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_up() {
        let a = Attribution::compute(10.0, 15.0, -2.0, 1.0, 0.5, 0.2);
        assert!((a.inventory_mtm + 3.0).abs() < 1e-12);
        let parts = a.spread_capture + a.inventory_mtm + a.hedge_edge
            - a.maker_fees
            - a.taker_fees
            - a.funding;
        assert!((parts - a.net).abs() < 1e-12);
        assert!((a.hedging_cost() + 2.5).abs() < 1e-12);
    }
}
