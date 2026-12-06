//! Session statistics (§5.6) and the intraday P&L series for the dashboard chart.

use serde::Serialize;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct PnlPoint {
    pub ts_ms: i64,
    pub net: f64,
    pub spread_income: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SessionStats {
    pub fills: u64,
    pub maker_fills: u64,
    pub volume_usd: f64,
    pub maker_volume_usd: f64,
    pub spread_income_usd: f64,
    pub markout5_usd: f64,
    pub round_trips: u64,
    pub hold_ms_sum: f64,
    pub post_only_rejects: u64,
    pub other_rejects: u64,
    #[serde(skip)]
    pub series: VecDeque<PnlPoint>,
}

impl SessionStats {
    pub fn maker_share(&self) -> f64 {
        if self.volume_usd > 0.0 {
            self.maker_volume_usd / self.volume_usd
        } else {
            0.0
        }
    }

    /// Fills ÷ orders sent.
    pub fn fill_ratio(&self, orders_sent: u64) -> f64 {
        if orders_sent > 0 {
            self.fills as f64 / orders_sent as f64
        } else {
            0.0
        }
    }

    /// 5 s markout loss ÷ spread income (0 when markouts are gains).
    pub fn markout_ratio(&self) -> f64 {
        markout_ratio(self.markout5_usd, self.spread_income_usd)
    }

    pub fn avg_hold_ms(&self) -> f64 {
        if self.round_trips > 0 {
            self.hold_ms_sum / self.round_trips as f64
        } else {
            0.0
        }
    }

    /// Append a chart point (once a minute); keeps one day.
    pub fn push_point(&mut self, p: PnlPoint) {
        if self.series.len() >= 1440 {
            self.series.pop_front();
        }
        self.series.push_back(p);
    }
}

pub fn markout_ratio(markout_usd: f64, spread_income_usd: f64) -> f64 {
    if spread_income_usd > 0.0 {
        (-markout_usd).max(0.0) / spread_income_usd
    } else if markout_usd < 0.0 {
        f64::INFINITY
    } else {
        0.0
    }
}

/// Sharpe of daily P&L (annualised with √365, crypto trades every day). `None` under 2 days.
pub fn sharpe_daily(daily: &[f64]) -> Option<f64> {
    if daily.len() < 2 {
        return None;
    }
    let n = daily.len() as f64;
    let mean = daily.iter().sum::<f64>() / n;
    let var = daily.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (var > 0.0).then(|| mean / var.sqrt() * 365f64.sqrt())
}

/// Largest peak-to-trough fall of a cumulative series.
pub fn max_drawdown(cum: impl IntoIterator<Item = f64>) -> f64 {
    let mut peak = f64::NEG_INFINITY;
    let mut dd: f64 = 0.0;
    for v in cum {
        peak = peak.max(v);
        dd = dd.max(peak - v);
    }
    dd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats() {
        let s = SessionStats {
            fills: 20,
            volume_usd: 100.0,
            maker_volume_usd: 96.0,
            spread_income_usd: 10.0,
            markout5_usd: -4.0,
            ..Default::default()
        };
        assert_eq!(s.maker_share(), 0.96);
        assert_eq!(s.fill_ratio(100), 0.2);
        assert_eq!(s.markout_ratio(), 0.4);
        assert_eq!(markout_ratio(2.0, 10.0), 0.0);
        assert!(sharpe_daily(&[1.0]).is_none());
        assert!(sharpe_daily(&[1.0, 2.0, 3.0]).unwrap() > 0.0);
        assert_eq!(max_drawdown([0.0, 5.0, 2.0, 6.0, 1.0]), 5.0);
    }
}
