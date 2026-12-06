//! Public reference feeds (Binance, Bybit). Read-only by design: these venues have no
//! accounts, no keys and no order code in this system (brief §0, §4.3).
//!
//! Each OKX instrument is mapped to the reference venue's USDT perpetual for the same base
//! asset. Low-priced tokens are often listed with a multiplier prefix (`1000PEPEUSDT`), so a
//! mapping carries `price_mult`: reference price = OKX price × price_mult. Feeds divide by it
//! before emitting, so consumers always see OKX units.

pub mod binance;
pub mod bybit;

use mm_core::config::RefOverride;
use mm_core::{Instrument, InstrumentId};
use std::collections::HashSet;

/// One OKX instrument served by a reference symbol.
#[derive(Clone, Debug, PartialEq)]
pub struct RefTarget {
    pub okx: InstrumentId,
    pub ref_symbol: String,
    pub price_mult: f64,
}

/// Multiplier prefixes tried in order when the plain symbol is not listed.
pub const MULT_PREFIXES: [(&str, f64); 5] = [
    ("", 1.0),
    ("1000", 1e3),
    ("10000", 1e4),
    ("1000000", 1e6),
    ("1M", 1e6),
];

/// Find the reference symbol for `base`/`quote` among `available` venue symbols.
pub fn find_symbol(base: &str, quote: &str, available: &HashSet<String>) -> Option<(String, f64)> {
    MULT_PREFIXES.iter().find_map(|(p, m)| {
        let s = format!(
            "{p}{}{}",
            base.to_ascii_uppercase(),
            quote.to_ascii_uppercase()
        );
        available.contains(&s).then_some((s, *m))
    })
}

/// Map OKX instruments to reference symbols. Returns the targets and the OKX instIds that
/// have no reference on this venue (they fall back to the local microprice, spreads ×2).
pub fn build_targets(
    okx: &[Instrument],
    available: &HashSet<String>,
    override_for: impl Fn(&str) -> Option<RefOverride>,
) -> (Vec<RefTarget>, Vec<String>) {
    let mut targets = Vec::new();
    let mut missing = Vec::new();
    for i in okx {
        let found = match override_for(i.id.symbol.as_str()) {
            Some(o) if available.contains(&o.symbol) && o.price_mult > 0.0 => {
                Some((o.symbol, o.price_mult))
            }
            Some(_) => None, // a wrong override must not silently fall back to a guess
            None => find_symbol(i.base.as_str(), i.quote.as_str(), available),
        };
        match found {
            Some((ref_symbol, price_mult)) => targets.push(RefTarget {
                okx: i.id,
                ref_symbol,
                price_mult,
            }),
            None => missing.push(i.id.symbol.as_str().to_owned()),
        }
    }
    (targets, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::parse::tests::arb_swap;

    #[test]
    fn mapping_with_multipliers_and_overrides() {
        let avail: HashSet<String> = ["1000PEPEUSDT", "ARBUSDT", "XUSDT"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            find_symbol("pepe", "USDT", &avail),
            Some(("1000PEPEUSDT".into(), 1000.0))
        );
        assert_eq!(
            find_symbol("ARB", "USDT", &avail),
            Some(("ARBUSDT".into(), 1.0))
        );
        assert_eq!(find_symbol("NOPE", "USDT", &avail), None);

        let arb = arb_swap();
        let (t, m) = build_targets(std::slice::from_ref(&arb), &avail, |_| None);
        assert_eq!((t.len(), m.len()), (1, 0));
        let bad = |_: &str| {
            Some(RefOverride {
                symbol: "ZZZUSDT".into(),
                price_mult: 1.0,
            })
        };
        let (t, m) = build_targets(std::slice::from_ref(&arb), &avail, bad);
        assert_eq!((t.len(), m.len()), (0, 1));
        let good = |_: &str| {
            Some(RefOverride {
                symbol: "XUSDT".into(),
                price_mult: 10.0,
            })
        };
        let (t, _) = build_targets(&[arb], &avail, good);
        assert_eq!(t[0].ref_symbol, "XUSDT");
    }
}
