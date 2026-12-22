//! Arithmetic boundaries used by the shipped Windows Unity Mono runtime.

use std::ops::{Add, Div, Mul, Sub};

/// Mono/x64's unchecked floating-to-int64 conversion returns MIN on overflow or NaN.
/// Rust's ordinary `as i64` saturates, so it cannot implement this boundary alone.
pub fn mono_i64(value: f64) -> i64 {
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
        i64::MIN
    } else {
        value as i64
    }
}

pub fn mono_i32(value: f64) -> i32 {
    if !(-2_147_483_648.0..2_147_483_648.0).contains(&value) {
        i32::MIN
    } else {
        value as i32
    }
}

/// Special-value behavior of the shipped Mono remainder helper. In particular,
/// its returned NaN operand retains signaling bits, the right NaN wins, and a
/// finite dividend modulo zero produces a positive canonical NaN. Host libm's
/// fmod/Rust `%` does not reproduce those boundaries on Linux.
pub fn mono_remainder(left: f64, right: f64) -> f64 {
    if right.is_nan() {
        right
    } else if left.is_nan() {
        left
    } else if left.is_infinite() {
        f64::from_bits(left.to_bits() | 0x0008_0000_0000_0000)
    } else if right == 0.0 {
        f64::from_bits(0x7ff8_0000_0000_0000)
    } else if left.abs() < right.abs() {
        left
    } else {
        // Mostly whole numbers, for which this is much faster than `fmod`.
        let (a, b) = (left as i32, right as i32);
        if f64::from(a) == left && f64::from(b) == right {
            f64::from(a.wrapping_rem(b)).copysign(left)
        } else {
            left % right
        }
    }
}

// `f64::floor` and the like are library calls on processors that the build
// cannot count on having an instruction for them. Those also look after the
// state of the floating-point unit, which takes long.

/// Every number from here on is whole.
const WHOLE: f64 = (1_u64 << 52) as f64;

/// `value.round_ties_even()`.
#[inline]
pub fn round_even(value: f64) -> f64 {
    let size = value.abs();
    if size < WHOLE {
        // The sum has no bits left for a fraction.
        (size + WHOLE - WHOLE).copysign(value)
    } else {
        value
    }
}
/// `value.floor()`.
#[inline]
pub fn floor(value: f64) -> f64 {
    let whole = round_even(value);
    if whole > value { whole - 1.0 } else { whole }
}
/// `value.trunc()`.
#[inline]
pub fn trunc(value: f64) -> f64 {
    floor(value.abs()).copysign(value)
}
/// `value.ceil()`.
#[inline]
pub fn ceil(value: f64) -> f64 {
    let whole = round_even(value);
    if whole < value {
        (whole + 1.0).copysign(value)
    } else {
        whole
    }
}

/// The game stores time as signed integer nanoseconds; overflow is unchecked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Duration(pub i64);

impl Duration {
    pub fn from_seconds(seconds: f64) -> Self {
        Self(mono_i64(seconds * 1_000_000_000.0))
    }

    pub fn seconds(self) -> f64 {
        self.0 as f64 / 1_000_000_000.0
    }

    pub fn timespan_ticks(self) -> i64 {
        self.0 / 100
    }

    pub fn ratio(self, other: Self) -> f64 {
        self.0 as f64 / other.0 as f64
    }
}

impl Add for Duration {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0.wrapping_add(rhs.0))
    }
}

impl Sub for Duration {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self(self.0.wrapping_sub(rhs.0))
    }
}

impl Mul<f64> for Duration {
    type Output = Self;
    fn mul(self, rhs: f64) -> Self {
        Self(mono_i64(self.0 as f64 * rhs))
    }
}

impl Div<f64> for Duration {
    type Output = Self;
    fn div(self, rhs: f64) -> Self {
        Self(mono_i64(self.0 as f64 / rhs))
    }
}

/// Explicit input conversion and final float storage round to f32. In between,
/// Mono's -O=-float32 mode evaluates arithmetic with wider intermediates.
/// Do not use mul_add, fast-math or add intermediate f32 casts here.
pub fn growth_factor(sample: f64, deviation: f32) -> f32 {
    let sample = (sample as f32) as f64;
    let deviation = deviation as f64;
    (sample * deviation * 2.0 + 1.0 - deviation) as f32
}

pub fn operation_duration(speed: f64) -> Duration {
    Duration(mono_i64(ceil(2_500_000.0 / speed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_does_not_use_rust_saturation() {
        for input in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 2f64.powi(63)] {
            assert_eq!(mono_i64(input), i64::MIN);
        }
        assert_eq!(mono_i64(-1.99), -1);
        assert_eq!(mono_i64(1.99), 1);
    }

    #[test]
    fn rounding_and_remainders_match_the_library() {
        let same = |a: f64, b: f64| assert_eq!(a.to_bits(), b.to_bits(), "{a} {b}");
        let check = |value: f64| {
            same(round_even(value), value.round_ties_even());
            same(floor(value), value.floor());
            same(ceil(value), value.ceil());
            same(trunc(value), value.trunc());
        };
        let mut state = 1_u64;
        let mut next = || {
            state = state
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            state ^ (state >> 29)
        };
        for exponent in [0, 1, 30, 31, 32, 51, 52, 53, 54, 62, 1023] {
            for value in [2_f64.powi(exponent), -2_f64.powi(exponent)] {
                for offset in [-1.0, -0.75, -0.5, -0.25, 0.0, 0.25, 0.5, 1.0, 1.5] {
                    check(value + offset);
                    check((value + offset).next_up());
                    check((value + offset).next_down());
                }
            }
        }
        for value in [0.0, -0.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            check(value);
        }
        for _ in 0..200_000 {
            let bits = next();
            if !f64::from_bits(bits).is_nan() {
                check(f64::from_bits(bits));
            }
            check((bits as i64 >> 40) as f64 / 8.0);
            let small = |bits: u64| (bits as i64 >> 52) as f64;
            let pairs = [
                (small(bits), small(next())),
                (small(bits) / 4.0, small(next()) / 4.0),
                (f64::from(bits as i32), f64::from(next() as i32 >> 20)),
                (f64::from_bits(bits), small(next())),
                (f64::from(i32::MIN), -1.0),
                (-0.0, small(next())),
            ];
            for (left, right) in pairs {
                if right != 0.0 && left.is_finite() {
                    same(mono_remainder(left, right), left % right);
                }
            }
        }
    }

    #[test]
    fn time_operations_use_game_boundaries() {
        assert_eq!(Duration(i64::MAX) + Duration(1), Duration(i64::MIN));
        assert_eq!(Duration(i64::MIN) - Duration(1), Duration(i64::MAX));
        assert_eq!(Duration(-199).timespan_ticks(), -1);
    }

    #[test]
    fn historical_float_divergence_is_preserved() {
        let factor = growth_factor(0.39908097935797693, 0.2);
        assert_eq!(factor.to_bits(), 0x3f75aa78);
        assert_eq!(Duration::from_seconds(7.0 * factor as f64).0, 6_717_426_776);
    }
}
