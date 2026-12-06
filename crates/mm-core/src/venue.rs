//! Trading and reference venues.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A venue we either trade on (OKX, Sim) or read public reference data from (Binance, Bybit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum Venue {
    /// The only trading venue (brief §0).
    Okx = 1,
    /// Public market data only: fair-value reference, no account, no keys.
    Binance = 2,
    /// Public market data only: fair-value reference, no account, no keys.
    Bybit = 3,
    /// Paper exchange used in Phase 2 and tests.
    Sim = 4,
}

impl Venue {
    pub const ALL: [Venue; 4] = [Venue::Okx, Venue::Binance, Venue::Bybit, Venue::Sim];

    /// Whether we are allowed to send orders here. Reference venues are read-only by design.
    pub const fn is_trading(self) -> bool {
        matches!(self, Venue::Okx | Venue::Sim)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Venue::Okx => "okx",
            Venue::Binance => "binance",
            Venue::Bybit => "bybit",
            Venue::Sim => "sim",
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Venue> {
        match v {
            1 => Some(Venue::Okx),
            2 => Some(Venue::Binance),
            3 => Some(Venue::Bybit),
            4 => Some(Venue::Sim),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Venue> {
        Venue::ALL
            .into_iter()
            .find(|v| v.as_str().eq_ignore_ascii_case(s))
    }
}

impl fmt::Display for Venue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u8_round_trip() {
        for v in Venue::ALL {
            assert_eq!(Venue::from_u8(v.as_u8()), Some(v));
            assert_eq!(Venue::parse(v.as_str()), Some(v));
        }
        assert_eq!(Venue::from_u8(0), None);
        assert!(!Venue::Binance.is_trading());
    }
}
