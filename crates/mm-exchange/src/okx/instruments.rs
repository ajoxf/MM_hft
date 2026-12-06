//! OKX instrument metadata and tickers, converted to `mm-core` types.

use crate::error::ExchangeError;
use mm_core::{
    Dec, Grid, Instrument, InstrumentId, InstrumentKind, InstrumentState, Qty, Rounding, Symbol,
    Venue,
};
use serde::Deserialize;

/// `/api/v5/public/instruments` item. All fields arrive as strings.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawInstrument {
    pub inst_type: String,
    pub inst_id: String,
    #[serde(default)]
    pub inst_family: String,
    #[serde(default)]
    pub base_ccy: String,
    #[serde(default)]
    pub quote_ccy: String,
    #[serde(default)]
    pub settle_ccy: String,
    #[serde(default)]
    pub ct_val: String,
    #[serde(default)]
    pub ct_mult: String,
    #[serde(default)]
    pub ct_val_ccy: String,
    #[serde(default)]
    pub ct_type: String,
    pub tick_sz: String,
    pub lot_sz: String,
    pub min_sz: String,
    pub state: String,
    #[serde(default)]
    pub list_time: String,
    #[serde(default)]
    pub group_id: String,
    /// 1 = crypto, 3 = stocks, 4 = commodities (OKX). Empty on older responses.
    #[serde(default)]
    pub inst_category: String,
}

/// Why an OKX instrument was not converted (kept for the log, never silently dropped).
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    pub inst_id: String,
    pub reason: String,
}

fn sym(s: &str, what: &str, id: &str) -> Result<Symbol, String> {
    Symbol::new(s).map_err(|e| format!("{what} of {id}: {e}"))
}

fn grid(s: &str, what: &str, id: &str) -> Result<Grid, String> {
    Grid::parse(s).map_err(|e| format!("{what} of {id}: {e}"))
}

impl RawInstrument {
    /// Convert to an [`Instrument`]. Only SPOT and linear USDT-settled SWAP are accepted;
    /// everything else (inverse swaps, futures, options, margin) is out of scope.
    pub fn to_instrument(&self) -> Result<Instrument, String> {
        let id = self.inst_id.as_str();
        // The desk makes markets in crypto only; tokenised stocks and commodities trade on
        // their underlying's hours and news and have no crypto reference venue.
        match self.inst_category.as_str() {
            "" | "1" => {}
            "3" => return Err(format!("{id}: instCategory 3 (stock) out of scope")),
            "4" => return Err(format!("{id}: instCategory 4 (commodity) out of scope")),
            c => return Err(format!("{id}: instCategory {c} (non-crypto) out of scope")),
        }
        let (kind, base, quote, settle, contract_base) = match self.inst_type.as_str() {
            "SPOT" => (
                InstrumentKind::Spot,
                sym(&self.base_ccy, "baseCcy", id)?,
                sym(&self.quote_ccy, "quoteCcy", id)?,
                None,
                Dec::ONE,
            ),
            "SWAP" => {
                if self.ct_type != "linear" {
                    return Err(format!("{id}: ctType '{}' is not linear", self.ct_type));
                }
                let family = if self.inst_family.is_empty() {
                    id.trim_end_matches("-SWAP")
                } else {
                    self.inst_family.as_str()
                };
                let quote = family
                    .split_once('-')
                    .map(|(_, q)| q)
                    .ok_or_else(|| format!("{id}: cannot read quote from '{family}'"))?;
                let ct_val = Dec::parse(&self.ct_val).map_err(|e| format!("ctVal of {id}: {e}"))?;
                let ct_mult = if self.ct_mult.is_empty() {
                    Dec::ONE
                } else {
                    Dec::parse(&self.ct_mult).map_err(|e| format!("ctMult of {id}: {e}"))?
                };
                let cb = ct_val
                    .checked_mul(ct_mult)
                    .map_err(|e| format!("ctVal×ctMult of {id}: {e}"))?;
                if !cb.is_positive() {
                    return Err(format!("{id}: non-positive contract value"));
                }
                (
                    InstrumentKind::Swap,
                    sym(&self.ct_val_ccy, "ctValCcy", id)?,
                    sym(quote, "quote", id)?,
                    Some(sym(&self.settle_ccy, "settleCcy", id)?),
                    cb,
                )
            }
            other => return Err(format!("{id}: instType {other} out of scope")),
        };
        let tick = grid(&self.tick_sz, "tickSz", id)?;
        let lot = grid(&self.lot_sz, "lotSz", id)?;
        // minSz should be a whole number of lots; round up so we never send below minimum.
        let min_size = Qty(lot
            .parse_units(&self.min_sz, Rounding::Up)
            .map_err(|e| format!("minSz of {id}: {e}"))?
            .max(1));
        let state = match self.state.as_str() {
            "live" => InstrumentState::Live,
            "suspend" => InstrumentState::Suspended,
            "preopen" => InstrumentState::Preopen,
            _ => InstrumentState::Other,
        };
        Ok(Instrument {
            id: InstrumentId::new(Venue::Okx, sym(id, "instId", id)?),
            kind,
            base,
            quote,
            settle,
            tick,
            lot,
            min_size,
            contract_base,
            state,
            list_time_ms: self.list_time.parse().unwrap_or(0),
            fee_group: self.group_id.parse().ok(),
        })
    }
}

