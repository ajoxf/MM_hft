//! Signed position per instrument with average entry, realised P&L, fees and holding age.
//! Base units and USD in `f64`: P&L is reporting maths, never the order path.

use mm_core::{Liquidity, Nanos, Side};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Position {
    /// Signed base units (+ long).
    pub base: f64,
    pub avg_px: f64,
    /// Realised P&L before fees (USD).
    pub realized: f64,
    /// Fees paid (USD, negative = rebate received).
    pub fees: f64,
    pub mark: f64,
    pub volume_usd: f64,
    pub maker_volume_usd: f64,
    pub fills: u64,
    /// When the current non-flat position was opened (inventory age for the hedger).
    #[serde(skip)]
    pub opened_at: Option<Nanos>,
}

const FLAT_EPS: f64 = 1e-9;

impl Position {
    /// Apply a fill; returns the realised P&L it produced (before fees).
    pub fn apply_fill(
        &mut self,
        side: Side,
        px: f64,
        base_qty: f64,
        fee: f64,
        liq: Liquidity,
        now: Nanos,
    ) -> f64 {
        let signed = side.sign() as f64 * base_qty;
        let mut realized = 0.0;
        let was_flat = self.base.abs() < FLAT_EPS;
        if self.base * signed >= 0.0 {
            // Adding (or opening).
            let new = self.base + signed;
            if new.abs() > FLAT_EPS {
                self.avg_px = (self.avg_px * self.base.abs() + px * base_qty) / new.abs();
            }
            self.base = new;
        } else {
            // Reducing, possibly flipping.
            let close = base_qty.min(self.base.abs());
            realized = close * (px - self.avg_px) * self.base.signum();
            let rest = base_qty - close;
            self.base += signed;
            if self.base.abs() < FLAT_EPS {
                self.base = 0.0;
                self.avg_px = 0.0;
                self.opened_at = None;
            } else if rest > FLAT_EPS {
                self.avg_px = px;
                self.opened_at = Some(now);
            }
        }
        if was_flat && self.base.abs() >= FLAT_EPS {
            self.opened_at = Some(now);
        }
        self.realized += realized;
        self.fees += fee;
        self.volume_usd += px * base_qty;
        if liq == Liquidity::Maker {
            self.maker_volume_usd += px * base_qty;
        }
        self.fills += 1;
        if self.mark <= 0.0 {
            self.mark = px;
        }
        realized
    }

    pub fn unrealized(&self) -> f64 {
        if self.base == 0.0 || self.mark <= 0.0 {
            0.0
        } else {
            self.base * (self.mark - self.avg_px)
        }
    }

    pub fn notional(&self) -> f64 {
        self.base * self.mark.max(0.0)
    }

    /// Net P&L after fees, marked to market.
    pub fn net(&self) -> f64 {
        self.realized + self.unrealized() - self.fees
    }

    pub fn age_secs(&self, now: Nanos) -> f64 {
        self.opened_at
            .map(|t| (now.0 - t.0).max(0) as f64 / 1e9)
            .unwrap_or(0.0)
    }

    pub fn is_flat(&self) -> bool {
        self.base.abs() < FLAT_EPS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_flip() {
        let mut p = Position::default();
        let t = Nanos(1);
        p.apply_fill(Side::Buy, 1.0, 100.0, 0.01, Liquidity::Maker, t);
        p.apply_fill(Side::Buy, 1.2, 100.0, 0.01, Liquidity::Maker, t);
        assert!((p.avg_px - 1.1).abs() < 1e-12);
        let r = p.apply_fill(Side::Sell, 1.3, 150.0, 0.01, Liquidity::Taker, Nanos(5));
        assert!((r - 30.0).abs() < 1e-9);
        assert!((p.base - 50.0).abs() < 1e-12);
        // Flip to short 50 at 1.0: realises (1.0 − 1.1) × 50 = −5.
        let r = p.apply_fill(Side::Sell, 1.0, 100.0, 0.0, Liquidity::Maker, Nanos(9));
        assert!((r + 5.0).abs() < 1e-9);
        assert!((p.base + 50.0).abs() < 1e-12 && p.avg_px == 1.0);
        assert_eq!(p.opened_at, Some(Nanos(9)));
        p.mark = 0.9;
        assert!((p.unrealized() - 5.0).abs() < 1e-9);
        assert!((p.net() - (25.0 + 5.0 - 0.03)).abs() < 1e-9);
        assert_eq!(p.fills, 4);
        p.apply_fill(Side::Buy, 0.9, 50.0, 0.0, Liquidity::Maker, Nanos(10));
        assert!(p.is_flat() && p.opened_at.is_none());
    }
}
