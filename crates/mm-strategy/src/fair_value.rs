//! Fair value = blend of the local microprice and the lead venue's mid, the lead corrected by an
//! EWMA of the local-minus-lead basis (§1.3). The lead venue is Binance when fresh, else Bybit.

use crate::ewma::Ewma;
use mm_core::Nanos;

/// Reference venues in order of preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefSource {
    Binance = 0,
    Bybit = 1,
}

#[derive(Clone, Copy, Debug, Default)]
struct RefSlot {
    mid: f64,
    recv: Nanos,
    valid: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FvOutput {
    pub fair_value: f64,
    /// The lead mid after basis correction, when a fresh lead exists.
    pub lead_adj: Option<f64>,
    /// Which lead venue was used.
    pub lead: Option<RefSource>,
    /// |raw lead mid / local mid − 1|; 0 without a fresh lead.
    pub divergence: f64,
    /// The pair has a reference mapping but no fresh reference right now.
    pub ref_stale: bool,
}

#[derive(Clone, Debug)]
pub struct FairValue {
    ref_weight: f64,
    stale_ns: i64,
    has_mapping: bool,
    refs: [RefSlot; 2],
    basis: Ewma,
    local_mid: f64,
    micro: f64,
    local_ts: Nanos,
}

impl FairValue {
    /// `has_mapping` = at least one reference venue serves this pair.
    pub fn new(
        ref_weight: f64,
        basis_half_life_secs: f64,
        stale_ms: u64,
        has_mapping: bool,
    ) -> Self {
        FairValue {
            ref_weight,
            stale_ns: (stale_ms as i64) * 1_000_000,
            has_mapping,
            refs: [RefSlot::default(); 2],
            basis: Ewma::new(basis_half_life_secs),
            local_mid: 0.0,
            micro: 0.0,
            local_ts: Nanos(0),
        }
    }

    pub fn has_mapping(&self) -> bool {
        self.has_mapping
    }

    pub fn set_has_mapping(&mut self, v: bool) {
        self.has_mapping = v;
    }

    /// Local book changed: mid and microprice in price units.
    pub fn on_local(&mut self, mid: f64, micro: f64, now: Nanos) {
        if !(mid > 0.0 && micro > 0.0) {
            return;
        }
        self.local_mid = mid;
        self.micro = micro;
        self.local_ts = now;
        if let Some((_, lead)) = self.fresh_lead(now) {
            self.basis.update(lead / mid - 1.0, now);
        }
    }

    pub fn on_ref(&mut self, src: RefSource, mid: f64, now: Nanos) {
        if mid > 0.0 && mid.is_finite() {
            self.refs[src as usize] = RefSlot {
                mid,
                recv: now,
                valid: true,
            };
        }
    }

    /// Drop the local view (book invalidated).
    pub fn clear_local(&mut self) {
        self.local_mid = 0.0;
        self.micro = 0.0;
    }

    fn fresh_lead(&self, now: Nanos) -> Option<(RefSource, f64)> {
        [RefSource::Binance, RefSource::Bybit]
            .into_iter()
            .find_map(|s| {
                let r = self.refs[s as usize];
                (r.valid && now.0 - r.recv.0 <= self.stale_ns).then_some((s, r.mid))
            })
    }

    /// Current fair value; `None` without a local book.
    pub fn compute(&self, now: Nanos) -> Option<FvOutput> {
        if self.micro <= 0.0 {
            return None;
        }
        match self.fresh_lead(now) {
            Some((src, lead)) => {
                let basis = self.basis.value().unwrap_or(lead / self.local_mid - 1.0);
                let lead_adj = lead / (1.0 + basis);
                let w = self.ref_weight;
                Some(FvOutput {
                    fair_value: w * lead_adj + (1.0 - w) * self.micro,
                    lead_adj: Some(lead_adj),
                    lead: Some(src),
                    divergence: (lead / self.local_mid - 1.0).abs(),
                    ref_stale: false,
                })
            }
            None => Some(FvOutput {
                fair_value: self.micro,
                lead_adj: None,
                lead: None,
                divergence: 0.0,
                ref_stale: self.has_mapping,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_and_corrects_basis() {
        let mut f = FairValue::new(0.5, 10.0, 1000, true);
        let t = Nanos::from_secs(1);
        // Lead sits 10 bps above local persistently: the basis absorbs it.
        f.on_ref(RefSource::Binance, 1.001, t);
        f.on_local(1.0, 1.0, t);
        let o = f.compute(t).unwrap();
        assert!((o.fair_value - 1.0).abs() < 1e-9, "{o:?}");
        assert!((o.divergence - 0.001).abs() < 1e-9);
        // Lead jumps 20 bps: fair value moves half of it (weight 0.5).
        f.on_ref(RefSource::Binance, 1.003, t);
        let o = f.compute(t).unwrap();
        assert!((o.fair_value - (0.5 * 1.003 / 1.001 + 0.5)).abs() < 1e-9);
        // Stale reference: microprice only, flagged.
        let later = Nanos::from_secs(3);
        let o = f.compute(later).unwrap();
        assert!(o.ref_stale && o.lead.is_none());
        assert_eq!(o.fair_value, 1.0);
        // Bybit takes over when Binance is stale.
        f.on_ref(RefSource::Bybit, 1.0, later);
        assert_eq!(f.compute(later).unwrap().lead, Some(RefSource::Bybit));
    }

    #[test]
    fn no_mapping_is_not_stale() {
        let mut f = FairValue::new(0.6, 10.0, 1000, false);
        f.on_local(2.0, 2.01, Nanos(1));
        let o = f.compute(Nanos(1)).unwrap();
        assert!(!o.ref_stale);
        assert_eq!(o.fair_value, 2.01);
    }
}