/// Convert a full instruments response, collecting skips instead of failing the batch.
pub fn convert_all(raw: &[RawInstrument]) -> (Vec<Instrument>, Vec<Skipped>) {
    let mut ok = Vec::with_capacity(raw.len());
    let mut skipped = Vec::new();
    for r in raw {
        match r.to_instrument() {
            Ok(i) => ok.push(i),
            Err(reason) => skipped.push(Skipped {
                inst_id: r.inst_id.clone(),
                reason,
            }),
        }
    }
    (ok, skipped)
}

/// `/api/v5/market/tickers` item (fields we use).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawTicker {
    pub inst_type: String,
    pub inst_id: String,
    #[serde(default)]
    pub last: String,
    #[serde(default)]
    pub bid_px: String,
    #[serde(default)]
    pub ask_px: String,
    #[serde(default)]
    pub vol_ccy24h: String,
    #[serde(default)]
    pub vol24h: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ticker {
    pub inst_id: String,
    pub last: f64,
    pub bid: f64,
    pub ask: f64,
    /// 24 h volume in quote currency (USD for USDT pairs).
    pub vol_usd_24h: f64,
}

impl RawTicker {
    /// For SWAP, `volCcy24h` is in base currency; for SPOT it is in quote currency.
    pub fn to_ticker(&self) -> Result<Ticker, ExchangeError> {
        let f = |s: &str, what: &str| -> Result<f64, ExchangeError> {
            if s.is_empty() {
                return Ok(0.0);
            }
            s.parse::<f64>()
                .map_err(|e| ExchangeError::parse(format!("{what} of {}", self.inst_id), e))
        };
        let last = f(&self.last, "last")?;
        let vol_ccy = f(&self.vol_ccy24h, "volCcy24h")?;
        let vol_usd_24h = match self.inst_type.as_str() {
            "SWAP" => vol_ccy * last,
            _ => vol_ccy,
        };
        Ok(Ticker {
            inst_id: self.inst_id.clone(),
            last,
            bid: f(&self.bid_px, "bidPx")?,
            ask: f(&self.ask_px, "askPx")?,
            vol_usd_24h,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SWAP: &str = r#"{"alias":"","baseCcy":"","category":"1","ctMult":"1","ctType":"linear","ctVal":"10","ctValCcy":"ARB","expTime":"","instFamily":"ARB-USDT","instId":"ARB-USDT-SWAP","instType":"SWAP","lever":"50","listTime":"1679553600000","lotSz":"1","maxIcebergSz":"100000000","maxLmtAmt":"20000000","maxLmtSz":"100000000","maxMktAmt":"","maxMktSz":"20000","maxStopSz":"20000","maxTriggerSz":"100000000","maxTwapSz":"100000000","minSz":"1","optType":"","quoteCcy":"","settleCcy":"USDT","state":"live","stk":"","tickSz":"0.0001","uly":"ARB-USDT","groupId":"1"}"#;
    const SPOT: &str = r#"{"baseCcy":"ARB","quoteCcy":"USDT","instId":"ARB-USDT","instType":"SPOT","lotSz":"0.000001","minSz":"1","tickSz":"0.0001","state":"live","listTime":"1679553600000","ctVal":"","ctMult":"","ctValCcy":"","ctType":"","settleCcy":""}"#;

    #[test]
    fn converts_swap_and_spot() {
        let r: RawInstrument = serde_json::from_str(SWAP).unwrap();
        let i = r.to_instrument().unwrap();
        assert_eq!(i.kind, InstrumentKind::Swap);
        assert_eq!(i.base.as_str(), "ARB");
        assert_eq!(i.quote.as_str(), "USDT");
        assert_eq!(i.base_per_lot_f64(), 10.0);
        assert_eq!(i.min_size, Qty(1));
        assert_eq!(i.fee_group, Some(1));
        assert!(i.is_live());

        let r: RawInstrument = serde_json::from_str(SPOT).unwrap();
        let i = r.to_instrument().unwrap();
        assert_eq!(i.kind, InstrumentKind::Spot);
        assert_eq!(i.min_size, Qty(1_000_000));
        assert_eq!(i.fee_group, None);
    }

    #[test]
    fn non_crypto_skipped() {
        let mut r: RawInstrument = serde_json::from_str(SWAP).unwrap();
        r.inst_category = "3".into();
        assert!(r.to_instrument().unwrap_err().contains("stock"));
        r.inst_category = "1".into();
        assert!(r.to_instrument().is_ok());
    }

    #[test]
    fn inverse_swap_skipped() {
        let mut r: RawInstrument = serde_json::from_str(SWAP).unwrap();
        r.ct_type = "inverse".into();
        let (ok, skipped) = convert_all(&[r]);
        assert!(ok.is_empty());
        assert!(skipped[0].reason.contains("not linear"));
    }

    #[test]
    fn ticker_volume_units() {
        let swap: RawTicker = serde_json::from_str(
            r#"{"instType":"SWAP","instId":"ARB-USDT-SWAP","last":"0.5","bidPx":"0.4999","askPx":"0.5","volCcy24h":"10000000","vol24h":"1000000"}"#,
        )
        .unwrap();
        assert_eq!(swap.to_ticker().unwrap().vol_usd_24h, 5_000_000.0);
        let spot: RawTicker = serde_json::from_str(
            r#"{"instType":"SPOT","instId":"ARB-USDT","last":"0.5","volCcy24h":"3000000","vol24h":"6000000"}"#,
        )
        .unwrap();
        assert_eq!(spot.to_ticker().unwrap().vol_usd_24h, 3_000_000.0);
    }
}
