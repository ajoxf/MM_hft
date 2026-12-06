//! Exact decimal parsing and integer fixed-point prices and sizes.
//!
//! Exchanges send prices and sizes as decimal strings ("0.000123", "415"). We parse them
//! exactly into [`Dec`] and then onto the instrument's grid ([`Grid`]) as integer units:
//! [`Px`] = number of ticks, [`Qty`] = number of lots. All order-path arithmetic is integer.
//! Converting from model `f64` back onto the grid always takes an explicit [`Rounding`] so a
//! bid is never rounded up into the spread and an ask never rounded down.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

/// Maximum number of fractional digits we accept. 18 keeps every scaled mantissa in `i128`.
pub const MAX_EXP: u8 = 18;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NumError {
    #[error("'{0}' is not a plain decimal number")]
    Malformed(String),
    #[error("'{0}' has more than {MAX_EXP} fractional digits or overflows i64")]
    OutOfRange(String),
    #[error("value {value} is not a whole multiple of step {step}")]
    OffGrid { value: Dec, step: Dec },
    #[error("grid step must be positive, got {0}")]
    NonPositiveStep(Dec),
    #[error("float {0} is not finite or overflows the grid")]
    BadFloat(f64),
    #[error("arithmetic overflow")]
    Overflow,
}

/// Exact decimal `mantissa × 10^-exp`. Trailing fractional zeros are stripped on parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Dec {
    pub mantissa: i64,
    pub exp: u8,
}

const POW10: [i128; 38] = {
    let mut t = [1i128; 38];
    let mut i = 1;
    while i < 38 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

impl Dec {
    pub const ZERO: Dec = Dec {
        mantissa: 0,
        exp: 0,
    };
    pub const ONE: Dec = Dec {
        mantissa: 1,
        exp: 0,
    };

    pub const fn new(mantissa: i64, exp: u8) -> Dec {
        Dec { mantissa, exp }
    }

    /// Parse a plain decimal string ("-12.3400", "0.001", "415"). Exponent notation is
    /// rejected on purpose: none of our venues use it, so seeing it means something is wrong.
    pub fn parse(s: &str) -> Result<Dec, NumError> {
        let malformed = || NumError::Malformed(s.to_owned());
        let (neg, body) = match s.as_bytes().first() {
            Some(b'-') => (true, &s[1..]),
            Some(b'+') => (false, &s[1..]),
            Some(_) => (false, s),
            None => return Err(malformed()),
        };
        let (int_part, frac_part) = match body.split_once('.') {
            Some((i, f)) => (i, f),
            None => (body, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(malformed());
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(malformed());
        }
        let frac_part = frac_part.trim_end_matches('0');
        if frac_part.len() > MAX_EXP as usize {
            return Err(NumError::OutOfRange(s.to_owned()));
        }
        let mut m: i128 = 0;
        for b in int_part.bytes().chain(frac_part.bytes()) {
            m = m * 10 + i128::from(b - b'0');
            if m > i128::from(i64::MAX) {
                return Err(NumError::OutOfRange(s.to_owned()));
            }
        }
        let m = if neg { -m } else { m };
        let mantissa = i64::try_from(m).map_err(|_| NumError::OutOfRange(s.to_owned()))?;
        Ok(Dec {
            mantissa,
            // ≤ 18 checked above.
            exp: frac_part.len() as u8,
        })
    }

    pub fn to_f64(self) -> f64 {
        self.mantissa as f64 / POW10[self.exp as usize] as f64
    }

    pub fn is_positive(self) -> bool {
        self.mantissa > 0
    }

    /// Exact product, normalised. Used for base-per-lot = lotSz × ctVal × ctMult.
    pub fn checked_mul(self, other: Dec) -> Result<Dec, NumError> {
        let mut m = i128::from(self.mantissa) * i128::from(other.mantissa);
        let mut e = u32::from(self.exp) + u32::from(other.exp);
        while e > 0 && m % 10 == 0 {
            m /= 10;
            e -= 1;
        }
        if e > u32::from(MAX_EXP) {
            return Err(NumError::Overflow);
        }
        let mantissa = i64::try_from(m).map_err(|_| NumError::Overflow)?;
        Ok(Dec {
            mantissa,
            exp: e as u8,
        })
    }

    /// Both values scaled to a common exponent, as i128.
    fn aligned(a: Dec, b: Dec) -> (i128, i128) {
        let e = a.exp.max(b.exp);
        (
            i128::from(a.mantissa) * POW10[(e - a.exp) as usize],
            i128::from(b.mantissa) * POW10[(e - b.exp) as usize],
        )
    }
}

impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.exp == 0 {
            return write!(f, "{}", self.mantissa);
        }
        let sign = if self.mantissa < 0 { "-" } else { "" };
        let abs = i128::from(self.mantissa).abs();
        let p = POW10[self.exp as usize];
        write!(
            f,
            "{sign}{}.{:0width$}",
            abs / p,
            abs % p,
            width = self.exp as usize
        )
    }
}

