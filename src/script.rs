//! Game script number and range semantics, including differences from CPython.

use crate::numeric::{ceil, floor, mono_i32, mono_remainder};

pub fn modulo(left: f64, right: f64) -> f64 {
    let remainder = mono_remainder(left, right);
    if remainder * right < 0.0 {
        remainder + right
    } else {
        remainder
    }
}

pub fn floor_division(left: f64, right: f64) -> f64 {
    floor(left / right)
}

pub fn number_hash(number: f64) -> i32 {
    let bits = if number == 0.0 {
        0
    } else if number.is_nan() {
        0x7ff0_0000_0000_0000
    } else {
        number.to_bits()
    };
    (bits as u32 ^ (bits >> 32) as u32) as i32
}

/// This follows CodeUtilities.DeepCompare's numeric branch; do not replace it
/// with total_cmp. The game's branch returns zero for unordered comparisons.
pub fn number_compare(left: f64, right: f64) -> i32 {
    if left > right {
        1
    } else if left < right {
        -1
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScriptRange {
    start: f64,
    end: f64,
    step: f64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RangeError {
    ZeroStepSize,
    IndexOutOfRange,
}

impl ScriptRange {
    pub fn parameters(self) -> (f64, f64, f64) {
        (self.start, self.end, self.step)
    }
    pub fn new(start: f64, end: f64, step: f64) -> Result<Self, RangeError> {
        if step.abs() < 0.01 {
            return Err(RangeError::ZeroStepSize);
        }
        Ok(Self { start, end, step })
    }

    pub fn count(self) -> i32 {
        let width = (self.end - self.start) / self.step;
        mono_i32(ceil(if width < 0.0 { 0.0 } else { width }))
    }

    pub fn index(self, index: i32) -> Result<f64, RangeError> {
        if index < 0 || index >= self.count() {
            return Err(RangeError::IndexOutOfRange);
        }
        Ok(self.start + index as f64 * self.step)
    }

    pub fn contains_number(self, value: f64, steps: &mut i32) -> bool {
        *steps = steps.wrapping_add(8);
        if self.step > 0.0 {
            value >= self.start
                && value < self.end
                && mono_remainder(value - self.start, self.step) == 0.0
        } else {
            value <= self.start
                && value > self.end
                && mono_remainder(self.start - value, self.step) == 0.0
        }
    }

    pub fn iter(self) -> RangeIter {
        RangeIter {
            current: self.start - self.step,
            end: self.end,
            step: self.step,
        }
    }

    /// Reduce using the same successive floating-point additions as the
    /// game's enumerator. The comparison limit includes the first item.
    pub fn bounded_extremum(self, maximum: bool) -> Option<(f64, i32)> {
        let mut values = self.iter();
        let mut best = values.next()?;
        let mut steps = 1;
        for value in values {
            if steps > 1000 {
                return None;
            }
            steps += 1;
            let order = number_compare(value, best);
            if (maximum && order > 0) || (!maximum && order < 0) {
                best = value;
            }
        }
        Some((best, steps))
    }
}

pub struct RangeIter {
    current: f64,
    end: f64,
    step: f64,
}

impl Iterator for RangeIter {
    type Item = f64;
    fn next(&mut self) -> Option<f64> {
        self.current += self.step;
        let in_range = if self.step >= 0.0 {
            self.current < self.end
        } else {
            self.end < self.current
        };
        in_range.then_some(self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_accept_fractions_but_reject_tiny_steps() {
        assert!(matches!(
            ScriptRange::new(0.0, 1.0, 0.001),
            Err(RangeError::ZeroStepSize)
        ));
        let range = ScriptRange::new(0.0, 1.0, 0.25).unwrap();
        assert_eq!(range.count(), 4);
        assert_eq!(range.iter().collect::<Vec<_>>(), vec![0.0, 0.25, 0.5, 0.75]);
        assert_eq!(range.index(-1), Err(RangeError::IndexOutOfRange));
    }

    #[test]
    fn bounded_extremum_matches_range_enumeration_and_comparison_limit() {
        for (start, end, step) in [(0.0, 1.0, 0.1), (1.0, 0.0, -0.1), (-0.0, 3.0, 1.0)] {
            let range = ScriptRange::new(start, end, step).unwrap();
            let values: Vec<_> = range.iter().collect();
            let (minimum, count) = range.bounded_extremum(false).unwrap();
            let (maximum, _) = range.bounded_extremum(true).unwrap();
            assert_eq!(count, values.len() as i32);
            assert_eq!(
                minimum.to_bits(),
                values[0].min(*values.last().unwrap()).to_bits()
            );
            assert_eq!(
                maximum.to_bits(),
                values[0].max(*values.last().unwrap()).to_bits()
            );
        }
        assert_eq!(
            ScriptRange::new(0.0, 1001.0, 1.0)
                .unwrap()
                .bounded_extremum(true),
            Some((1000.0, 1001))
        );
        assert_eq!(
            ScriptRange::new(0.0, 1002.0, 1.0)
                .unwrap()
                .bounded_extremum(true),
            None
        );
        assert_eq!(
            ScriptRange::new(1.0, 0.0, 1.0)
                .unwrap()
                .bounded_extremum(true),
            None
        );
    }

    #[test]
    fn signed_zero_and_numeric_hashing_are_preserved() {
        assert_eq!(modulo(-0.0, 3.0).to_bits(), (-0.0_f64).to_bits());
        assert_eq!(number_hash(-0.0), number_hash(0.0));
        assert_eq!(
            number_hash(f64::NAN),
            number_hash(f64::from_bits(0xfff8_0000_0000_0001))
        );
        assert_eq!(number_compare(f64::NAN, 1.0), 0);
    }
}
