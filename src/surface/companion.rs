//! The companions that plants want to grow beside.
//!
//! A plant draws offsets of -3 to 3 on both axes until one is at most three
//! steps away, then plants until one is another kind. What all buffered draws
//! would mean is worked out together, and as bit maps of the draws that would
//! be accepted, so a choice takes two searches for a bit instead of a loop
//! that the processor cannot predict.
//!
//! Most plants never tell their companion. Those of a field only find out how
//! many draws they took, and keep what the draws mean.
use super::*;
use crate::{
    simd,
    streams::{BufferedCrypto, RandomStream},
};

const PAIRS: u64 = 0x5555_5555_5555_5555;

/// What the draws of the current buffer mean as part of a choice.
#[derive(Clone, Debug, Default)]
pub(super) struct Companions {
    refill: Option<u64>,
    /// Draws the buffer holds.
    count: usize,
    /// See `simd::kinds`.
    kinds: Vec<u8>,
    /// Draws that begin an offset that is accepted.
    near: Vec<u8>,
    /// Draws of another plant than each, for the plants that asked.
    others: [Vec<u8>; 4],
}

/// At least 57 bits of a map from `index` on.
#[inline(always)]
fn bits(map: &[u8], index: usize) -> Option<u64> {
    let bytes = map.get(index / 8..)?.first_chunk::<8>()?;
    Some(u64::from_le_bytes(*bytes) >> (index % 8))
}