impl Serialize for Dec {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Dec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Accept both "0.01" and 0.01 in YAML; numbers go through their string form.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw<'a> {
            S(std::borrow::Cow<'a, str>),
            I(i64),
            F(f64),
        }
        match Raw::deserialize(d)? {
            Raw::S(s) => Dec::parse(&s),
            Raw::I(i) => Ok(Dec::new(i, 0)),
            Raw::F(f) => Dec::parse(&format!("{f}")),
        }
        .map_err(serde::de::Error::custom)
    }
}

/// How to put an off-grid value onto the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rounding {
    /// Error if the value is not exactly on the grid (exchange data must already be on it).
    Exact,
    /// Toward −∞: use for bids and for sizes (never send more than intended).
    Down,
    /// Toward +∞: use for asks.
    Up,
    /// Nearest, ties away from zero: analytics only, never for orders.
    Nearest,
}

/// A price or size grid with a positive step (tick size or lot size).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Grid {
    step: Dec,
    #[serde(skip)]
    step_f64: F64Bits,
}

/// f64 cache that still lets [`Grid`] derive Eq/Hash (the f64 is a pure function of `step`).
#[derive(Clone, Copy, Debug, Default)]
struct F64Bits(f64);
impl PartialEq for F64Bits {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for F64Bits {}
impl std::hash::Hash for F64Bits {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// Tolerance, in grid units, for float noise when snapping model output onto the grid.
const SNAP_EPS: f64 = 1e-6;

impl Grid {
    pub fn new(step: Dec) -> Result<Grid, NumError> {
        if !step.is_positive() {
            return Err(NumError::NonPositiveStep(step));
        }
        Ok(Grid {
            step,
            step_f64: F64Bits(step.to_f64()),
        })
    }

    pub fn parse(step: &str) -> Result<Grid, NumError> {
        Grid::new(Dec::parse(step)?)
    }

    pub fn step(&self) -> Dec {
        self.step
    }

    pub fn step_f64(&self) -> f64 {
        // Deserialised grids skip the cache; recompute if it was never filled.
        if self.step_f64.0 > 0.0 {
            self.step_f64.0
        } else {
            self.step.to_f64()
        }
    }

    /// Number of grid units in `value`, rounded as asked.
    pub fn units(&self, value: Dec, rounding: Rounding) -> Result<i64, NumError> {
        let (a, b) = Dec::aligned(value, self.step);
        let q = a.div_euclid(b);
        let r = a.rem_euclid(b);
        let units = match rounding {
            Rounding::Exact if r != 0 => {
                return Err(NumError::OffGrid {
                    value,
                    step: self.step,
                });
            }
            Rounding::Exact | Rounding::Down => q,
            Rounding::Up => q + i128::from(r != 0),
            Rounding::Nearest => {
                // Ties away from zero.
                if 2 * r > b || (2 * r == b && q >= 0) {
                    q + 1
                } else {
                    q
                }
            }
        };
        i64::try_from(units).map_err(|_| NumError::Overflow)
    }

    /// Parse an exchange string directly to grid units.
    pub fn parse_units(&self, s: &str, rounding: Rounding) -> Result<i64, NumError> {
        self.units(Dec::parse(s)?, rounding)
    }

    pub fn to_dec(&self, units: i64) -> Result<Dec, NumError> {
        let m = units
            .checked_mul(self.step.mantissa)
            .ok_or(NumError::Overflow)?;
        Ok(Dec::new(m, self.step.exp))
    }

    pub fn to_f64(&self, units: i64) -> f64 {
        units as f64 * self.step_f64()
    }

    /// Snap a model value onto the grid. The epsilon absorbs float noise such as
    /// 0.30000000000000004 so that an on-grid value is never pushed a whole tick.
    pub fn from_f64(&self, value: f64, rounding: Rounding) -> Result<i64, NumError> {
        if !value.is_finite() {
            return Err(NumError::BadFloat(value));
        }
        let u = value / self.step_f64();
        let r = match rounding {
            Rounding::Down => (u + SNAP_EPS).floor(),
            Rounding::Up => (u - SNAP_EPS).ceil(),
            Rounding::Nearest => u.round(),
            Rounding::Exact => {
                let n = u.round();
                if (u - n).abs() > SNAP_EPS {
                    return Err(NumError::BadFloat(value));
                }
                n
            }
        };
        if r.abs() >= 9.0e18 {
            return Err(NumError::BadFloat(value));
        }
        Ok(r as i64)
    }
}

macro_rules! fixed_point {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl $name {
            pub const ZERO: $name = $name(0);
            pub const fn raw(self) -> i64 { self.0 }
            pub const fn is_zero(self) -> bool { self.0 == 0 }
            pub fn abs(self) -> $name { $name(self.0.abs()) }
        }
        impl Add for $name { type Output = $name; fn add(self, o: $name) -> $name { $name(self.0 + o.0) } }
        impl Sub for $name { type Output = $name; fn sub(self, o: $name) -> $name { $name(self.0 - o.0) } }
        impl AddAssign for $name { fn add_assign(&mut self, o: $name) { self.0 += o.0 } }
        impl SubAssign for $name { fn sub_assign(&mut self, o: $name) { self.0 -= o.0 } }
        impl Neg for $name { type Output = $name; fn neg(self) -> $name { $name(-self.0) } }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.0) }
        }
    };
}

