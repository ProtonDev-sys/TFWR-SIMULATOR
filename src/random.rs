//! Internal seeded stream compatibility, not a script-visible prediction helper.
//! Entropy-backed leaderboard streams are a separate, not-yet-implemented system.

#[derive(Clone)]
pub struct MonoRandom {
    values: [i32; 56],
    next: usize,
    next_pair: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidRange;

impl MonoRandom {
    /// Engine checkpoint/debug state, never a script-visible RNG facility.
    pub fn snapshot(&self) -> (usize, usize, [i32; 56]) {
        (self.next, self.next_pair, self.values)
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

    /// One draw per byte. Each draw subtracts the draws 34 and 55 before
    /// it, so the stream is laid out as a line of draws: blocks of 32 depend
    /// only on earlier blocks and are computed side by side. The last 55
    /// draws then go back to the slots the per-draw path would have left.
    pub fn fill_bytes(&mut self, output: &mut [u8]) {
        // Short requests, such as 16-byte seeds, are cheaper one draw at a
        // time than through the block buffer.
        if output.len() < 128 {
            for byte in output {
                *byte = self.next_i32() as u8;
            }
            return;
        }
        const BLOCK: usize = 4096;
        let mut history = [0_i32; 55 + BLOCK + 32];
        for chunk in output.chunks_mut(BLOCK) {
            let count = chunk.len();
            // Position (from slot 1) of the slot the next draw overwrites:
            // it holds the draw from 55 draws ago, the oldest one.
            let start = if self.next >= 55 { 0 } else { self.next };
            let state = &mut self.values[1..];
            history[..55 - start].copy_from_slice(&state[start..]);
            history[55 - start..55].copy_from_slice(&state[..start]);
            // Whole blocks of 32 past the end are computed too and ignored.
            let mut index = 55;
            while index < 55 + count {
                let (past, current) = history.split_at_mut(index);
                let older: &[i32; 32] = past[index - 55..index - 23].try_into().unwrap();
                let pairs: &[i32; 32] = past[index - 34..index - 2].try_into().unwrap();
                let current: &mut [i32; 32] = (&mut current[..32]).try_into().unwrap();
                for lane in 0..32 {
                    let value = older[lane].wrapping_sub(pairs[lane]);
                    let value = value - i32::from(value == i32::MAX);
                    current[lane] = value.wrapping_add((value >> 31) & i32::MAX);
                }
                index += 32;
            }
            for (byte, &value) in chunk.iter_mut().zip(&history[55..55 + count]) {
                *byte = value as u8;
            }
            let end = (start + count) % 55;
            let latest = &history[count..count + 55];
            state[end..].copy_from_slice(&latest[..55 - end]);
            state[..end].copy_from_slice(&latest[55 - end..]);
            let advance = |slot: usize| (if slot == 0 { 54 } else { slot - 1 } + count) % 55 + 1;
            self.next = advance(self.next);
            self.next_pair = advance(self.next_pair);
        }
    }

    /// Advance by `count` draws without returning them, using the same
    /// 32-lane block schedule as `fill_bytes`.
    pub fn skip_draws(&mut self, mut count: usize) {
        if count < 128 {
            for _ in 0..count {
                self.next_i32();
            }
            return;
        }
        const BLOCK: usize = 4096;
        let mut history = [0_i32; 55 + BLOCK + 32];
        while count > 0 {
            let chunk = count.min(BLOCK);
            let start = if self.next >= 55 { 0 } else { self.next };
            let state = &mut self.values[1..];
            history[..55 - start].copy_from_slice(&state[start..]);
            history[55 - start..55].copy_from_slice(&state[..start]);
            let mut index = 55;
            while index < 55 + chunk {
                let (past, current) = history.split_at_mut(index);
                let older: &[i32; 32] = past[index - 55..index - 23].try_into().unwrap();
                let pairs: &[i32; 32] = past[index - 34..index - 2].try_into().unwrap();
                let current: &mut [i32; 32] = (&mut current[..32]).try_into().unwrap();
                for lane in 0..32 {
                    let value = older[lane].wrapping_sub(pairs[lane]);
                    let value = value - i32::from(value == i32::MAX);
                    current[lane] = value.wrapping_add((value >> 31) & i32::MAX);
                }
                index += 32;
            }
            let end = (start + chunk) % 55;
            let latest = &history[chunk..chunk + 55];
            state[end..].copy_from_slice(&latest[..55 - end]);
            state[..end].copy_from_slice(&latest[55 - end..]);
            let advance = |slot: usize| (if slot == 0 { 54 } else { slot - 1 } + chunk) % 55 + 1;
            self.next = advance(self.next);
            self.next_pair = advance(self.next_pair);
            count -= chunk;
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
