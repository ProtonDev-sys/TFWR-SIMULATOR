//! Dense copy of what the scheduler passes read from each drone thread.
//! Counters sit in one array and every condition a pass tests is a bit set,
//! so a round visits only the drones that pass can act on.
use crate::vm::Thread;

#[derive(Default)]
pub(crate) struct Schedule {
    /// Each live drone's operation counter.
    ops: Vec<f64>,
    /// The counter of each running drone, and +infinity for every other row.
    running_ops: Vec<f64>,
    /// Live and not waiting on another drone.
    running: Vec<u64>,
    /// Running, with an outstanding request.
    pending: Vec<u64>,
    /// Running, no request, and a counter within `due_target`: steppable.
    due: Vec<u64>,
    /// Live, with a counter that differs from its consumed mark.
    unconsumed: Vec<u64>,
    /// Live, with a NaN or negative-zero counter: the only values whose
    /// position in an ordered minimum can change its result.
    odd: Vec<u64>,
    due_target: f64,
    /// An effect changed threads other than its caller, or the thread list.
    pub(super) stale: bool,
}

/// Set bits of one word, lowest first.
pub(super) struct Bits(pub(super) u64);
impl Iterator for Bits {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let bit = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}
fn ids(words: &[u64]) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .enumerate()
        .flat_map(|(word, &bits)| Bits(bits).map(move |bit| word * 64 + bit))
}
#[inline]
fn test(words: &[u64], id: usize) -> bool {
    words[id >> 6] & (1 << (id & 63)) != 0
}
#[inline]
fn assign(words: &mut [u64], id: usize, value: bool) {
    let shift = id & 63;
    let word = &mut words[id >> 6];
    *word = (*word & !(1 << shift)) | (u64::from(value) << shift);
}
fn odd(value: f64) -> bool {
    value.is_nan() || value.to_bits() == (-0.0_f64).to_bits()
}

