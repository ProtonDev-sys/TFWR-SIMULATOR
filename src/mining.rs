//! Stateful Mining controllers, independent of rendering and script execution.
use crate::{
    farm::{Error, Result},
    name::Name,
    streams::RandomStream,
    underground::{Ground, Point, Terrain, Variant},
    world::{Position, Size},
};
use std::collections::{BTreeMap, BTreeSet};
mod actions;
mod sweeper;
mod terrain;
pub use actions::Action;
mod jump;
mod plants;
mod treasure;

/// Stack-backed FIFO queue for mining flood-fills and cave-in propagation.
/// Avoids heap allocation when the queue stays at or below 64 items.
pub(crate) struct Queue<T> {
    buf: [T; 64],
    len: usize,
    head: usize,
    overflow: Option<Vec<T>>,
}
impl<T: Copy + Default> Queue<T> {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [T::default(); 64],
            len: 0,
            head: 0,
            overflow: None,
        }
    }
    #[inline]
    pub(crate) fn push(&mut self, item: T) {
        if let Some(vec) = &mut self.overflow {
            vec.push(item);
        } else if self.len < self.buf.len() {
            self.buf[self.len] = item;
            self.len += 1;
        } else {
            self.spill(item);
        }
    }
    #[cold]
    fn spill(&mut self, item: T) {
        let mut vec = Vec::with_capacity(128);
        vec.extend_from_slice(&self.buf[self.head..]);
        vec.push(item);
        self.head = 0;
        self.overflow = Some(vec);
    }
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<T> {
        let items = match &self.overflow {
            Some(vec) => vec,
            None => &self.buf[..self.len],
        };
        let item = *items.get(self.head)?;
        self.head += 1;
        Some(item)
    }
}

/// Where cave-ins may start around a column that was dug, in the game's order:
/// the four neighbors, the diagonal ones, and most of what is two steps away.
const STARTS: [(i32, i32); 22] = [
    (0, 1),
    (1, 0),
    (0, -1),
    (-1, 0),
    (1, 1),
    (1, -1),
    (-1, -1),
    (-1, 1),
    (-1, -2),
    (0, -2),
    (1, -2),
    (2, -2),
    (2, -1),
    (2, 0),
    (2, 1),
    (1, 2),
    (0, 2),
    (-1, 2),
    (-2, 2),
    (-2, 1),
    (-2, 0),
    (-2, -1),
];
/// The bit of each column of the square around one in the order of `STARTS`,
/// and the columns that have one.
const PLACES: [u32; 25] = {
    let mut places = [0; 25];
    let mut bit = 0;
    while bit < STARTS.len() {
        let (x, y) = STARTS[bit];
        places[((y + 2) * 5 + x + 2) as usize] = 1 << bit;
        bit += 1;
    }
    places
};
const STARTING: u32 = {
    let mut columns = 0;
    let mut column = 0;
    while column < PLACES.len() {
        if PLACES[column] != 0 {
            columns |= 1 << column;
        }
        column += 1;
    }
    columns
};

