//! Internal seeded stream compatibility, not a script-visible prediction helper.
//! Entropy-backed leaderboard streams are a separate, not-yet-implemented system.

#[derive(Clone)]
pub struct MonoRandom {
    values: [i32; 56],
    next: usize,
    next_pair: usize,
    /// How far the original's slots are ahead of these, which begin with the
    /// oldest draw after a long run of them.
    turned: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidRange;

impl MonoRandom {
    /// Engine checkpoint/debug state, never a script-visible RNG facility.
    pub fn snapshot(&self) -> (usize, usize, [i32; 56]) {
        let place = |slot: usize| match slot + self.turned {
            0 => 0,
            place => (place - 1) % 55 + 1,
        };
        let mut values = self.values;
        values[1..].rotate_right(self.turned);
        (place(self.next), place(self.next_pair), values)
    }
    pub fn new(seed: i32) -> Self {
        let magnitude = seed.checked_abs().unwrap_or(i32::MAX);
        let mut values = [0_i32; 56];
        let mut previous = 161_803_398_i32.wrapping_sub(magnitude);
        values[55] = previous;
        let mut current = 1_i32;
        let mut slot = 0;
        for _ in 1..55 {
            slot = (slot + 21) % 55;
            values[slot] = current;
            current = previous.wrapping_sub(current);
            if current < 0 {
                current = current.wrapping_add(i32::MAX);
            }
            previous = values[slot];
        }
        for _ in 0..4 {
            for slot in 1..56 {
                values[slot] = values[slot].wrapping_sub(values[1 + (slot + 30) % 55]);
                if values[slot] < 0 {
                    values[slot] = values[slot].wrapping_add(i32::MAX);
                }
            }
        }
        Self {
            values,
            next: 0,
            next_pair: 21,
            turned: 0,
        }
    }

    pub fn next_i32(&mut self) -> i32 {
        // Indices stay within 0..=55, where this equals `index % 55 + 1`.
        self.next = if self.next >= 55 { 1 } else { self.next + 1 };
        self.next_pair = if self.next_pair >= 55 {
            1
        } else {
            self.next_pair + 1
        };
        let mut value = self.values[self.next].wrapping_sub(self.values[self.next_pair]);
        if value == i32::MAX {
            value -= 1;
        }
        if value < 0 {
            value = value.wrapping_add(i32::MAX);
        }
        self.values[self.next] = value;
        value
    }

    pub fn next_double(&mut self) -> f64 {
        self.next_i32() as f64 * (1.0 / i32::MAX as f64)
    }

    pub fn below(&mut self, exclusive_max: i32) -> Result<i32, InvalidRange> {
        if exclusive_max < 0 {
            return Err(InvalidRange);
        }
        Ok((self.next_double() * exclusive_max as f64) as i32)
    }

    pub fn between(&mut self, min: i32, exclusive_max: i32) -> Result<i32, InvalidRange> {
        if min > exclusive_max {
            return Err(InvalidRange);
        }
        let width = exclusive_max as i64 - min as i64;
        if width <= i32::MAX as i64 {
            return Ok((self.next_double() * width as f64) as i32 + min);
        }
        let mut signed = self.next_i32();
        if self.next_i32() % 2 == 0 {
            signed = -signed;
        }
        let sample = (signed as f64 + 2_147_483_646.0) / 4_294_967_293.0;
        Ok(((sample * width as f64) as i64 + min as i64) as i32)
    }

    /// One draw per byte.
    pub fn fill_bytes(&mut self, output: &mut [u8]) {
        // Short requests, such as 16-byte seeds, are cheaper one draw at a
        // time than through the vectors.
        if output.len() < 128 {
            for byte in output {
                *byte = self.next_i32() as u8;
            }
            return;
        }
        // Position (from slot 1) of the slot the next draw overwrites: it
        // holds the draw from 55 draws ago, the oldest one.
        let start = self.next % 55;
        let state: &mut [i32; 55] = (&mut self.values[1..]).try_into().expect("55 slots");
        if start > 0 {
            state.rotate_left(start);
        }
        crate::simd::lagged_draws(state, output);
        (self.next, self.next_pair) = (0, 21);
        // Zero only before the first draw.
        self.turned = (self.turned + start + output.len() - 1) % 55 + 1;
    }

    /// Advances by `count` draws without returning them.
    pub fn skip_draws(&mut self, mut count: usize) {
        let mut ignored = [0; 4096];
        while count > 0 {
            let some = count.min(ignored.len());
            self.fill_bytes(&mut ignored[..some]);
            count -= some;
        }
    }

