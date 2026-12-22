//! The companions that plants want to grow beside.
//!
//! A plant draws offsets of -3 to 3 on both axes until one is at most three
//! steps away, then plants until one is another kind. What all buffered draws
//! would mean is worked out together, and as bit maps of the draws that would
//! be accepted, so a choice takes two searches for a bit instead of a loop
//! that the processor cannot predict.
use super::*;
use crate::streams::{BufferedCrypto, RandomStream};

/// Bytes after each bit map, so that eight can always be read.
const PADDING: usize = 8;
const PAIRS: u64 = 0x5555_5555_5555_5555;

/// What the draws of the current buffer mean as part of a choice.
#[derive(Clone, Debug, Default)]
pub(super) struct Companions {
    refill: Option<u64>,
    /// Draws the buffer holds.
    count: usize,
    /// Each draw as `between(-3, 4) + 3 | below(4) << 3`.
    kinds: Vec<u8>,
    /// Draws that begin an offset that is accepted.
    near: Vec<u8>,
    /// Draws of another plant than each.
    others: [Vec<u8>; 4],
    meanings: Vec<crate::simd::Meanings>,
}

/// At least 57 bits of a map from `index` on.
#[inline(always)]
fn bits(map: &[u8], index: usize) -> Option<u64> {
    let bytes = map.get(index / 8..)?.first_chunk::<8>()?;
    Some(u64::from_le_bytes(*bytes) >> (index % 8))
}

impl Companions {
    /// Works out the meaning of the buffer's draws.
    #[inline(never)]
    fn read(&mut self, poly: &BufferedCrypto) {
        self.refill = Some(poly.refill_id());
        let words = poly.buffer().as_chunks::<4>().0;
        self.count = words.len();
        crate::simd::meanings(words, &mut self.meanings);
        self.kinds.clear();
        self.near.clear();
        for meaning in &self.meanings {
            self.kinds.extend_from_slice(&meaning.kinds);
            self.near.extend_from_slice(&meaning.near.to_le_bytes());
        }
        self.near.extend_from_slice(&[0; PADDING]);
        for (own, others) in self.others.iter_mut().enumerate() {
            others.clear();
            for meaning in &self.meanings {
                others.extend_from_slice(&meaning.others[own].to_le_bytes());
            }
            others.extend_from_slice(&[0; PADDING]);
        }
    }
    /// The next choice of plant `own` from the draw at `at`, and the draw
    /// after it: the offset in bits 0..=2 and 3..=5, then the plant. None when
    /// it reaches past the buffer, or far.
    #[inline(always)]
    fn next(&self, at: usize, own: usize) -> Option<(u16, usize)> {
        let near = bits(&self.near, at)? & PAIRS;
        let others = bits(&self.others[own], at)?;
        if near == 0 {
            return None;
        }
        let pair = near.trailing_zeros() as usize;
        let others = others >> pair >> 2;
        if others == 0 {
            return None;
        }
        let plant = pair + 2 + others.trailing_zeros() as usize;
        let drawn = self.kinds.get(at..self.count)?.get(..plant + 1)?;
        let code = u16::from(drawn[pair] & 7)
            | u16::from(drawn[pair + 1] & 7) << 3
            | u16::from(drawn[plant] >> 3) << 6;
        Some((code, at + plant + 1))
    }
    /// Chooses the companions of `count` plants `own`, as codes.
    #[inline]
    pub fn choose(
        &mut self,
        poly: &mut BufferedCrypto,
        own: usize,
        count: usize,
        mut each: impl FnMut(u16),
    ) -> Result<()> {
        let mut left = count;
        while left > 0 {
            if self.refill != Some(poly.refill_id()) {
                self.read(poly);
            }
            let first = (poly.buffer().len() - poly.buffered().len()) / 4;
            let mut at = first;
            while left > 0
                && let Some((code, next)) = self.next(at, own)
            {
                each(code);
                at = next;
                left -= 1;
            }
            poly.consume(4 * (at - first));
            if left > 0 {
                // This one's draws reach past the buffer.
                each(Self::draw(poly, own)?);
                left -= 1;
            }
        }
        Ok(())
    }
    /// One choice, one draw at a time.
    #[cold]
    fn draw(poly: &mut BufferedCrypto, own: usize) -> Result<u16> {
        let (x, y) = loop {
            let x = poly.between(-3, 4).map_err(stream_error)?;
            let y = poly.between(-3, 4).map_err(stream_error)?;
            if (x, y) != (0, 0) && x.abs() + y.abs() <= 3 {
                break (x, y);
            }
        };
        loop {
            let plant = poly.below(4).map_err(stream_error)?;
            if plant != own as i32 {
                return Ok(((x + 3) | (y + 3) << 3 | plant << 6) as u16);
            }
        }
    }
}

impl World {
    /// The plants that can be companions, in the order they are drawn by.
    #[inline]
    fn plants(&self) -> [u16; 4] {
        [
            self.ids.grass,
            self.ids.bush,
            self.ids.carrot,
            self.ids.tree,
        ]
    }
    /// The plant and place that a code of `Companions` stands for.
    #[inline]
    pub(super) fn companion(&self, position: Position, code: u16) -> (u16, Position) {
        let target = Position::new(
            position.x + i32::from(code & 7) - 3,
            position.y + i32::from(code >> 3 & 7) - 3,
        );
        (
            self.plants()[usize::from(code >> 6 & 3)],
            self.size.wrap(target),
        )
    }
    /// Draws the companion of a new plant.
    pub(super) fn draw_companion(
        &mut self,
        position: Position,
        own: u16,
    ) -> Result<(u16, Position)> {
        let plants = self.plants();
        // On a small farm, an offset can lead back to the plant.
        if self.size.width.min(self.size.height) >= 4
            && let RandomStream::Crypto(poly) = &mut self.random.poly
            && let Some(own) = plants.iter().position(|plant| *plant == own)
            && !plants[own + 1..].contains(&plants[own])
        {
            let mut chosen = 0;
            self.companions.choose(poly, own, 1, |code| chosen = code)?;
            return Ok(self.companion(position, chosen));
        }
        let poly = &mut self.random.poly;
        let target = loop {
            let x = poly.between(-3, 4).map_err(stream_error)?;
            let y = poly.between(-3, 4).map_err(stream_error)?;
            let target = self
                .size
                .wrap(Position::new(position.x + x, position.y + y));
            if self.size.height == 1 || (target != position && x.abs() + y.abs() <= 3) {
                break target;
            }
        };
        loop {
            let plant = plants[poly.below(4).map_err(stream_error)? as usize];
            if plant != own {
                return Ok((plant, target));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::Entropy;

    #[test]
    fn companions_match_one_draw_at_a_time() {
        for buffer in [8, 40, 200, 4096] {
            let stream = || BufferedCrypto::new(3, buffer, 1, Entropy::seeded(9)).unwrap();
            let (mut fast, mut slow) = (stream(), stream());
            let mut companions = Companions::default();
            for (round, count) in [1, 3, 341, 7, 1024, 2, 900, 1, 1].into_iter().enumerate() {
                let own = round % 4;
                let mut actual = vec![];
                companions
                    .choose(&mut fast, own, count, |code| actual.push(code))
                    .unwrap();
                let expected: Vec<u16> = (0..count)
                    .map(|_| Companions::draw(&mut slow, own).unwrap())
                    .collect();
                assert_eq!(actual, expected, "buffer {buffer} count {count}");
                assert_eq!(fast.next_i32().unwrap(), slow.next_i32().unwrap());
            }
        }
    }
}
