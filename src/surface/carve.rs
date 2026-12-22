//! Carves mazes.
use super::*;
use crate::{simd::ranks, streams::RandomStream};

const ALL: u8 = 0b1111;
/// For each outcome of `ranks` and each set of free neighbors, the free one
/// with the least draw, and the first of equals.
const WAYS: [[u8; 16]; 64] = {
    // The comparisons. A bit is set if the second is less.
    const PAIRS: [(usize, usize); 6] = [(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3)];
    let mut ways = [[0; 16]; 64];
    let mut ranks = 0;
    while ranks < 64 {
        let mut free = 1;
        while free < 16 {
            let mut best = 4;
            let mut side = 0;
            while side < 4 {
                if free >> side & 1 != 0 {
                    if best == 4 {
                        best = side;
                    } else {
                        let mut pair = 0;
                        while pair < 6 {
                            if PAIRS[pair].0 == best && PAIRS[pair].1 == side {
                                break;
                            }
                            pair += 1;
                        }
                        if ranks >> pair & 1 != 0 {
                            best = side;
                        }
                    }
                }
                side += 1;
            }
            ways[ranks][free] = best as u8;
            free += 1;
        }
        ranks += 1;
    }
    ways
};
/// The same with all that a step needs, for rows of `ROW` cells: the wall to
/// open in bits 0..=3, the walls the next cell is left with in bits 4..=7,
/// four times the way in bits 8..=11, and the distance to the next cell above.
struct Steps<const ROW: usize>;
impl<const ROW: usize> Steps<ROW> {
    const TABLE: [[u32; 16]; 64] = {
        let distances = [ROW as i32, 1, -(ROW as i32), -1];
        let mut table = [[0; 16]; 64];
        let mut index = 0;
        while index < 64 * 16 {
            let way = WAYS[index / 16][index % 16] as usize;
            let next = ALL ^ 1 << (way ^ 2);
            table[index / 16][index % 16] = 1 << way
                | (next as u32) << 4
                | (4 * way as u32) << 8
                | (distances[way] as u32) << 16;
            index += 1;
        }
        table
    };
}

