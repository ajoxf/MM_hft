//! Small conversions shared by the OKX private REST client and the private/trade sockets:
//! instId ↔ instrument lookup, contracts ↔ lots, ticks ↔ price strings.
//!
//! Sizes: for SWAP, OKX sizes are contracts; for SPOT, base currency. Both are the
//! instrument's *native* unit, which is what `Instrument::lot` is a grid of, so
//! `lots = native / lotSz` exactly (`Grid::parse_units(.., Exact)`). An off-grid size from
//! OKX is an error, never rounded silently.

use mm_core::{Instrument, InstrumentKind, Px, Qty, Rounding, Symbol};
use std::collections::HashMap;
use std::sync::Arc;

/// Instruments by OKX instId (`Symbol` is the instId).
pub type InstTable = Arc<HashMap<Symbol, Instrument>>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvError {
    #[error("instrument {0} not in our instrument table")]
    UnknownInstrument(String),
    #[error("bad {field} '{value}': {detail}")]
    Number {
        field: &'static str,
        value: String,
        detail: String,
    },
}

pub fn lookup<'m>(
    insts: &'m HashMap<Symbol, Instrument>,
    inst_id: &str,
) -> Result<&'m Instrument, ConvError> {
    Symbol::new(inst_id)
        .ok()
        .and_then(|s| insts.get(&s))
        .ok_or_else(|| ConvError::UnknownInstrument(inst_id.to_owned()))
}

/// Native size string (contracts / base) → lots, exactly. Empty string = 0.
pub fn lots(inst: &Instrument, s: &str, field: &'static str) -> Result<Qty, ConvError> {
    if s.is_empty() {
        return Ok(Qty::ZERO);
    }
    inst.lot
        .parse_units(s, Rounding::Exact)
        .map(Qty)
        .map_err(|e| ConvError::Number {
            field,
            value: s.to_owned(),
            detail: e.to_string(),
        })
}

/// Price string → ticks, exactly.
pub fn ticks(inst: &Instrument, s: &str, field: &'static str) -> Result<Px, ConvError> {
    inst.tick
        .parse_units(s, Rounding::Exact)
        .map(Px)
        .map_err(|e| ConvError::Number {
            field,
            value: s.to_owned(),
            detail: e.to_string(),
        })
}

/// Lots → OKX `sz` string (contracts for SWAP, base for SPOT).
pub fn sz_str(inst: &Instrument, qty: Qty) -> Result<String, ConvError> {
    inst.qty_native(qty)
        .map(|d| d.to_string())
        .map_err(|e| ConvError::Number {
            field: "sz",
            value: qty.0.to_string(),
            detail: e.to_string(),
        })
}

/// Ticks → OKX `px` string at tick precision.
pub fn px_str(inst: &Instrument, px: Px) -> Result<String, ConvError> {
    inst.tick
        .to_dec(px.0)
        .map(|d| d.to_string())
        .map_err(|e| ConvError::Number {
            field: "px",
            value: px.0.to_string(),
            detail: e.to_string(),
        })
}

pub fn parse_u64(s: &str, field: &'static str) -> Result<u64, ConvError> {
    s.parse::<u64>().map_err(|e| ConvError::Number {
        field,
        value: s.to_owned(),
        detail: e.to_string(),
    })
}

pub fn parse_i64(s: &str, field: &'static str) -> Result<i64, ConvError> {
    s.parse::<i64>().map_err(|e| ConvError::Number {
        field,
        value: s.to_owned(),
        detail: e.to_string(),
    })
}

/// f64 from an OKX decimal string; empty = `None`.
pub fn opt_f64(s: &str, field: &'static str) -> Result<Option<f64>, ConvError> {
    if s.is_empty() {
        return Ok(None);
    }
    s.parse::<f64>().map(Some).map_err(|e| ConvError::Number {
        field,
        value: s.to_owned(),
        detail: e.to_string(),
    })
}

pub const fn inst_type(kind: InstrumentKind) -> &'static str {
    match kind {
        InstrumentKind::Spot => "SPOT",
        InstrumentKind::Swap => "SWAP",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mm_core::{Dec, Grid, InstrumentId, InstrumentState, Venue};

    /// ARB-USDT-SWAP: tick 0.0001, lot 1 contract, 10 ARB per contract.
    /// BTC-USDT-SWAP: tick 0.1, lot 0.01 contract, 0.01 BTC per contract.
    /// ARB-USDT (spot): tick 0.0001, lot 0.01 ARB.
    pub(crate) fn table() -> InstTable {
        let mk = |id: &str, kind, base: &str, tick: &str, lot: &str, ct: &str| Instrument {
            id: InstrumentId::new(Venue::Okx, Symbol::new(id).unwrap()),
            kind,
            base: Symbol::new(base).unwrap(),
            quote: Symbol::new("USDT").unwrap(),
            settle: match kind {
                InstrumentKind::Swap => Some(Symbol::new("USDT").unwrap()),
                InstrumentKind::Spot => None,
            },
            tick: Grid::parse(tick).unwrap(),
            lot: Grid::parse(lot).unwrap(),
            min_size: Qty(1),
            contract_base: Dec::parse(ct).unwrap(),
            state: InstrumentState::Live,
            list_time_ms: 0,
            fee_group: Some(1),
        };
        let v = [
            mk(
                "ARB-USDT-SWAP",
                InstrumentKind::Swap,
                "ARB",
                "0.0001",
                "1",
                "10",
            ),
            mk(
                "BTC-USDT-SWAP",
                InstrumentKind::Swap,
                "BTC",
                "0.1",
                "0.01",
                "0.01",
            ),
            mk(
                "ARB-USDT",
                InstrumentKind::Spot,
                "ARB",
                "0.0001",
                "0.01",
                "1",
            ),
        ];
        Arc::new(v.into_iter().map(|i| (i.id.symbol, i)).collect())
    }

    #[test]
    fn contracts_to_lots_and_back() {
        let t = table();
        let btc = lookup(&t, "BTC-USDT-SWAP").unwrap();
        assert_eq!(lots(btc, "0.37", "sz").unwrap(), Qty(37));
        assert_eq!(lots(btc, "-1.5", "pos").unwrap(), Qty(-150));
        assert_eq!(lots(btc, "", "sz").unwrap(), Qty(0));
        assert!(lots(btc, "0.375", "sz").is_err());
        assert_eq!(sz_str(btc, Qty(37)).unwrap(), "0.37");
        assert_eq!(px_str(btc, Px(1_000_005)).unwrap(), "100000.5");
        assert_eq!(ticks(btc, "100000.5", "px").unwrap(), Px(1_000_005));
        let arb = lookup(&t, "ARB-USDT-SWAP").unwrap();
        assert_eq!(px_str(arb, Px(12345)).unwrap(), "1.2345");
        assert_eq!(sz_str(arb, Qty(3)).unwrap(), "3");
        assert!(lookup(&t, "XYZ-USDT-SWAP").is_err());
    }
}
