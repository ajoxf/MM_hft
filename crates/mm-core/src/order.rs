//! Order-path types: client order ids, order requests, order states and fills.

use crate::clock::Nanos;
use crate::instrument::InstrumentId;
use crate::num::{Px, Qty};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Which side of the book.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    /// +1 for buy, −1 for sell: inventory change per unit filled.
    pub const fn sign(self) -> i64 {
        match self {
            Side::Buy => 1,
            Side::Sell => -1,
        }
    }

    pub const fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const CLORDID_CAP: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClOrdIdError {
    #[error("strategy tag must be 1–4 ASCII alphanumerics, got '{0}'")]
    BadStrategy(String),
    #[error("client order id '{0}' is not 1–32 ASCII alphanumerics")]
    BadId(String),
}

/// Client order id. Brief §4.1 asks for `"{strategy}-{pair}-{epoch_ms}-{seq}"`, but OKX
/// `clOrdId` accepts only case-sensitive alphanumerics (max 32), so the four fields are
/// concatenated without separators as fixed-width base-36: `SSSS` (1–4 chars) + pair (3) +
/// epoch ms (9) + seq (6). Example: `mm01` `00a` `mf3k2p1c0` `0000z1`. Unique per process
/// restart because epoch ms is in it; idempotent because we persist it before sending.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClOrdId {
    len: u8,
    bytes: [u8; CLORDID_CAP],
}

const B36: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

fn push_b36(buf: &mut [u8; CLORDID_CAP], at: &mut usize, mut v: u64, width: usize) {
    for i in (0..width).rev() {
        buf[*at + i] = B36[(v % 36) as usize];
        v /= 36;
    }
    *at += width;
}

impl ClOrdId {
    /// Build an id. `pair_idx` wraps at 36³ and `seq` at 36⁶; epoch ms fits 9 base-36
    /// digits until the year 5188.
    pub fn build(
        strategy: &str,
        pair_idx: u16,
        epoch_ms: u64,
        seq: u32,
    ) -> Result<ClOrdId, ClOrdIdError> {
        if strategy.is_empty()
            || strategy.len() > 4
            || !strategy.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(ClOrdIdError::BadStrategy(strategy.to_owned()));
        }
        let mut bytes = [0u8; CLORDID_CAP];
        bytes[..strategy.len()].copy_from_slice(strategy.as_bytes());
        let mut at = strategy.len();
        push_b36(&mut bytes, &mut at, u64::from(pair_idx) % 46_656, 3);
        push_b36(&mut bytes, &mut at, epoch_ms, 9);
        push_b36(&mut bytes, &mut at, u64::from(seq) % 2_176_782_336, 6);
        Ok(ClOrdId {
            len: at as u8,
            bytes,
        })
    }

    /// Wrap an id received from the venue.
    pub fn parse(s: &str) -> Result<ClOrdId, ClOrdIdError> {
        if s.is_empty() || s.len() > CLORDID_CAP || !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(ClOrdIdError::BadId(s.to_owned()));
        }
        let mut bytes = [0u8; CLORDID_CAP];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        Ok(ClOrdId {
            len: s.len() as u8,
            bytes,
        })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

impl fmt::Display for ClOrdId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for ClOrdId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClOrdId({})", self.as_str())
    }
}

impl Serialize for ClOrdId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ClOrdId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        ClOrdId::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdType {
    /// Every quote. Rejected by the venue instead of crossing (§2A.1).
    PostOnly,
    Limit,
    Ioc,
    Market,
}

impl OrdType {
    pub const fn can_take(self) -> bool {
        !matches!(self, OrdType::PostOnly)
    }
}

/// Why an order exists. Taker orders must carry a reason that allows taking (§2A.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderReason {
    Quote,
    PassiveHedge,
    AggressiveHedge,
    KillSwitchFlatten,
    Manual,
    OrderTest,
}

