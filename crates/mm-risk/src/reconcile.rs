//! Position reconciliation (§5.8: local vs exchange position differing beyond one lot pulls
//! all quotes and needs an operator resume).

use mm_core::Qty;

/// True when local and venue positions differ by more than `tolerance` lots.
pub fn position_mismatch(local: Qty, venue: Qty, tolerance: i64) -> bool {
    (local.0 - venue.0).abs() > tolerance
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tolerance() {
        assert!(!position_mismatch(Qty(10), Qty(11), 1));
        assert!(position_mismatch(Qty(10), Qty(12), 1));
        assert!(position_mismatch(Qty(-3), Qty(3), 1));
    }
}
