//! ItemBlock arithmetic. The distinction between all-item and single-item
//! comparisons, unchecked IEEE values and all-or-nothing payments is deliberate.
use crate::numeric::trunc;

#[derive(Clone, Debug, PartialEq)]
pub struct Stock {
    pub items: Vec<f64>,
}

pub fn math_max(left: f64, right: f64) -> f64 {
    if left > right || left.is_nan() {
        left
    } else {
        right
    }
}

pub fn math_min(left: f64, right: f64) -> f64 {
    if left < right || left.is_nan() {
        left
    } else {
        right
    }
}

impl Stock {
    pub fn empty(count: usize) -> Self {
        Self {
            items: vec![0.0; count],
        }
    }
    #[allow(clippy::neg_cmp_op_on_partial_ord)] // Native all-item Contains accepts NaN.
    pub fn contains(&self, other: Option<&Self>) -> bool {
        other.is_none_or(|other| {
            self.items
                .iter()
                .enumerate()
                .all(|(index, have)| !(*have < other.items[index]))
        })
    }
    pub fn contains_item(&self, id: usize, count: f64) -> bool {
        self.items[id] >= count
    }
    pub fn add(&mut self, other: Option<&Self>) {
        if let Some(other) = other {
            for (index, have) in self.items.iter_mut().enumerate() {
                *have += other.items[index];
            }
        }
    }
    pub fn add_item(&mut self, id: usize, amount: f64) {
        self.items[id] += amount;
    }
    pub fn set(&mut self, id: usize, amount: f64) {
        self.items[id] = math_max(0.0, amount);
    }
    pub fn remove(&mut self, other: Option<&Self>) -> bool {
        if !self.contains(other) {
            return false;
        }
        self.remove_partially(other);
        true
    }
    pub fn remove_item(&mut self, id: usize, count: f64) -> bool {
        if self.items[id] < count {
            return false;
        }
        self.items[id] -= count;
        true
    }
    pub fn remove_partially(&mut self, other: Option<&Self>) {
        if let Some(other) = other {
            for (index, have) in self.items.iter_mut().enumerate() {
                *have = math_max(0.0, *have - other.items[index]);
            }
        }
    }
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    pub fn contains_scaled(&self, base: &[f64], multiplier: f64) -> bool {
        self.items
            .iter()
            .zip(base)
            .all(|(have, cost)| !(*have < *cost * multiplier))
    }
    pub fn remove_scaled_partially(&mut self, base: &[f64], multiplier: f64) {
        for (have, cost) in self.items.iter_mut().zip(base) {
            *have = math_max(0.0, *have - *cost * multiplier);
        }
    }
    pub fn remove_scaled(&mut self, base: &[f64], multiplier: f64) -> bool {
        if !self.contains_scaled(base, multiplier) {
            return false;
        }
        self.remove_scaled_partially(base, multiplier);
        true
    }
    /// `remove_scaled` for the amounts of a scaled cost that are not zero.
    /// None is less.
    #[inline]
    pub fn pay(&mut self, price: &[(usize, f64)]) -> bool {
        // The other amounts matter too: none may be less than zero.
        let owing = |owing: bool, have: &f64| owing | (*have < 0.0);
        if self.items.iter().fold(false, owing)
            || price.iter().any(|&(id, cost)| self.items[id] < cost)
        {
            return false;
        }
        for &(id, cost) in price {
            self.items[id] = math_max(0.0, self.items[id] - cost);
        }
        true
    }
    pub fn clear(&mut self) {
        self.items.fill(0.0);
    }
    pub fn is_empty(&self) -> bool {
        self.items.iter().all(|value| *value == 0.0)
    }
    pub fn truncate(&mut self) {
        for value in &mut self.items {
            *value = trunc(*value);
        }
    }
    pub fn ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(id, value)| (*value > 0.0).then_some(id))
    }
    pub fn scaled(&self, multiplier: f64) -> Option<Self> {
        (multiplier != 0.0).then(|| Self {
            items: self.items.iter().map(|value| value * multiplier).collect(),
        })
    }
    pub fn divided(&self, divisor: f64) -> Option<Self> {
        (divisor != 0.0).then(|| Self {
            items: self.items.iter().map(|value| value / divisor).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_payment_is_atomic() {
        let mut stock = Stock {
            items: vec![5.0, 1.0],
        };
        assert!(!stock.remove(Some(&Stock {
            items: vec![2.0, 2.0]
        })));
        assert_eq!(stock.items, vec![5.0, 1.0]);
    }
    #[test]
    fn paying_a_price_is_removing_the_whole_cost() {
        let amounts = [0.0, 1.0, 2.5, 7.0, -0.0, -1.0, f64::NAN, f64::INFINITY];
        let mut state = 7_usize;
        let mut next = |limit: usize| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) % limit
        };
        let mut paid = 0;
        for round in 0..20_000 {
            let kinds = if round % 2 == 0 { 4 } else { amounts.len() };
            let items: Vec<f64> = (0..5).map(|_| 8.0 * amounts[next(kinds)]).collect();
            let base: Vec<f64> = (0..5).map(|_| amounts[next(8).saturating_sub(4)]).collect();
            let multiplier = [1.0, 2.0, 8.0][next(3)];
            let price: Vec<_> = base
                .iter()
                .enumerate()
                .filter(|(_, amount)| **amount != 0.0)
                .map(|(id, amount)| (id, amount * multiplier))
                .collect();
            let mut all = Stock { items };
            let mut some = all.clone();
            let success = all.remove_scaled(&base, multiplier);
            assert_eq!(some.pay(&price), success);
            paid += usize::from(success);
            let bits = |stock: &Stock| stock.items.iter().map(|have| have.to_bits()).collect();
            let (all, some): (Vec<u64>, Vec<u64>) = (bits(&all), bits(&some));
            assert_eq!(all, some);
        }
        assert!(paid > 1000);
    }
    #[test]
    fn zero_scale_is_null_and_nan_comparison_is_native() {
        let stock = Stock {
            items: vec![f64::NAN],
        };
        assert!(stock.contains(Some(&Stock { items: vec![1.0] })));
        assert!(!stock.contains_item(0, 1.0));
        assert!(stock.scaled(-0.0).is_none());
    }
}