/// The depth of every column, with a border around the farm: what is up to
/// two steps away can be read without looking for the edge.
#[derive(Clone, Debug, Default)]
pub(crate) struct Relief {
    row: i32,
    depths: Vec<i32>,
    /// Not zero where a column may cave in. The others are known to stand:
    /// no column beside them is deeper than they are, or than `firm` says.
    /// There are some more at the end, so that eight can always be read.
    loose: Vec<u8>,
    /// Beside what depth a column's blocks were found to stand. They stand
    /// beside any lesser depth too. What is outside the farm always stands.
    firm: Vec<i32>,
}
impl Relief {
    /// The depth of columns outside the farm.
    const OUTSIDE: i32 = i32::MIN;
    pub(crate) fn new(size: Size, depths: impl Iterator<Item = (Position, i32)>) -> Self {
        let row = size.width + 4;
        let cells = (row * (size.height + 4)) as usize;
        let mut relief = Self {
            row,
            depths: vec![Self::OUTSIDE; cells],
            loose: vec![0; cells + 8],
            firm: vec![i32::MAX; cells],
        };
        for (position, depth) in depths {
            relief.set(position, depth);
        }
        relief.disturb_all();
        relief
    }
    #[inline]
    fn index(&self, p: Position) -> i32 {
        (p.y + 2) * self.row + p.x + 2
    }
    fn position(&self, index: i32) -> Position {
        Position::new(index % self.row - 2, index / self.row - 2)
    }
    #[inline]
    pub(crate) fn set(&mut self, p: Position, depth: i32) {
        let index = self.index(p) as usize;
        // What is left of a column that was dug stands if it did before.
        self.loose[index] |= u8::from(depth < self.depths[index]);
        self.depths[index] = depth;
        let row = self.row as usize;
        for start in [index - row - 1, index - 1, index + row - 1] {
            let depths: &[i32; 3] = self.depths[start..].first_chunk().expect("3 columns");
            let firm: &[i32; 3] = self.firm[start..].first_chunk().expect("3 columns");
            let loose: &mut [u8; 3] = self.loose[start..].first_chunk_mut().expect("3 columns");
            for x in 0..3 {
                loose[x] |= u8::from(depth > depths[x].max(firm[x]));
            }
        }
    }
    /// Blocks of a column are not what they were.
    fn disturb(&mut self, p: Position) {
        let index = self.index(p) as usize;
        self.loose[index] = 1;
        self.firm[index] = i32::MIN;
    }
    fn disturb_all(&mut self) {
        let columns = self.firm.iter_mut().zip(&mut self.loose);
        for ((firm, loose), depth) in columns.zip(&self.depths) {
            if *depth != Self::OUTSIDE {
                (*firm, *loose) = (i32::MIN, 1);
            }
        }
    }
    #[inline]
    fn at(&self, index: i32) -> i32 {
        self.depths[index as usize]
    }
    /// The depth of the deepest column beside one on the farm, or 0.
    #[inline]
    fn deepest_beside(&self, index: i32, eight: bool) -> i32 {
        let line = |up: i32| -> &[i32; 3] {
            let start = (index + up * self.row - 1) as usize;
            self.depths[start..].first_chunk().expect("3 columns")
        };
        let (below, own, above) = (line(-1), line(0), line(1));
        let mut most = below[1].max(above[1]).max(own[0]).max(own[2]).max(0);
        if eight {
            most = most.max(below[0]).max(below[2]).max(above[0]).max(above[2]);
        }
        most
    }
    /// Whether a column that is `deepest_beside` this is known to stand.
    #[inline]
    fn stands_beside(&self, index: i32, deepest: i32) -> bool {
        deepest <= self.depths[index as usize].max(self.firm[index as usize])
    }
    /// Which columns around one on the farm may cave in, a bit for each in the
    /// order of `STARTS`.
    #[inline]
    fn loose_around(&self, index: i32) -> u32 {
        // Moves the lowest bits of five bytes together, 32 bits up.
        const TOGETHER: u64 = 1 << 32 | 1 << 25 | 1 << 18 | 1 << 11 | 1 << 4;
        let line = |up: i32| {
            let start = (index + (up - 2) * self.row - 2) as usize;
            let bytes: &[u8; 8] = self.loose[start..].first_chunk().expect("8 columns");
            let five = u64::from_le_bytes(*bytes) & 0x01_0101_0101;
            ((five.wrapping_mul(TOGETHER) >> 32) as u32 & 0b11111) << (5 * up)
        };
        let square = line(0) | line(1) | line(2) | line(3) | line(4);
        let mut columns = square & STARTING;
        let mut starts = 0;
        while columns != 0 {
            starts |= PLACES[columns.trailing_zeros() as usize];
            columns &= columns - 1;
        }
        starts
    }
    /// The column of a bit of `loose_around`.
    #[inline]
    fn start(&self, index: i32, bit: u32) -> i32 {
        let (x, y) = STARTS[bit as usize];
        index + y * self.row + x
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    CheckMines,
    CheckMaps,
    Explode { position: Point, force: f32 },
}
#[derive(Clone, Debug)]
pub struct MushroomStratum {
    pub min_depth: i32,
    pub max_depth: i32,
    pub index: u8,
    pub total: i32,
    pub matched: i32,
}
#[derive(Clone, Debug, Default)]
pub struct Mushrooms {
    pub strata: BTreeMap<u8, MushroomStratum>,
    pub next_index: u8,
    order: Vec<Option<u8>>,
    free: Vec<usize>,
}
impl Mushrooms {
    pub fn keys(&self) -> impl Iterator<Item = u8> + '_ {
        self.order.iter().flatten().copied()
    }
    fn remove(&mut self, key: u8) {
        if self.strata.remove(&key).is_some() {
            let slot = self.order.iter().position(|k| *k == Some(key)).unwrap();
            self.order[slot] = None;
            self.free.push(slot);
        }
    }
    pub fn register(&mut self, min_depth: i32, max_depth: i32) -> u8 {
        let index = self.next_index;
        self.next_index = (index + 1) % 10;
        if !self.strata.contains_key(&index) {
            if let Some(slot) = self.free.pop() {
                self.order[slot] = Some(index);
            } else {
                self.order.push(Some(index));
            }
        }
        self.strata.insert(
            index,
            MushroomStratum {
                min_depth,
                max_depth,
                index,
                total: -1,
                matched: 0,
            },
        );
        index
    }
    pub fn clear(&mut self) {
        self.strata.clear();
        self.order.clear();
        self.free.clear();
    }
    pub fn chunks_changed(&mut self, terrain: &Terrain, start: i32, end: i32) {
        for key in 0..10 {
            if self
                .strata
                .get(&key)
                .is_some_and(|s| s.max_depth <= start || end < s.min_depth)
            {
                self.remove(key);
            }
        }
        for stratum in self.strata.values_mut() {
            if stratum.total >= 0 {
                continue;
            }
            stratum.total = 0;
            for z in stratum.min_depth..stratum.max_depth {
                for y in 0..terrain.size.height {
                    for x in 0..terrain.size.width {
                        if matches!(
                            terrain.at(Point::new(x, y, z)).variant,
                            Variant::Mushroom { .. }
                        ) || terrain.at(Point::new(x, y, z)).is(Name::MUSHROOM)
                        {
                            stratum.total += 1;
                        }
                    }
                }
            }
        }
    }
    pub fn matching(&mut self, upper: &Ground, lower: &Ground) -> bool {
        if !upper.is(Name::MUSHROOM) || !lower.is(Name::MUSHROOM) {
            return false;
        }
        let (
            Variant::Mushroom {
                stratum: a,
                kind: x,
            },
            Variant::Mushroom {
                stratum: b,
                kind: y,
            },
        ) = (upper.variant, lower.variant)
        else {
            return false;
        };
        if x != y {
            return false;
        }
        if a == b
            && let Some(stratum) = self.strata.get_mut(&a)
        {
            stratum.matched += 2;
        }
        true
    }
}