impl Schedule {
    pub(super) fn len(&self) -> usize {
        self.ops.len()
    }
    pub(super) fn refresh_all(&mut self, states: &[Option<Box<Thread>>]) {
        // With the same rows, rewriting each row sets every bit in use, and
        // the bits past the last row are still clear.
        if self.ops.len() == states.len() {
            for (id, state) in states.iter().enumerate() {
                self.set_row(id, state.as_deref());
            }
            self.stale = false;
            return;
        }
        let words = states.len().div_ceil(64);
        self.ops.clear();
        self.ops.resize(states.len(), 0.0);
        self.running_ops.clear();
        self.running_ops.resize(states.len(), f64::INFINITY);
        for set in [
            &mut self.running,
            &mut self.pending,
            &mut self.due,
            &mut self.unconsumed,
            &mut self.odd,
        ] {
            set.clear();
            set.resize(words, 0);
        }
        for (id, state) in states.iter().enumerate() {
            self.set_row(id, state.as_deref());
        }
        self.stale = false;
    }
    /// Whether every row holds what rereading `states` would give.
    pub(super) fn matches(&self, states: &[Option<Box<Thread>>]) -> bool {
        let mut fresh = Schedule {
            due_target: self.due_target,
            ..Default::default()
        };
        fresh.refresh_all(states);
        let bits = |values: &[f64]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        bits(&self.ops) == bits(&fresh.ops)
            && bits(&self.running_ops) == bits(&fresh.running_ops)
            && self.running == fresh.running
            && self.pending == fresh.pending
            && self.due == fresh.due
            && self.unconsumed == fresh.unconsumed
            && self.odd == fresh.odd
    }
    #[inline]
    pub(super) fn refresh(&mut self, id: usize, states: &[Option<Box<Thread>>]) {
        if self.stale || self.ops.len() != states.len() {
            self.refresh_all(states);
        } else {
            self.set_row(id, states[id].as_deref());
        }
    }
    /// Rewrite one row; the rows must already cover `id`.
    #[inline]
    pub(super) fn set_row(&mut self, id: usize, state: Option<&Thread>) {
        let (ops, running, request, unconsumed) = match state {
            Some(state) => (
                state.op_count,
                state.awaited.is_none(),
                state.request.is_some(),
                state.op_count.to_bits() != state.last_consumed.to_bits(),
            ),
            None => (0.0, false, false, false),
        };
        self.ops[id] = ops;
        self.running_ops[id] = if running { ops } else { f64::INFINITY };
        assign(&mut self.running, id, running);
        assign(&mut self.pending, id, running && request);
        assign(
            &mut self.due,
            id,
            running && !request && ops <= self.due_target,
        );
        assign(&mut self.unconsumed, id, unconsumed);
        assign(&mut self.odd, id, state.is_some() && odd(ops));
    }
    /// Recompute which drones are steppable for a new step target.
    pub(super) fn retarget(&mut self, target: f64) {
        if self.due_target.to_bits() == target.to_bits() {
            return;
        }
        self.due_target = target;
        for word in 0..self.due.len() {
            let idle = self.running[word] & !self.pending[word];
            let mut due = 0;
            for bit in Bits(idle) {
                if self.ops[word * 64 + bit] <= target {
                    due |= 1 << bit;
                }
            }
            self.due[word] = due;
        }
    }
    /// Steppable drones in one 64-drone word, as of now.
    #[inline]
    pub(super) fn due_word(&self, word: usize) -> u64 {
        self.due[word]
    }
    pub(super) fn words(&self) -> usize {
        self.due.len()
    }
    /// Drones in one word whose counters moved since their last consumption.
    /// Clears them: the caller consumes each one.
    #[inline]
    pub(super) fn take_unconsumed(&mut self, word: usize) -> u64 {
        std::mem::take(&mut self.unconsumed[word])
    }
    /// The first drone at or after `from` with a request and a counter
    /// within `limit`.
    #[inline]
    pub(super) fn next_request(&self, from: usize, limit: f64) -> Option<usize> {
        let mut word = from >> 6;
        let mut bits = *self.pending.get(word)? & (!0 << (from & 63));
        loop {
            for bit in Bits(bits) {
                let id = word * 64 + bit;
                if self.ops[id] <= limit {
                    return Some(id);
                }
            }
            word += 1;
            bits = *self.pending.get(word)?;
        }
    }
    #[inline]
    pub(super) fn has_request(&self, id: usize, limit: f64) -> bool {
        test(&self.pending, id) && self.ops[id] <= limit
    }
    /// The original ordered minimum over running counters: the first of the
    /// smallest, except that a NaN replaces any value and is replaced by a
    /// later NaN. None when nothing is running.
    fn ordered_minimum(&self) -> Option<f64> {
        let mut minimum: Option<f64> = None;
        for id in ids(&self.running) {
            let value = self.ops[id];
            minimum = Some(match minimum {
                Some(known) if !(value < known || value.is_nan()) => known,
                _ => value,
            });
        }
        minimum
    }
    fn any_running(&self) -> bool {
        self.running.iter().any(|&word| word != 0)
    }
    fn any_odd(&self) -> bool {
        self.odd
            .iter()
            .zip(&self.running)
            .any(|(&odd, &running)| odd & running != 0)
    }
    /// Without NaN or negative zero the ordered minimum is the plain minimum,
    /// which four independent lanes find without one long dependency chain.
    fn plain_minimum(&self) -> f64 {
        // Selects, not branches, so the lanes become vector minimums.
        let mut lanes = [f64::INFINITY; 8];
        let (chunks, rest) = self.running_ops.as_chunks::<8>();
        for chunk in chunks {
            for index in 0..8 {
                let value = chunk[index];
                lanes[index] = if value < lanes[index] {
                    value
                } else {
                    lanes[index]
                };
            }
        }
        for (lane, &value) in lanes.iter_mut().zip(rest) {
            if value < *lane {
                *lane = value;
            }
        }
        let mut minimum = lanes[0];
        for &lane in &lanes[1..] {
            if lane < minimum {
                minimum = lane;
            }
        }
        minimum
    }
    /// Minimum running counter, or `fallback` when nothing runs; and whether
    /// anything runs.
    pub(super) fn minimum_running(&self, fallback: f64) -> (f64, bool) {
        if !self.any_running() {
            return (fallback, false);
        }
        if self.any_odd() {
            return (self.ordered_minimum().unwrap(), true);
        }
        (self.plain_minimum(), true)
    }
    /// The post-step round bounds: the running minimum (or `target`), and
    /// `target` folded with `f64::min` over the running counters in order.
    pub(super) fn round_bounds(&self, target: f64) -> (f64, f64) {
        if !self.any_running() {
            return (target, target);
        }
        if self.any_odd() || odd(target) {
            let mut advance = target;
            for id in ids(&self.running) {
                advance = advance.min(self.ops[id]);
            }
            return (self.ordered_minimum().unwrap(), advance);
        }
        let minimum = self.plain_minimum();
        (minimum, target.min(minimum))
    }
    /// `round_bounds` over the running drones before `stop` only.
    pub(super) fn round_bounds_before(&self, target: f64, stop: usize) -> (f64, f64) {
        let mut minimum: Option<f64> = None;
        let mut advance = target;
        for id in ids(&self.running).take_while(|&id| id < stop) {
            let value = self.ops[id];
            minimum = Some(match minimum {
                Some(known) if !(value < known || value.is_nan()) => known,
                _ => value,
            });
            advance = advance.min(value);
        }
        (minimum.unwrap_or(target), advance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The original row-by-row folds.
    fn reference(values: &[(f64, bool)], target: f64) -> (f64, f64, bool) {
        let mut minimum: Option<f64> = None;
        let mut advance = target;
        for &(value, running) in values {
            if running {
                minimum = Some(match minimum {
                    Some(known) if !(value < known || value.is_nan()) => known,
                    _ => value,
                });
                advance = advance.min(value);
            }
        }
        (minimum.unwrap_or(target), advance, minimum.is_some())
    }

    #[test]
    fn bounds_match_the_ordered_folds_bit_for_bit() {
        let pool = [
            0.0,
            -0.0,
            1.0,
            2.5,
            199.0,
            f64::INFINITY,
            f64::NAN,
            f64::from_bits(0x7ff8_0000_0000_1234),
            1e300,
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let count = (next() % 70) as usize;
            let values: Vec<(f64, bool)> = (0..count)
                .map(|_| (pool[(next() % 9) as usize], next() % 4 != 0))
                .collect();
            let target = pool[(next() % 9) as usize];
            let mut schedule = Schedule::default();
            let words = count.div_ceil(64);
            schedule.ops = values.iter().map(|v| v.0).collect();
            schedule.running_ops = values
                .iter()
                .map(|&(v, r)| if r { v } else { f64::INFINITY })
                .collect();
            schedule.running = vec![0; words];
            schedule.odd = vec![0; words];
            for (id, &(value, running)) in values.iter().enumerate() {
                assign(&mut schedule.running, id, running);
                assign(&mut schedule.odd, id, odd(value));
            }
            let (minimum, advance, any) = reference(&values, target);
            let (actual_minimum, actual_advance) = schedule.round_bounds(target);
            assert_eq!(actual_minimum.to_bits(), minimum.to_bits(), "{values:?}");
            assert_eq!(actual_advance.to_bits(), advance.to_bits(), "{values:?}");
            let (running_minimum, running) = schedule.minimum_running(target);
            assert_eq!(running, any);
            assert_eq!(running_minimum.to_bits(), minimum.to_bits());
        }
    }

    #[test]
    fn requests_are_found_in_drone_order_across_words() {
        let mut schedule = Schedule {
            ops: vec![5.0; 130],
            pending: vec![0; 3],
            ..Default::default()
        };
        for id in [3, 64, 70, 129] {
            assign(&mut schedule.pending, id, true);
        }
        schedule.ops[64] = 9.0;
        let mut found = vec![];
        let mut from = 0;
        while let Some(id) = schedule.next_request(from, 5.0) {
            found.push(id);
            from = id + 1;
        }
        assert_eq!(found, [3, 70, 129]);
        assert_eq!(schedule.next_request(130, 5.0), None);
    }
}