/// Buffers for carving mazes. Rows are longer than the maze's square, which
/// has a border around it.
#[derive(Clone, Debug, Default)]
pub(super) struct Carver {
    /// Bits 0..=3 of each cell: walls to the north, east, south and west.
    pub walls: Vec<u8>,
    /// The same in long rows.
    bordered: Vec<u8>,
    /// Neighbors in the same directions that the maze has not reached.
    free: Vec<u8>,
    /// `free` before the maze begins, and the side of its square.
    untouched: Vec<u8>,
    side: usize,
    /// The path to the current cell, without it, and its dead ends.
    path: Vec<u32>,
    dead_ends: Vec<u32>,
    /// The current cell, and the cells on the path.
    at: usize,
    depth: usize,
}
impl Carver {
    /// Carves a maze and picks the treasure's cell.
    pub fn carve(&mut self, random: &mut RandomStream, size: i32) -> Result<usize> {
        if size <= 62 {
            self.carve_in::<64, 4096>(random, size as usize)
        } else if size <= 1022 {
            self.carve_in::<1024, 1_048_576>(random, size as usize)
        } else {
            Err(Error("maze_too_large".into()))
        }
    }
    fn prepare<const ROW: usize, const CELLS: usize>(&mut self, side: usize) {
        if self.side != side || self.untouched.is_empty() {
            self.side = side;
            self.untouched.clear();
            self.untouched.resize(CELLS, 0);
            for y in 1..=side {
                for x in 1..=side {
                    self.untouched[y * ROW + x] = u8::from(y < side)
                        | u8::from(x < side) << 1
                        | u8::from(y > 1) << 2
                        | u8::from(x > 1) << 3;
                }
            }
            self.free.resize(CELLS, 0);
            self.bordered.resize(CELLS, ALL);
            self.path.resize(CELLS, 0);
        }
        let used = (side + 2) * ROW;
        self.free[..used].copy_from_slice(&self.untouched[..used]);
        self.bordered[..used].fill(ALL);
        self.dead_ends.clear();
    }
    /// Searches depth first.
    ///
    /// At each step the original sorts the four directions by a draw each (a
    /// stable sort) and goes to the first free neighbor in that order.
    fn carve_in<const ROW: usize, const CELLS: usize>(
        &mut self,
        random: &mut RandomStream,
        side: usize,
    ) -> Result<usize> {
        let start = random.below((side * side) as i32).map_err(stream_error)? as usize;
        self.prepare::<ROW, CELLS>(side);
        self.at = (start / side + 1) * ROW + start % side + 1;
        self.depth = 0;
        Self::take::<ROW, CELLS>((&mut self.free[..]).try_into().expect("cells"), self.at);
        let mut done = false;
        while !done {
            // As far as the buffered draws last, then one step.
            if let RandomStream::Crypto(random) = random {
                let (used, skipped);
                (used, skipped, done) = self.search::<ROW, CELLS>(random.buffered());
                random.consume(used);
                random.skip_draws(skipped).map_err(stream_error)?;
                if done {
                    break;
                }
            }
            let draws = random.next_i32_x4().map_err(stream_error)?;
            let mut words = [0; 16];
            for (word, draw) in words.as_chunks_mut::<4>().0.iter_mut().zip(draws) {
                *word = draw.to_le_bytes();
            }
            let skipped;
            (_, skipped, done) = self.search::<ROW, CELLS>(&words);
            random.skip_draws(skipped).map_err(stream_error)?;
        }
        self.walls.clear();
        for y in 1..=side {
            let line = &self.bordered[y * ROW + 1..][..side];
            self.walls.extend_from_slice(line);
        }
        let index = random
            .below(self.dead_ends.len() as i32 - 1)
            .map_err(stream_error)?;
        let end = self.dead_ends[index as usize] as usize;
        Ok((end / ROW - 1) * side + end % ROW - 1)
    }
    /// The free neighbors of each neighbor of `at`, four bits each.
    #[inline(always)]
    fn around<const ROW: usize, const CELLS: usize>(free: &[u8; CELLS], at: usize) -> u32 {
        assert!((ROW..CELLS - ROW).contains(&at));
        u32::from(free[at + ROW])
            | u32::from(free[at + 1]) << 4
            | u32::from(free[at - ROW]) << 8
            | u32::from(free[at - 1]) << 12
    }
    /// The same after `at` is taken: none of its neighbors can go there.
    #[inline(always)]
    fn take<const ROW: usize, const CELLS: usize>(free: &mut [u8; CELLS], at: usize) -> u32 {
        assert!((ROW..CELLS - ROW).contains(&at));
        let a = free[at + ROW] & !(1 << 2);
        free[at + ROW] = a;
        let b = free[at + 1] & !(1 << 3);
        free[at + 1] = b;
        let c = free[at - ROW] & !(1 << 0);
        free[at - ROW] = c;
        let d = free[at - 1] & !(1 << 1);
        free[at - 1] = d;
        u32::from(a) | u32::from(b) << 4 | u32::from(c) << 8 | u32::from(d) << 12
    }
    /// Searches with the draws in `bytes`. Returns how many bytes it used,
    /// how many draws to skip after those, and whether the maze is finished.
    #[inline(never)]
    fn search<const ROW: usize, const CELLS: usize>(
        &mut self,
        bytes: &[u8],
    ) -> (usize, usize, bool) {
        let free: &mut [u8; CELLS] = (&mut self.free[..]).try_into().expect("cells");
        let bordered: &mut [u8; CELLS] = (&mut self.bordered[..]).try_into().expect("cells");
        let path: &mut [u32; CELLS] = (&mut self.path[..]).try_into().expect("cells");
        let steps = bytes.as_chunks::<16>().0;
        let (mut at, mut depth, mut used) = (self.at, self.depth, 0);
        let mut near = u32::from(free[at]);
        let mut around = Self::around::<ROW, CELLS>(free, at);
        let (skipped, done) = loop {
            while near != 0
                && let Some(words) = steps.get(used)
            {
                used += 1;
                let step = Steps::<ROW>::TABLE[ranks(words) % 64][near as usize % 16];
                path[depth % CELLS] = at as u32;
                depth += 1;
                bordered[at % CELLS] ^= (step & 0b1111) as u8;
                at = at.wrapping_add_signed((step as i32 >> 16) as isize) % CELLS;
                bordered[at] = (step >> 4 & 0b1111) as u8;
                // Known before anything is read at the new cell.
                near = around >> (step >> 8 & 0b1111) & 0b1111;
                around = Self::take::<ROW, CELLS>(free, at);
            }
            if used == steps.len() {
                break (0, false);
            }
            self.dead_ends.push(at as u32);
            // Every cell on the way back without a free neighbor draws too.
            used += 1;
            let mut done = true;
            while depth > 0 {
                depth -= 1;
                at = path[depth % CELLS] as usize % CELLS;
                near = u32::from(free[at]);
                if near != 0 {
                    done = false;
                    around = Self::around::<ROW, CELLS>(free, at);
                    break;
                }
                used += 1;
            }
            if done || used > steps.len() {
                let over = used.saturating_sub(steps.len());
                used -= over;
                break (4 * over, done);
            }
        };
        (self.at, self.depth) = (at, depth);
        (16 * used, skipped, done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{BufferedCrypto, Entropy};

    /// The original's order: a stable sort of the directions by their draws.
    fn sorted(draws: [i32; 4]) -> [usize; 4] {
        let mut order = [0, 1, 2, 3];
        order.sort_by_key(|direction: &usize| draws[*direction]);
        order
    }
    #[test]
    fn the_first_free_direction_is_that_of_the_stable_sort() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for round in 0..200_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Narrow ranges force ties.
            let spread = [2, 3, 1000, i32::MAX as u64][round % 4];
            let draws = std::array::from_fn(|lane| ((state >> (lane * 13)) % spread) as i32);
            let free = (state >> 60) as usize;
            let expected = sorted(draws)
                .into_iter()
                .find(|direction| free >> direction & 1 != 0);
            let bytes = draws.map(i32::to_le_bytes);
            let ranks = ranks(bytes.as_flattened().try_into().unwrap());
            let way = (free != 0).then(|| usize::from(WAYS[ranks][free]));
            assert_eq!(way, expected, "{draws:?}");
        }
    }
    #[test]
    fn carving_matches_the_original_search() {
        let mut carver = Carver::default();
        let streams = || {
            [
                RandomStream::Seeded(crate::random::MonoRandom::new(5)),
                RandomStream::Crypto(BufferedCrypto::new(1, 4096, 1, Entropy::seeded(2)).unwrap()),
            ]
        };
        for (mut fast, mut slow) in streams().into_iter().zip(streams()) {
            for size in [1, 2, 3, 7, 32, 2, 62, 63, 32, 16] {
                let mut walls = vec![[true; 4]; (size * size) as usize];
                let mut visited = vec![false; walls.len()];
                let mut ends = vec![];
                let mut dead = false;
                let mut path = vec![slow.below(size * size).unwrap()];
                visited[path[0] as usize] = true;
                while let Some(&cell) = path.last() {
                    let draws = std::array::from_fn(|_| slow.next_i32().unwrap());
                    let mut found = false;
                    for index in sorted(draws) {
                        let direction = Direction::ALL[index];
                        let next = Position::new(cell % size, cell / size).offset(direction);
                        let inside = (0..size).contains(&next.x) && (0..size).contains(&next.y);
                        let next = next.x + next.y * size;
                        if inside && !visited[next as usize] {
                            visited[next as usize] = true;
                            walls[cell as usize][index] = false;
                            walls[next as usize][direction.reverse() as usize] = false;
                            path.push(next);
                            (found, dead) = (true, false);
                            break;
                        }
                    }
                    if !found {
                        path.pop();
                        if !dead {
                            ends.push(cell);
                            dead = true;
                        }
                    }
                }
                let end = ends[slow.below(ends.len() as i32 - 1).unwrap() as usize];
                assert_eq!(carver.carve(&mut fast, size).unwrap(), end as usize);
                let carved: Vec<[bool; 4]> = carver
                    .walls
                    .iter()
                    .map(|bits| std::array::from_fn(|side| bits >> side & 1 != 0))
                    .collect();
                assert_eq!(carved, walls, "size {size}");
                assert_eq!(fast.next_i32().unwrap(), slow.next_i32().unwrap());
            }
        }
    }
}