#[derive(Clone, Debug)]
pub struct Pyramid {
    pub corner: Point,
    pub base_width: i32,
    pub height: i32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyramidType {
    Sand,
    Color,
}
impl Pyramid {
    pub fn new(base_width: i32, corner: Point) -> Self {
        Self {
            corner,
            base_width,
            height: base_width / 2 + 1,
        }
    }
    pub fn column_height(&self, x: i32, y: i32) -> i32 {
        pyramid_height(x - self.corner.x, y - self.corner.y, self.base_width)
    }
    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.corner.x
            && p.y >= self.corner.y
            && p.x < self.corner.x + self.base_width
            && p.y < self.corner.y + self.base_width
            && p.z <= self.corner.z
            && p.z > self.corner.z - self.column_height(p.x, p.y)
    }
    pub fn completion(&self, terrain: &Terrain) -> Option<PyramidType> {
        let mut kind = None;
        for y in 0..self.base_width {
            for x in 0..self.base_width {
                let top = self.corner.z - pyramid_height(x, y, self.base_width);
                for z in (top + 1..=self.corner.z).rev() {
                    let ground =
                        terrain.existing(Point::new(self.corner.x + x, self.corner.y + y, z))?;
                    let current = match ground.name {
                        Name::SAND => PyramidType::Sand,
                        Name::BLOCK_RED | Name::BLOCK_GREEN | Name::BLOCK_BLUE => {
                            PyramidType::Color
                        }
                        _ => return None,
                    };
                    if kind.is_some_and(|a| a != current) {
                        return None;
                    }
                    kind = Some(current);
                }
                if terrain
                    .existing(Point::new(self.corner.x + x, self.corner.y + y, top))
                    .is_some()
                {
                    return None;
                }
            }
        }
        kind
    }
}
pub fn pyramid_height(x: i32, y: i32, size: i32) -> i32 {
    1 + x.min(y).min(size - 1 - x).min(size - 1 - y)
}

