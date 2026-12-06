//! Fixed-capacity, `Copy` symbol string so instrument ids never allocate on the hot path.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Maximum symbol length. OKX instIds such as `1000SATS-USDT-SWAP` fit comfortably.
pub const SYMBOL_CAP: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SymbolError {
    #[error("symbol is empty")]
    Empty,
    #[error("symbol '{0}' is longer than {SYMBOL_CAP} bytes")]
    TooLong(String),
    #[error("symbol '{0}' contains a character outside [A-Za-z0-9-_.]")]
    BadChar(String),
}

/// An ASCII symbol stored inline (`[u8; 32]` + length).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Symbol {
    len: u8,
    bytes: [u8; SYMBOL_CAP],
}

impl Symbol {
    pub fn new(s: &str) -> Result<Symbol, SymbolError> {
        if s.is_empty() {
            return Err(SymbolError::Empty);
        }
        if s.len() > SYMBOL_CAP {
            return Err(SymbolError::TooLong(s.to_owned()));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(SymbolError::BadChar(s.to_owned()));
        }
        let mut bytes = [0u8; SYMBOL_CAP];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        // Length is ≤ 32 so the cast cannot truncate.
        Ok(Symbol {
            len: s.len() as u8,
            bytes,
        })
    }

    pub fn as_str(&self) -> &str {
        // Construction only admits ASCII, so this never fails; fall back to "" defensively
        // rather than panic.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Symbol({})", self.as_str())
    }
}

impl Serialize for Symbol {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Symbol::new(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_limits() {
        let s = Symbol::new("1000SATS-USDT-SWAP").unwrap();
        assert_eq!(s.as_str(), "1000SATS-USDT-SWAP");
        assert_eq!(format!("{s}"), "1000SATS-USDT-SWAP");
        assert_eq!(Symbol::new(""), Err(SymbolError::Empty));
        assert!(matches!(
            Symbol::new(&"A".repeat(33)),
            Err(SymbolError::TooLong(_))
        ));
        assert!(matches!(
            Symbol::new("BTC USDT"),
            Err(SymbolError::BadChar(_))
        ));
        let json = serde_yaml::to_string(&s).unwrap();
        let back: Symbol = serde_yaml::from_str(&json).unwrap();
        assert_eq!(back, s);
    }
}