impl Companions {
    /// Works out the meaning of the buffer's draws for plant `own`, and
    /// returns which draw is next.
    #[inline]
    fn look(&mut self, poly: &BufferedCrypto, own: usize) -> usize {
        if self.refill != Some(poly.refill_id()) {
            self.read(poly);
        }
        if self.others[own].is_empty() {
            simd::others(&self.kinds, own, &mut self.others[own]);
        }
        (poly.buffer().len() - poly.buffered().len()) / 4
    }
    #[inline(never)]
    fn read(&mut self, poly: &BufferedCrypto) {
        self.refill = Some(poly.refill_id());
        let words = poly.buffer().as_chunks::<4>().0;
        self.count = words.len();
        simd::kinds(words, &mut self.kinds);
        simd::near(&self.kinds, &mut self.near);
        self.others.iter_mut().for_each(Vec::clear);
    }
    /// The next choice of plant `own` from the draw at `at`, and the draw
    /// after it: the offset in bits 0..=2 and 3..=5, then the plant. None when
    /// it reaches past the buffer, or far.
    #[inline(always)]
    fn next(&self, at: usize, own: usize) -> Option<(u8, usize)> {
        let near = bits(&self.near, at)? & PAIRS;
        if near == 0 {
            return None;
        }
        let pair = near.trailing_zeros() as usize;
        let others = bits(&self.others[own], at)? >> pair >> 2;
        if others == 0 {
            return None;
        }
        let plant = pair + 2 + others.trailing_zeros() as usize;
        let drawn = self.kinds.get(at..self.count)?.get(..plant + 1)?;
        let code = drawn[pair] & 7 | (drawn[pair + 1] & 7) << 3 | drawn[plant] >> 3 << 6;
        Some((code, at + plant + 1))
    }
    /// The draw after the first of another plant than `own`, from `at` on.
    #[inline(always)]
    fn next_plant(&self, at: usize, own: usize) -> Option<usize> {
        let others = bits(&self.others[own], at)?;
        let next = at + others.trailing_zeros() as usize + 1;
        (others != 0 && next <= self.count).then_some(next)
    }
    /// Chooses the companion of a plant `own`, as a code.
    #[inline]
    pub fn choose(&mut self, poly: &mut BufferedCrypto, own: usize) -> Result<u8> {
        let at = self.look(poly, own);
        if let Some((code, next)) = self.next(at, own) {
            poly.consume(4 * (next - at));
            return Ok(code);
        }
        let mut taken = vec![];
        Self::draw(poly, own, false, &mut taken)?;
        Ok(codes(&taken, own).next().expect("a choice"))
    }
    /// Chooses the companions of `count` plants `own`, and appends the kinds
    /// of the draws that took to `taken`.
    pub fn choose_many(
        &mut self,
        poly: &mut BufferedCrypto,
        own: usize,
        count: usize,
        taken: &mut Vec<u8>,
    ) -> Result<()> {
        let mut left = count;
        while left > 0 {
            let first = self.look(poly, own);
            let (mut at, mut plant);
            (at, plant, left) = self.follow(first, own, left);
            while left > 0
                && let Some(next) = if plant {
                    self.next_plant(at, own)
                } else {
                    self.next(at, own).map(|(_, next)| next)
                }
            {
                (at, plant) = (next, false);
                left -= 1;
            }
            taken.extend_from_slice(&self.kinds[first..at]);
            poly.consume(4 * (at - first));
            if left > 0 {
                // This one's draws reach past the buffer.
                Self::draw(poly, own, plant, taken)?;
                left -= 1;
            }
        }
        Ok(())
    }
    /// Follows many choices from the draw at `at` on. Returns a draw at which
    /// a choice begins, or is about to draw its plant, and how many are left.
    fn follow(&mut self, at: usize, own: usize, left: usize) -> (usize, bool, usize) {
        let (start, end) = (at / 64, self.count / 64);
        if start >= end {
            return (at, false, left);
        }
        let near = &mut self.near.as_chunks_mut::<8>().0[start..end];
        let others = &self.others[own].as_chunks::<8>().0[start..end];
        // No offset before `at` is accepted, so that the choice may as well
        // begin with the first ones.
        let whole = near[0];
        near[0] = (u64::from_le_bytes(whole) & u64::MAX << (at % 64)).to_le_bytes();
        let (groups, place, left) = simd::follow(near, others, at % 2, left);
        near[0] = whole;
        if groups == 0 {
            return (at, false, left);
        }
        let after = 64 * start + 16 * groups + place % 2;
        // An offset may have its first half in this buffer.
        let half = if after > self.count { 2 } else { 0 };
        (after - half, place >= 2, left)
    }
    /// One choice, one draw at a time, or the rest of one that has an offset.
    #[cold]
    fn draw(
        poly: &mut BufferedCrypto,
        own: usize,
        mut near: bool,
        taken: &mut Vec<u8>,
    ) -> Result<()> {
        let mut draw = || -> Result<u8> {
            let kind = simd::kind(poly.next_word().map_err(stream_error)?);
            taken.push(kind);
            Ok(kind)
        };
        while !near {
            near = is_near(draw()?, draw()?);
        }
        while usize::from(draw()? >> 3) == own {}
        Ok(())
    }
}
/// Whether two halves make an offset of one to three steps.
fn is_near(x: u8, y: u8) -> bool {
    (1..=3).contains(&((x & 7).abs_diff(3) + (y & 7).abs_diff(3)))
}
/// The codes of the choices of plants `own` that took draws of `kinds`.
pub(super) fn codes(kinds: &[u8], own: usize) -> impl Iterator<Item = u8> {
    let mut kinds = kinds.iter().copied();
    std::iter::from_fn(move || {
        loop {
            let (x, y) = (kinds.next()?, kinds.next()?);
            if is_near(x, y) {
                let plant = kinds.find(|kind| usize::from(kind >> 3) != own)?;
                return Some(x & 7 | (y & 7) << 3 | plant >> 3 << 6);
            }
        }
    })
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
    pub(super) fn companion(&self, position: Position, code: u8) -> (u16, Position) {
        let target = Position::new(
            position.x + i32::from(code & 7) - 3,
            position.y + i32::from(code >> 3 & 7) - 3,
        );
        (
            self.plants()[usize::from(code >> 6)],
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
            let code = self.companions.choose(poly, own)?;
            return Ok(self.companion(position, code));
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

    /// A choice as the original makes it.
    fn one(poly: &mut BufferedCrypto, own: usize) -> u8 {
        let (x, y) = loop {
            let mut half = || poly.between(-3, 4).unwrap();
            let (x, y) = (half(), half());
            if (x, y) != (0, 0) && x.abs() + y.abs() <= 3 {
                break (x, y);
            }
        };
        loop {
            let plant = poly.below(4).unwrap();
            if plant != own as i32 {
                return ((x + 3) | (y + 3) << 3 | plant << 6) as u8;
            }
        }
    }
    #[test]
    fn companions_match_one_draw_at_a_time() {
        for buffer in [8, 40, 200, 256, 1000, 1024, 4096] {
            let stream = || BufferedCrypto::new(3, buffer, 1, Entropy::seeded(9)).unwrap();
            let (mut fast, mut slow) = (stream(), stream());
            let mut companions = Companions::default();
            let counts = [1, 3, 341, 7, 1024, 0, 2, 900, 1, 1, 6, 8, 40];
            for (round, count) in counts.into_iter().cycle().take(400).enumerate() {
                let own = round % 4;
                let expected: Vec<u8> = (0..count).map(|_| one(&mut slow, own)).collect();
                let actual: Vec<u8> = if round % 5 == 0 {
                    let mut choose = |_| companions.choose(&mut fast, own).unwrap();
                    (0..count).map(&mut choose).collect()
                } else {
                    let mut taken = vec![];
                    companions
                        .choose_many(&mut fast, own, count, &mut taken)
                        .unwrap();
                    codes(&taken, own).collect()
                };
                assert_eq!(actual, expected, "buffer {buffer} count {count}");
                assert_eq!(fast.buffered().len(), slow.buffered().len());
                if round % 3 == 0 {
                    assert_eq!(fast.next_i32().unwrap(), slow.next_i32().unwrap());
                }
            }
        }
    }
}
