//! Desk state and risk events (§5.8). Each automatic trigger produces a [`RiskEvent`] that is
//! written to `risk_events`, shown in the event log and sent to Telegram.

use mm_core::Nanos;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    Info,
    Warn,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RiskEvent {
    pub ts: Nanos,
    pub severity: Severity,
    /// Short machine name of the trigger, e.g. `stale_book`, `desk_daily_loss`.
    pub trigger: &'static str,
    /// What it applies to: an instrument, a venue or `desk`.
    pub scope: String,
    /// Plain English: what happened.
    pub message: String,
    /// Plain English: what the system did.
    pub action: String,
}

/// Desk-wide trading state.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", content = "reason")]
pub enum DeskState {
    /// Quoting normally (pairs may still be pulled individually).
    Running,
    /// Operator switched quoting off; nothing is flattened.
    QuotingOff,
    /// Pull all quotes, flatten inventory, wait for an operator resume.
    Flatten(String),
    /// Pull all quotes and stop; flattening only if the operator asks. Needs operator resume
    /// (loss budget: config edit).
    Halted(String),
}

impl DeskState {
    pub fn quoting_allowed(&self) -> bool {
        matches!(self, DeskState::Running)
    }

    pub fn halted(&self) -> bool {
        matches!(self, DeskState::Flatten(_) | DeskState::Halted(_))
    }

    pub fn label(&self) -> &'static str {
        match self {
            DeskState::Running => "RUNNING",
            DeskState::QuotingOff => "QUOTING OFF",
            DeskState::Flatten(_) => "FLATTENING",
            DeskState::Halted(_) => "HALTED",
        }
    }
}

/// Reject rate over a sliding 60 s window in 1 s buckets (post-only rejects excluded).
#[derive(Clone, Debug)]
pub struct ErrorRateWindow {
    buckets: [(u32, u32); 60],
    sec: i64,
}

impl Default for ErrorRateWindow {
    fn default() -> Self {
        ErrorRateWindow {
            buckets: [(0, 0); 60],
            sec: 0,
        }
    }
}

impl ErrorRateWindow {
    fn roll(&mut self, now: Nanos) {
        let s = now.0.div_euclid(1_000_000_000);
        if s <= self.sec {
            return;
        }
        let gap = (s - self.sec).min(60);
        for k in 1..=gap {
            let idx = (self.sec + k).rem_euclid(60) as usize;
            self.buckets[idx] = (0, 0);
        }
        self.sec = s;
    }

    /// Count one order outcome (ack or reject).
    pub fn record(&mut self, now: Nanos, is_error: bool) {
        self.roll(now);
        let b = &mut self.buckets[self.sec.rem_euclid(60) as usize];
        b.0 += 1;
        if is_error {
            b.1 += 1;
        }
    }

    /// (orders, errors, rate) over the window.
    pub fn rate(&mut self, now: Nanos) -> (u32, u32, f64) {
        self.roll(now);
        let (n, e) = self
            .buckets
            .iter()
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        (
            n,
            e,
            if n == 0 {
                0.0
            } else {
                f64::from(e) / f64::from(n)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_window() {
        let mut w = ErrorRateWindow::default();
        for i in 0..10 {
            w.record(Nanos::from_secs(100), i < 3);
        }
        assert_eq!(w.rate(Nanos::from_secs(100)), (10, 3, 0.3));
        assert_eq!(w.rate(Nanos::from_secs(159)).0, 10);
        assert_eq!(w.rate(Nanos::from_secs(161)).0, 0);
        assert!(DeskState::Halted("x".into()).halted());
        assert!(!DeskState::QuotingOff.quoting_allowed());
    }
}