fixed_point!(
    /// A price as an integer number of the instrument's ticks.
    Px
);
fixed_point!(
    /// A size as an integer number of the instrument's lots. One lot is `base_per_lot` base
    /// units (see `Instrument`), so the engine reasons in base units, never in contracts.
    Qty
);

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parse_and_display() {
        assert_eq!(Dec::parse("0.0010").unwrap(), Dec::new(1, 3));
        assert_eq!(Dec::parse("415").unwrap(), Dec::new(415, 0));
        assert_eq!(Dec::parse("-12.340").unwrap(), Dec::new(-1234, 2));
        assert_eq!(Dec::parse(".5").unwrap(), Dec::new(5, 1));
        assert_eq!(Dec::parse("5.").unwrap(), Dec::new(5, 0));
        assert_eq!(Dec::new(1, 3).to_string(), "0.001");
        assert_eq!(Dec::new(-1234, 2).to_string(), "-12.34");
        for bad in ["", "-", ".", "1e-5", "1.2.3", " 1", "abc", "1,5"] {
            assert!(Dec::parse(bad).is_err(), "{bad} should fail");
        }
        assert!(Dec::parse("0.0000000000000000001").is_err());
        assert!(Dec::parse("99999999999999999999").is_err());
    }

    #[test]
    fn grid_rounding_is_direction_aware() {
        let g = Grid::parse("0.0005").unwrap();
        assert_eq!(g.parse_units("1.0005", Rounding::Exact).unwrap(), 2001);
        assert!(g.parse_units("1.0006", Rounding::Exact).is_err());
        assert_eq!(g.parse_units("1.0006", Rounding::Down).unwrap(), 2001);
        assert_eq!(g.parse_units("1.0006", Rounding::Up).unwrap(), 2002);
        assert_eq!(g.parse_units("-1.0006", Rounding::Down).unwrap(), -2002);
        assert_eq!(g.to_dec(2001).unwrap().to_string(), "1.0005");
        // Float noise must not move an on-grid value by a tick.
        assert_eq!(g.from_f64(0.1 + 0.2, Rounding::Up).unwrap(), 600);
        assert_eq!(g.from_f64(0.1 + 0.2, Rounding::Down).unwrap(), 600);
        assert_eq!(g.from_f64(0.30026, Rounding::Down).unwrap(), 600);
        assert_eq!(g.from_f64(0.30026, Rounding::Up).unwrap(), 601);
        assert!(g.from_f64(f64::NAN, Rounding::Down).is_err());
        assert!(Grid::parse("0").is_err());
    }

    #[test]
    fn checked_mul_normalises() {
        let lot = Dec::parse("0.1").unwrap();
        let ct_val = Dec::parse("10").unwrap();
        assert_eq!(lot.checked_mul(ct_val).unwrap(), Dec::new(1, 0));
    }

    proptest! {
        #[test]
        fn dec_display_parse_round_trip(m in -1_000_000_000_000i64..1_000_000_000_000, e in 0u8..12) {
            let d = Dec::new(m, e);
            let back = Dec::parse(&d.to_string()).unwrap();
            // Parsing normalises trailing zeros, so compare by value.
            let (a, b) = Dec::aligned(d, back);
            prop_assert_eq!(a, b);
        }

        #[test]
        fn down_never_above_up_never_below(v in -1.0e6f64..1.0e6, step_e in 0u8..8) {
            let g = Grid::new(Dec::new(5, step_e)).unwrap();
            let d = g.from_f64(v, Rounding::Down).unwrap();
            let u = g.from_f64(v, Rounding::Up).unwrap();
            prop_assert!(d <= u);
            prop_assert!(u - d <= 1);
            prop_assert!(g.to_f64(d) <= v + g.step_f64() * 1e-5);
            prop_assert!(g.to_f64(u) >= v - g.step_f64() * 1e-5);
        }
    }
}
