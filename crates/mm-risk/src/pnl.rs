//! Desk-level P&L book: equity, peak, day start (00:00 UTC), loss budget, and the daily loss and
//! drawdown checks of §5.7.

use mm_core::Nanos;
use serde::Serialize;

const DAY_NS: i64 = 86_400_000_000_000;

#[derive(Clone, Debug, Serialize)]
pub struct PnlBook {
    pub capital: f64,
    /// Net P&L carried in from earlier runs (from the journal), for the loss budget.
    pub carried_pnl: f64,
    pub peak_equity: f64,
    pub day_start_net: f64,
    pub day: i64,
    /// Per pair: net P&L at the start of the day.
    pub pair_day_start: Vec<f64>,
    pub funding: f64,
}

/// Result of the periodic limit check.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DailyCheck {
    pub desk_day_pnl: f64,
    pub drawdown: f64,
    pub loss_budget_used: f64,
    pub desk_daily_breached: bool,
    pub drawdown_breached: bool,
    pub loss_budget_breached: bool,
    pub new_day: bool,
}

impl PnlBook {
    pub fn new(capital: f64, carried_pnl: f64, now: Nanos) -> PnlBook {
        PnlBook {
            capital,
            carried_pnl,
            peak_equity: capital + carried_pnl,
            day_start_net: 0.0,
            day: now.0.div_euclid(DAY_NS),
            pair_day_start: Vec::new(),
            funding: 0.0,
        }
    }

    pub fn ensure_pairs(&mut self, n: usize, current: impl Fn(usize) -> f64) {
        while self.pair_day_start.len() < n {
            let i = self.pair_day_start.len();
            self.pair_day_start.push(current(i));
        }
    }

    pub fn equity(&self, session_net: f64) -> f64 {
        self.capital + self.carried_pnl + session_net - self.funding
    }

    pub fn pair_day_pnl(&self, pair: usize, pair_net: f64) -> f64 {
        pair_net - self.pair_day_start.get(pair).copied().unwrap_or(0.0)
    }

    /// Call on the engine timer with the session's net P&L (all pairs, after fees).
    pub fn check(
        &mut self,
        session_net: f64,
        pair_nets: &[f64],
        now: Nanos,
        desk_daily_loss: f64,
        max_drawdown: f64,
        loss_budget: f64,
    ) -> DailyCheck {
        let mut c = DailyCheck::default();
        let day = now.0.div_euclid(DAY_NS);
        if day != self.day {
            self.day = day;
            self.day_start_net = session_net;
            self.pair_day_start.clear();
            self.pair_day_start.extend_from_slice(pair_nets);
            c.new_day = true;
        }
        let eq = self.equity(session_net);
        if eq > self.peak_equity {
            self.peak_equity = eq;
        }
        c.desk_day_pnl = session_net - self.day_start_net;
        c.drawdown = (self.peak_equity - eq).max(0.0);
        c.loss_budget_used = (-(self.carried_pnl + session_net - self.funding)).max(0.0);
        c.desk_daily_breached = -c.desk_day_pnl >= desk_daily_loss;
        c.drawdown_breached = c.drawdown >= max_drawdown;
        c.loss_budget_breached = c.loss_budget_used >= loss_budget;
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_and_day_roll() {
        let t0 = Nanos(DAY_NS * 100 + 1);
        let mut b = PnlBook::new(50_000.0, -1000.0, t0);
        b.ensure_pairs(2, |_| 0.0);
        let c = b.check(100.0, &[50.0, 50.0], t0, 250.0, 2500.0, 5000.0);
        assert!(!c.desk_daily_breached && c.loss_budget_used == 900.0);
        let c = b.check(-300.0, &[-100.0, -200.0], t0, 250.0, 2500.0, 5000.0);
        assert!(c.desk_daily_breached);
        assert!((c.drawdown - 400.0).abs() < 1e-9);
        assert!((b.pair_day_pnl(0, -100.0) + 100.0).abs() < 1e-9);
        let next = Nanos(t0.0 + DAY_NS);
        let c = b.check(-200.0, &[-100.0, -100.0], next, 250.0, 2500.0, 5000.0);
        assert!(c.new_day && !c.desk_daily_breached);
        assert_eq!(b.pair_day_pnl(0, -100.0), 0.0);
        let c = b.check(-4100.0, &[0.0, 0.0], next, 1e9, 1e9, 5000.0);
        assert!(c.loss_budget_breached);
    }
}
