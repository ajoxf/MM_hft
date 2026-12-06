//! Instrument identity and metadata (tick, lot, minimum size, contract value).

use crate::num::{Dec, Grid, NumError, Px, Qty, Rounding};
use crate::symbol::Symbol;
use crate::venue::Venue;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Venue + venue-native symbol, e.g. `okx:ARB-USDT-SWAP`. `Copy`, no allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstrumentId {
    pub venue: Venue,
    pub symbol: Symbol,
}

impl InstrumentId {
    pub fn new(venue: Venue, symbol: Symbol) -> InstrumentId {
        InstrumentId { venue, symbol }
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.venue, self.symbol)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstrumentKind {
    Spot,
    /// Linear perpetual swap (USDT-margined). The only derivative this desk trades.
    Swap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstrumentState {
    Live,
    Suspended,
    /// Announced but not yet trading (new-listing playbook watches these).
    Preopen,
    Other,
}

/// Static description of a tradable instrument, normalised by the connector.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instrument {
    pub id: InstrumentId,
    pub kind: InstrumentKind,
    /// Base asset ("ARB"). Inventory is netted per base asset across instruments.
    pub base: Symbol,
    pub quote: Symbol,
    pub settle: Option<Symbol>,
    /// Price grid (tick size).
    pub tick: Grid,
    /// Size grid in the venue's native unit (contracts for swaps, base units for spot).
    pub lot: Grid,
    /// Minimum order size, in lots.
    pub min_size: Qty,
    /// Base units per contract (ctVal × ctMult). `1` for spot.
    pub contract_base: Dec,
    pub state: InstrumentState,
    /// Listing time, ms since epoch (0 if unknown).
    pub list_time_ms: i64,
    /// Venue fee group, if the venue publishes one (OKX `groupId`).
    pub fee_group: Option<u32>,
}

impl Instrument {
    /// Base units represented by one lot.
    pub fn base_per_lot(&self) -> Result<Dec, NumError> {
        self.lot.step().checked_mul(self.contract_base)
    }

    pub fn base_per_lot_f64(&self) -> f64 {
        self.lot.step_f64() * self.contract_base.to_f64()
    }

    pub fn px_f64(&self, px: Px) -> f64 {
        self.tick.to_f64(px.0)
    }

    /// Model price onto the tick grid. Callers pass `Rounding::Down` for bids and
    /// `Rounding::Up` for asks so rounding never makes a quote more aggressive.
    pub fn px_from_f64(&self, price: f64, rounding: Rounding) -> Result<Px, NumError> {
        self.tick.from_f64(price, rounding).map(Px)
    }

    pub fn qty_base_f64(&self, qty: Qty) -> f64 {
        qty.0 as f64 * self.base_per_lot_f64()
    }

    /// Base units onto the lot grid. Sizes round down unless the caller has a reason not to.
    pub fn qty_from_base_f64(&self, base: f64, rounding: Rounding) -> Result<Qty, NumError> {
        let per_lot = self.base_per_lot_f64();
        if per_lot <= 0.0 || !per_lot.is_finite() {
            return Err(NumError::BadFloat(per_lot));
        }
        // Snap on the lot grid expressed in base units.
        let g = Grid::new(Dec::ONE)?;
        g.from_f64(base / per_lot, rounding).map(Qty)
    }

    /// Native venue size (contracts or base) for a quantity, exactly.
    pub fn qty_native(&self, qty: Qty) -> Result<Dec, NumError> {
        self.lot.to_dec(qty.0)
    }

    /// Quote-currency notional (USD for USDT pairs) of `qty` at `px`.
    pub fn notional(&self, px: Px, qty: Qty) -> f64 {
        self.px_f64(px) * self.qty_base_f64(qty)
    }

    pub fn is_live(&self) -> bool {
        self.state == InstrumentState::Live
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A typical OKX linear swap: tick 0.0001, 1 contract = 10 base, lot 1 contract.
    pub(crate) fn sample_swap() -> Instrument {
        Instrument {
            id: InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap()),
            kind: InstrumentKind::Swap,
            base: Symbol::new("ARB").unwrap(),
            quote: Symbol::new("USDT").unwrap(),
            settle: Some(Symbol::new("USDT").unwrap()),
            tick: Grid::parse("0.0001").unwrap(),
            lot: Grid::parse("1").unwrap(),
            min_size: Qty(1),
            contract_base: Dec::parse("10").unwrap(),
            state: InstrumentState::Live,
            list_time_ms: 0,
            fee_group: Some(1),
        }
    }

    #[test]
    fn conversions() {
        let i = sample_swap();
        assert_eq!(i.base_per_lot().unwrap(), Dec::new(10, 0));
        assert_eq!(i.qty_base_f64(Qty(3)), 30.0);
        assert_eq!(i.qty_from_base_f64(35.0, Rounding::Down).unwrap(), Qty(3));
        assert_eq!(i.qty_from_base_f64(35.0, Rounding::Up).unwrap(), Qty(4));
        let bid = i.px_from_f64(1.23456, Rounding::Down).unwrap();
        let ask = i.px_from_f64(1.23456, Rounding::Up).unwrap();
        assert_eq!((bid, ask), (Px(12345), Px(12346)));
        assert!((i.notional(Px(12345), Qty(3)) - 37.035).abs() < 1e-9);
        assert_eq!(i.qty_native(Qty(3)).unwrap().to_string(), "3");
    }
}
