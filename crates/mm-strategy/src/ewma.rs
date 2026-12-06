//! Time-aware exponentially weighted moving average.

use mm_core::Nanos;

/// EWMA whose decay depends on elapsed time, so irregular update rates do not bias it.
#[derive(Clone, Copy, Debug)]
pub struct Ewma {
    tau_ns: f64,
    value: f64,
    last: Option<Nanos>,
}

impl Ewma {
    /// `half_life_secs` must be positive.
    pub fn new(half_life_secs: f64) -> Ewma {
        Ewma {
            tau_ns: half_life_secs.max(1e-6) * 1e9 / std::f64::consts::LN_2,
            value: 0.0,
            last: None,
        }
    }

    pub fn update(&mut self, x: f64, now: Nanos) -> f64 {
        match self.last {
            None => self.value = x,
            Some(t) => {
                let dt = (now.0 - t.0).max(0) as f64;
                let a = 1.0 - (-dt / self.tau_ns).exp();
                self.value += a * (x - self.value);
            }
        }
        self.last = Some(now);
        self.value
    }

    pub fn value(&self) -> Option<f64> {
        self.last.map(|_| self.value)
    }

    pub fn reset(&mut self) {
        self.last = None;
        self.value = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_life() {
        let mut e = Ewma::new(1.0);
        e.update(0.0, Nanos(0));
        let v = e.update(1.0, Nanos::from_secs(1));
        assert!((v - 0.5).abs() < 1e-9, "{v}");
    }
}