#[derive(Clone, Debug)]
pub struct SweeperStratum {
    pub neighbors: Vec<i32>,
    /// The columns with a mine, in order.
    mines: Vec<usize>,
    pub mine_count: i32,
    pub revealed_duds: i32,
}
#[derive(Clone, Debug, Default)]
pub struct Sweeper {
    pub strata: BTreeMap<i32, SweeperStratum>,
    order: Vec<Option<i32>>,
    free: Vec<usize>,
}
impl Sweeper {
    pub fn keys(&self) -> impl Iterator<Item = i32> + '_ {
        self.order.iter().flatten().copied()
    }
    pub fn insert(&mut self, key: i32, value: SweeperStratum) {
        if !self.strata.contains_key(&key) {
            if let Some(slot) = self.free.pop() {
                self.order[slot] = Some(key);
            } else {
                self.order.push(Some(key));
            }
        }
        self.strata.insert(key, value);
    }
    pub fn remove(&mut self, key: i32) {
        if self.strata.remove(&key).is_some() {
            let slot = self.order.iter().position(|k| *k == Some(key)).unwrap();
            self.order[slot] = None;
            self.free.push(slot);
        }
    }
    pub fn clear(&mut self) {
        self.strata.clear();
        self.order.clear();
        self.free.clear();
    }
    /// Native Single arguments use Mono's widened expression intermediates.
    pub fn mine_ratio(depth: i32, farm_resources: bool) -> f32 {
        let low = 0.1_f32 as f64;
        let high = 0.17_f32 as f64;
        if farm_resources {
            return ((low + high) / 2.0) as f32;
        }
        let t = (((depth as f32 as f64) - 20.0) / 580.0).clamp(0.0, 1.0) as f32;
        (low + (high - low) * (t as f64)) as f32
    }
    pub fn generate(
        &mut self,
        terrain: &mut Terrain,
        random: &mut RandomStream,
        position: Point,
        farm_resources: bool,
    ) -> Result<()> {
        let size = terrain.size;
        let ratio = Self::mine_ratio(position.z, farm_resources);
        let count = ((size.width * size.height) as f64 * ratio as f64)
            .round_ties_even()
            .max(1.0) as i32;
        let mut mines = BTreeSet::new();
        for _ in 0..count {
            for _ in 0..100 {
                let p = Position::new(
                    random
                        .between(0, size.width)
                        .map_err(|_| Error("ArgumentOutOfRangeException".into()))?,
                    random
                        .between(0, size.height)
                        .map_err(|_| Error("ArgumentOutOfRangeException".into()))?,
                );
                if ((position.x - p.x).abs() > 1 || (position.y - p.y).abs() > 1) && mines.insert(p)
                {
                    break;
                }
            }
        }
        terrain.settled.fill(None);
        terrain.varied = true;
        let mut neighbors = vec![0; size.width as usize * size.height as usize];
        for x in 0..size.width {
            for y in 0..size.height {
                let p = Position::new(x, y);
                let mine = mines.contains(&p);
                let ground = terrain.at_mut_existing(Point::new(x, y, position.z));
                ground.name = Name::DYNAMITE;
                ground.set_variant(if mine {
                    Variant::Original
                } else {
                    Variant::DynamiteDud
                });
                if mine {
                    neighbors[size.index(p)] = -1;
                    for neighbor in neighbors8(p).filter(|p| size.contains(*p)) {
                        let entry = &mut neighbors[size.index(neighbor)];
                        if *entry >= 0 {
                            *entry += 1;
                        }
                    }
                }
            }
        }
        let columns = neighbors.iter().enumerate();
        let mines = columns.filter_map(|(column, count)| (*count < 0).then_some(column));
        self.insert(
            position.z,
            SweeperStratum {
                mines: mines.collect(),
                neighbors,
                mine_count: count,
                revealed_duds: 0,
            },
        );
        Ok(())
    }
    pub fn measure(&self, p: Point, size: Size) -> Option<i32> {
        self.strata
            .get(&(p.z - 1))
            .map(|s| s.neighbors[size.index(p.column())])
    }
    pub fn chunks_changed(&mut self, start: i32, end: i32) {
        for z in self.keys().collect::<Vec<_>>() {
            if z < start || z > end {
                self.remove(z);
            }
        }
    }
}
pub fn is_mine(ground: &Ground) -> bool {
    ground.is(Name::DYNAMITE) && ground.variant != Variant::DynamiteDud
}
pub const NEIGHBORS4: [Point; 4] = [
    Point::new(0, 1, 0),
    Point::new(1, 0, 0),
    Point::new(0, -1, 0),
    Point::new(-1, 0, 0),
];
pub fn neighbors4(p: Position) -> impl Iterator<Item = Position> {
    NEIGHBORS4
        .into_iter()
        .map(move |d| Position::new(p.x + d.x, p.y + d.y))
}
pub fn neighbors8(p: Position) -> impl Iterator<Item = Position> {
    [
        Point::new(0, 1, 0),
        Point::new(1, 1, 0),
        Point::new(1, 0, 0),
        Point::new(1, -1, 0),
        Point::new(0, -1, 0),
        Point::new(-1, -1, 0),
        Point::new(-1, 0, 0),
        Point::new(-1, 1, 0),
    ]
    .into_iter()
    .map(move |d| Position::new(p.x + d.x, p.y + d.y))
}
pub fn diagonals(p: Position) -> impl Iterator<Item = Position> {
    [
        Position::new(p.x + 1, p.y + 1),
        Position::new(p.x + 1, p.y - 1),
        Position::new(p.x - 1, p.y - 1),
        Position::new(p.x - 1, p.y + 1),
    ]
    .into_iter()
}