    /// Draws up to `count` values, stopping after the first `< limit`.
    #[inline]
    pub fn first_below_limit(&mut self, count: usize, limit: i32) -> Option<usize> {
        let mut next = self.next;
        let mut next_pair = self.next_pair;
        for index in 0..count {
            next = if next >= 55 { 1 } else { next + 1 };
            next_pair = if next_pair >= 55 { 1 } else { next_pair + 1 };
            let mut value = self.values[next].wrapping_sub(self.values[next_pair]);
            if value == i32::MAX {
                value -= 1;
            }
            if value < 0 {
                value = value.wrapping_add(i32::MAX);
            }
            self.values[next] = value;
            if value < limit {
                self.next = next;
                self.next_pair = next_pair;
                return Some(index);
            }
        }
        self.next = next;
        self.next_pair = next_pair;
        None
    }

    /// One `next_i32` per byte, for tests.
    #[cfg(test)]
    pub fn fill_bytes_by_draw(&mut self, output: &mut [u8]) {
        for byte in output {
            *byte = self.next_i32() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_draws_and_first_below_limit_match_next_i32() {
        let mut a = MonoRandom::new(42);
        let mut b = MonoRandom::new(42);
        for count in [0, 1, 55, 127, 128, 512, 1024, 1500] {
            a.skip_draws(count);
            for _ in 0..count {
                b.next_i32();
            }
            assert_eq!(a.next_i32(), b.next_i32());
        }
        assert_eq!(
            a.first_below_limit(1000, 214_748_365),
            (0..1000).find(|_| b.next_i32() < 214_748_365)
        );
        assert_eq!(a.next_i32(), b.next_i32());
    }

    #[test]
    fn block_fill_matches_the_per_draw_stream() {
        let mut lengths = 0x1234_5678_u32;
        for seed in [0, 1, -7, 12345, i32::MIN, i32::MAX] {
            let mut fast = MonoRandom::new(seed);
            let mut slow = MonoRandom::new(seed);
            for round in 0..400 {
                lengths ^= lengths << 13;
                lengths ^= lengths >> 17;
                lengths ^= lengths << 5;
                let count = match round % 4 {
                    0 => lengths % 8,
                    1 => lengths % 70,
                    2 => lengths % 600,
                    _ => lengths % 5000,
                } as usize;
                let mut a = vec![0_u8; count];
                let mut b = vec![0_u8; count];
                fast.fill_bytes(&mut a);
                slow.fill_bytes_by_draw(&mut b);
                assert_eq!(a, b, "seed {seed} round {round} count {count}");
                assert_eq!(
                    fast.snapshot(),
                    slow.snapshot(),
                    "seed {seed} round {round}"
                );
                if round % 3 == 0 {
                    assert_eq!(fast.next_i32(), slow.next_i32());
                }
            }
        }
    }

    #[test]
    fn invalid_ranges_do_not_advance_stream() {
        let mut actual = MonoRandom::new(7);
        assert_eq!(actual.below(-1), Err(InvalidRange));
        assert_eq!(actual.between(1, 0), Err(InvalidRange));
        assert_eq!(actual.next_i32(), MonoRandom::new(7).next_i32());
    }

    #[test]
    fn run_fill_matches_one_draw_per_byte() {
        for seed in [0, 1, 7, -12345, i32::MIN, i32::MAX] {
            let mut fast = MonoRandom::new(seed);
            let mut slow = MonoRandom::new(seed);
            // Mixed lengths and interleaved draws cover every run boundary.
            for length in [0, 1, 3, 20, 21, 33, 34, 35, 55, 56, 110, 4096, 7] {
                let mut actual = vec![0_u8; length];
                fast.fill_bytes(&mut actual);
                let expected: Vec<u8> = (0..length).map(|_| slow.next_i32() as u8).collect();
                assert_eq!(actual, expected, "seed {seed} length {length}");
                assert_eq!(fast.next_i32(), slow.next_i32());
            }
            assert_eq!(fast.snapshot(), slow.snapshot());
        }
    }

    #[test]
    fn equal_bounds_still_consume_a_draw() {
        let mut actual = MonoRandom::new(7);
        let mut expected = actual.clone();
        assert_eq!(actual.between(42, 42), Ok(42));
        expected.next_i32();
        assert_eq!(actual.next_i32(), expected.next_i32());
    }
}
