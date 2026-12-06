//! Normalised events that connectors hand to the engine, recorder and backtester.
//!
//! Connectors convert venue units here: OKX contracts become lots of the instrument, and
//! reference-venue prices are rescaled to the OKX instrument they serve (e.g. Binance
//! `1000PEPEUSDT` ÷ 1000), so consumers never deal with venue quirks.

use crate::clock::Nanos;
use crate::instrument::InstrumentId;
use crate::num::{Px, Qty};
use crate::order::Side;
use crate::venue::Venue;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BookUpdateKind {
    /// Replace the whole book.
    Snapshot,
    /// Apply level changes; a zero quantity deletes the level.
    Delta,
}

/// One L2 book message for a trading-venue instrument, on the instrument's grids.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BookUpdate {
    pub inst: InstrumentId,
    pub kind: BookUpdateKind,
    /// The venue's "previous sequence" field when it has one (OKX `prevSeqId`).
    pub prev_seq: Option<i64>,
    pub seq: i64,
    pub bids: Vec<(Px, Qty)>,
    pub asks: Vec<(Px, Qty)>,
    pub exch_ts: Nanos,
    pub recv_ts: Nanos,
}

/// A public trade print on a trading-venue instrument.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TradePrint {
    pub inst: InstrumentId,
    pub px: Px,
    pub qty: Qty,
    /// Aggressor (taker) side.
    pub taker_side: Side,
    pub trade_id: u64,
    pub exch_ts: Nanos,
    pub recv_ts: Nanos,
}

/// Best bid/ask from a reference venue, in the units of the OKX instrument it references.
/// `f64` is fine here: reference prices only feed model maths, never the order path.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefQuote {
    pub ref_venue: Venue,
    /// The OKX instrument this reference serves.
    pub inst: InstrumentId,
    pub bid: f64,
    pub bid_qty: f64,
    pub ask: f64,
    pub ask_qty: f64,
    pub update_id: i64,
    pub exch_ts: Nanos,
    pub recv_ts: Nanos,
}

impl RefQuote {
    pub fn mid(&self) -> f64 {
        0.5 * (self.bid + self.ask)
    }
}

/// A public trade on a reference venue, rescaled like [`RefQuote`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefTrade {
    pub ref_venue: Venue,
    pub inst: InstrumentId,
    pub px: f64,
    pub qty_base: f64,
    pub taker_side: Side,
    pub exch_ts: Nanos,
    pub recv_ts: Nanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedState {
    Connected,
    /// Socket lost; every book from this connection must be treated as stale.
    Disconnected,
    /// A sequence gap or crossed book: this instrument's book was dropped and a fresh
    /// snapshot requested (§4.1).
    Resyncing,
}

/// Health of a feed connection or of one instrument on it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedStatus {
    pub venue: Venue,
    /// Connection label, e.g. "okx-public-0".
    pub conn: String,
    pub inst: Option<InstrumentId>,
    pub state: FeedState,
    pub detail: String,
    pub ts: Nanos,
}

/// Everything a market-data connector can emit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MarketEvent {
    Book(BookUpdate),
    Trade(TradePrint),
    Ref(RefQuote),
    RefTrade(RefTrade),
    Status(FeedStatus),
}
