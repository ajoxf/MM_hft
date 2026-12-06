//! Paper trading: the paper exchange (queue-model fills) as the venue, and either the
//! synthetic market or live OKX public data as the market source.

use crate::core::{ExecVenue, MarketSource};
use mm_core::{AccountState, ExecEvent, MarketEvent, Nanos, OrderAction};
use mm_exchange::sim::SimExchange;
use mm_exchange::sim::synthetic::Synthetic;

pub struct SimVenue(pub SimExchange);

impl ExecVenue for SimVenue {
    fn on_market(&mut self, ev: &MarketEvent) {
        self.0.on_market(ev);
    }
    fn submit(&mut self, actions: &[OrderAction], now: Nanos) {
        for a in actions {
            self.0.submit(*a, now);
        }
    }
    fn poll(&mut self, now: Nanos, out: &mut Vec<ExecEvent>) {
        self.0.advance(now);
        self.0.poll(now, out);
    }
    fn cancel_all_now(&mut self, now: Nanos) {
        self.0.cancel_all_now(now);
    }
    fn account_state(&mut self, _now: Nanos) -> Option<AccountState> {
        // Only a settled exchange is comparable: with messages in flight the two views differ
        // for an innocent reason.
        self.0.next_due().is_none().then(|| self.0.account_state())
    }
    fn link_up(&self) -> bool {
        self.0.connected
    }
}

pub struct SyntheticSource(pub Synthetic);

impl MarketSource for SyntheticSource {
    fn poll(&mut self, now: Nanos, out: &mut Vec<MarketEvent>) {
        self.0.advance(now, out);
    }
}