#[derive(Clone, Debug)]
pub struct TreasurePath {
    pub positions: Vec<Point>,
    pub drone: Option<usize>,
    pub furthest: usize,
    pub minimum: usize,
    pub visited: BTreeSet<Point>,
    pub visited_multiple: bool,
    pub start_depth: i32,
    pub end_depth: i32,
}
#[derive(Clone, Debug)]
pub struct TreasureMaps {
    pub paths: Vec<TreasurePath>,
    pub current_path_depth: i32,
}
impl Default for TreasureMaps {
    fn default() -> Self {
        Self {
            paths: vec![],
            current_path_depth: 4,
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct Controllers {
    pub mushrooms: Mushrooms,
    pub pyramids: Vec<Pyramid>,
    pub sweeper: Sweeper,
    pub maps: TreasureMaps,
    blast: sweeper::Blast,
}
impl Controllers {
    pub fn clear(&mut self, treasure_level: i32) {
        self.mushrooms.clear();
        self.pyramids.clear();
        self.sweeper.clear();
        self.maps.paths.clear();
        self.maps.current_path_depth = 4 + treasure_level;
    }
    pub fn clear_old_pyramids(&mut self, minimum_depth: i32) {
        self.pyramids.retain(|p| p.corner.z + 1 >= minimum_depth);
    }
}

impl crate::surface::World {
    pub fn apply_mining_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::CheckMines => self.check_mining_mines(),
            Event::CheckMaps => self.check_mining_maps(),
            Event::Explode { position, force } => {
                self.explode_mining(position, force, 0.2_f32, false)
            }
        }
    }
}

#[cfg(test)]
mod relief_tests {
    use super::{Position, Relief, STARTS, Size};

    #[test]
    fn columns_that_may_cave_in_are_loose() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut draw = |limit: i32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as i32
        };
        let mut unknown = 0;
        for (width, height) in [(1, 3), (3, 3), (7, 5), (12, 12)] {
            let size = Size { width, height };
            let columns = || (0..(width * height) as usize).map(move |index| size.position(index));
            let mut relief = Relief::new(size, columns().map(|p| (p, 0)));
            for _ in 0..4000 {
                let p = Position::new(draw(width), draw(height));
                let index = relief.index(p);
                match draw(4) {
                    0 | 1 => relief.set(p, relief.at(index) + draw(4)),
                    2 => {
                        relief.disturb(p);
                        relief.set(p, relief.at(index) - 1);
                    }
                    _ => {
                        // Found to stand, as it is now.
                        let deepest = relief.deepest_beside(index, true);
                        if !relief.stands_beside(index, deepest) {
                            assert_ne!(relief.loose[index as usize], 0);
                            relief.firm[index as usize] = deepest;
                        }
                        relief.loose[index as usize] = 0;
                    }
                }
                for p in columns() {
                    let index = relief.index(p);
                    let deepest = relief.deepest_beside(index, true);
                    let known = relief.stands_beside(index, deepest);
                    unknown += u32::from(!known);
                    assert!(known || relief.loose[index as usize] != 0);
                    let loose = (0..STARTS.len() as u32)
                        .filter(|bit| relief.loose[relief.start(index, *bit) as usize] != 0)
                        .fold(0, |all, bit| all | 1 << bit);
                    assert_eq!(relief.loose_around(index), loose);
                }
            }
        }
        assert!(unknown > 1000);
    }
}
