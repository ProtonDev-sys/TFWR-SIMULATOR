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
/// Buffers for carving mazes, which have a border around the square.
#[derive(Clone, Debug, Default)]
pub(super) struct Carver {
    /// Bits 0..=3 of each cell: walls to the north, east, south and west.
    pub walls: Vec<u8>,
    /// The same with the border.
    bordered: Vec<u8>,
    /// Neighbors in the same directions that the maze has not reached.
    free: Vec<u8>,
    /// `free` before the maze begins, and the side of its square.
    untouched: Vec<u8>,
    side: usize,
    /// `WAYS` as distances between cells.
    moves: Vec<[i32; 16]>,
    /// The path to the current cell, without it, and its dead ends.
    path: Vec<u32>,
    dead_ends: Vec<u32>,
}
impl Carver {
    fn prepare(&mut self, side: usize) {
        let row = side + 2;
        if self.side != side || self.untouched.is_empty() {
            self.side = side;
            self.untouched.clear();
            self.untouched.resize(row * row, 0);
            for y in 1..=side {
                for x in 1..=side {
                    self.untouched[y * row + x] = u8::from(y < side)
                        | u8::from(x < side) << 1
                        | u8::from(y > 1) << 2
                        | u8::from(x > 1) << 3;
                }
            }
            self.path.resize(side * side + 1, 0);
            let steps = [row as i32, 1, -(row as i32), -1];
            self.moves.clear();
            self.moves
                .extend(WAYS.map(|ways| ways.map(|way| steps[usize::from(way)])));
        }
        self.free.clone_from(&self.untouched);
        self.bordered.clear();
        self.bordered.resize(row * row, ALL);
        self.dead_ends.clear();
    }
    /// Carves a maze by depth-first search and picks the treasure's cell.
    ///
    /// At each step the original sorts the four directions by a draw each (a
    /// stable sort) and goes to the first free neighbor in that order.
    pub fn carve(&mut self, random: &mut RandomStream, size: i32) -> Result<usize> {
        let start = random.below(size * size).map_err(stream_error)? as usize;
        let side = size as usize;
        let row = side + 2;
        self.prepare(side);
        let (free, bordered, path) = (
            &mut self.free[..],
            &mut self.bordered[..],
            &mut self.path[..],
        );
        let moves: &[[i32; 16]; 64] = self.moves[..].try_into().expect("moves");
        // No neighbor of a cell can go there any more.
        let take = |free: &mut [u8], at: usize| {
            free[at + row] &= !(1 << 2);
            free[at + 1] &= !(1 << 3);
            free[at - row] &= !(1 << 0);
            free[at - 1] &= !(1 << 1);
            free[at]
        };
        let mut at = (start / side + 1) * row + start % side + 1;
        let mut depth = 0;
        let mut near = take(free, at);
        'carving: loop {
            while near != 0 {
                let ranks = ranks(random.next_i32_x4().map_err(stream_error)?);
                let ways = usize::from(near) % 16;
                let way = WAYS[ranks % 64][ways];
                path[depth] = at as u32;
                depth += 1;
                bordered[at] &= !(1 << way);
                at = at.wrapping_add_signed(moves[ranks % 64][ways] as isize);
                bordered[at] = ALL & !(1 << (way ^ 2));
                near = take(free, at);
            }
            self.dead_ends.push(at as u32);
            // Every cell on the way back without a free neighbor draws too.
            let mut dead = 1;
            loop {
                if depth == 0 {
                    random.skip_draws(4 * dead).map_err(stream_error)?;
                    break 'carving;
                }
                depth -= 1;
                at = path[depth] as usize;
                near = free[at];
                if near != 0 {
                    break;
                }
                dead += 1;
            }
            random.skip_draws(4 * dead).map_err(stream_error)?;
        }
        self.walls.clear();
        for y in 1..=side {
            let line = &self.bordered[y * row + 1..][..side];
            self.walls.extend_from_slice(line);
        }
        let index = random
            .below(self.dead_ends.len() as i32 - 1)
            .map_err(stream_error)?;
        let end = self.dead_ends[index as usize] as usize;
        Ok((end / row - 1) * side + end % row - 1)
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
            let way = (free != 0).then(|| usize::from(WAYS[ranks(draws)][free]));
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
            for size in [1, 2, 3, 7, 32, 2, 5, 32, 16] {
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