impl OrderReason {
    /// Only forced hedges, kill-switch flattening, manual action and the order test suite
    /// may cross the spread.
    pub const fn may_take(self) -> bool {
        matches!(
            self,
            OrderReason::AggressiveHedge
                | OrderReason::KillSwitchFlatten
                | OrderReason::Manual
                | OrderReason::OrderTest
        )
    }
}

/// An order the engine wants to send. Passes the risk gate before it reaches a connector.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderRequest {
    pub cl_ord_id: ClOrdId,
    pub inst: InstrumentId,
    pub side: Side,
    pub ord_type: OrdType,
    /// `None` only for market orders.
    pub px: Option<Px>,
    pub qty: Qty,
    pub reduce_only: bool,
    pub reason: OrderReason,
}

impl OrderRequest {
    /// Structural policy check that does not need market state: taker order types only for
    /// reasons that allow taking, a price on everything but market orders, positive size.
    pub fn policy_violation(&self) -> Option<&'static str> {
        if self.qty.0 <= 0 {
            return Some("size must be positive");
        }
        if self.ord_type.can_take() && !self.reason.may_take() {
            return Some("taker order type used for a reason that must stay maker-only");
        }
        match (self.ord_type, self.px) {
            (OrdType::Market, Some(_)) => Some("market order must not carry a price"),
            (OrdType::Market, None) => None,
            (_, None) => Some("limit-style order requires a price"),
            (_, Some(p)) if p.0 <= 0 => Some("price must be positive"),
            _ => None,
        }
    }
}

/// Final state of an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Filled,
    Cancelled,
    Rejected,
    Expired,
}

/// Order lifecycle (§5.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderState {
    PendingNew,
    Live,
    PartiallyFilled,
    PendingCancel,
    PendingAmend,
    Done(TerminalState),
}

impl OrderState {
    pub const fn is_done(self) -> bool {
        matches!(self, OrderState::Done(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Liquidity {
    Maker,
    Taker,
}

/// One execution against one of our orders.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fill {
    pub inst: InstrumentId,
    pub cl_ord_id: ClOrdId,
    pub exch_order_id: u64,
    pub trade_id: u64,
    pub side: Side,
    pub px: Px,
    pub qty: Qty,
    pub liquidity: Liquidity,
    /// Fee paid in quote currency; negative means a rebate was received.
    pub fee: f64,
    pub exch_ts: Nanos,
    pub recv_ts: Nanos,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol::Symbol;
    use crate::venue::Venue;

    #[test]
    fn clordid_is_okx_compatible() {
        let id = ClOrdId::build("mm01", 10, 1_796_000_000_000, 1_234_567).unwrap();
        let s = id.as_str();
        assert!(
            s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric()),
            "{s}"
        );
        assert_eq!(s.len(), 4 + 3 + 9 + 6);
        assert!(s.starts_with("mm0100a"));
        assert_eq!(ClOrdId::parse(s).unwrap(), id);
        assert!(ClOrdId::build("mm-1", 0, 0, 0).is_err());
        assert!(ClOrdId::parse("a-b").is_err());
        // Different seq → different id.
        assert_ne!(
            ClOrdId::build("mm", 1, 5, 1).unwrap(),
            ClOrdId::build("mm", 1, 5, 2).unwrap()
        );
    }

    #[test]
    fn policy_blocks_taker_quotes() {
        let mut r = OrderRequest {
            cl_ord_id: ClOrdId::parse("x1").unwrap(),
            inst: InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap()),
            side: Side::Buy,
            ord_type: OrdType::PostOnly,
            px: Some(Px(100)),
            qty: Qty(1),
            reduce_only: false,
            reason: OrderReason::Quote,
        };
        assert_eq!(r.policy_violation(), None);
        r.ord_type = OrdType::Ioc;
        assert!(r.policy_violation().is_some());
        r.reason = OrderReason::AggressiveHedge;
        assert_eq!(r.policy_violation(), None);
        r.qty = Qty(0);
        assert!(r.policy_violation().is_some());
    }
}
