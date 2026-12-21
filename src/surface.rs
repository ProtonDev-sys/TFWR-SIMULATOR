//! Base simulation state and actions. Unsupported class/controllers fail closed;
//! no managed game implementation is called by this module.
use crate::{
    assets::{Catalogue, EntityClass, EntityDef},
    crops::{Growth, planting_multiplier, yield_factor},
    drone::Drone,
    farm::{Error, Math, Result, Unlocks},
    name::Name,
    numeric::{Duration, operation_duration},
    stock::Stock,
    streams::{self, WorldRandoms},
    world::{Clock, Direction, Next, Position, Size},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

mod field;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityId {
    pub slot: usize,
    pub generation: u64,
}
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Generic,
    Tree,
    Pumpkin {
        number: i32,
    },
    Sunflower {
        number: i32,
        boost: bool,
        pyramid_yield: Option<f64>,
        pyramid_size: i32,
    },
    Cactus {
        number: i32,
        popped: bool,
        planted: Duration,
    },
    DeadPumpkin,
    UndergroundTreasure {
        path_length: usize,
    },
    Dynamite,
    Rice,
    Bamboo {
        flowers: [i32; 3],
        next: usize,
        height: i32,
    },
    Hedge {
        walls: [bool; 4],
        corner: Position,
        size: i32,
    },
    Treasure {
        walls: [bool; 4],
        corner: Position,
        size: i32,
        factor: i32,
        next: Position,
        repositioning: bool,
    },
    Apple {
        next: Option<Position>,
    },
    Dinosaur {
        owner: usize,
        in_snake: bool,
        can_move_to: bool,
    },
}
#[derive(Clone, Debug)]
pub struct Entity {
    pub id: EntityId,
    pub def_id: u16,
    pub position: Position,
    pub depth: i32,
    pub orientation: Direction,
    pub growth: Option<Growth>,
    pub companion: Option<(u16, Position)>,
    pub kind: Kind,
    pub removed: bool,
    pub(crate) pending_timers: u32,
}
#[derive(Clone, Debug)]
struct EntitySlot {
    generation: u64,
    value: Option<Entity>,
}
#[derive(Clone, Debug)]
pub struct Cell {
    pub position: Position,
    pub depth: i32,
    pub ground: Name,
    pub hardness: i32,
    pub water: f64,
    pub cactus_number: i32,
    pub entity: Option<EntityId>,
}
#[derive(Clone, Debug)]
pub enum Event {
    WaterDecay,
    ReceiveWater,
    ReceiveFertilizer,
    UsePower,
    Grow(EntityId),
    Reposition(EntityId),
    Mining(crate::mining::Event),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advance {
    Timer,
    Execute { budget: Duration },
    Idle,
    Paused,
}
#[derive(Clone, Debug)]
pub enum Value {
    None,
    Bool(bool),
    Number(f64),
    Entity(usize),
    Ground(Name, u32),
    Text(String),
    Direction(u8),
    Position(Position),
    Companion(usize, Position),
    Cost(Stock),
}
#[derive(Clone, Debug)]
pub struct Outcome {
    pub value: Value,
    pub operations: f64,
    pub clear_spawned: bool,
    pub charges_power: bool,
}
#[derive(Clone, Debug)]
pub enum Action {
    Harvest,
    CanHarvest,
    Plant(u16),
    Move(Direction),
    CanMove(Direction),
    Swap(Direction),
    Till,
    GetX,
    GetY,
    GetZ(Option<Direction>),
    GetWorldSize,
    GetEntity(Option<Direction>),
    GetGround(Option<Direction>),
    UseItem { item: usize, number: i32 },
    GetWater,
    NumItems(usize),
    EntityCost(u16),
    UnlockCost { name: String, level: i32 },
    Clear,
    Companion,
    Unlock(String),
    NumUnlocked(String),
    Measure(Option<Direction>),
    SetExecutionSpeed(f64),
    SetWorldSize(i32),
    GetTime,
    Hover(i32),
    GetHover,
    ChangeHat(Name),
    DoFlip,
    PetPiggy,
}
#[derive(Clone, Debug)]
pub struct Config {
    pub unlocks: Vec<String>,
    pub items: Vec<f64>,
    pub installed_dlcs: u32,
    pub reset_unlocks: bool,
    pub world_size: Option<Size>,
    pub starting_chunk: i32,
    pub single_drone: bool,
    pub planting_disabled: bool,
    pub action_ops: f64,
    pub operation_ops: f64,
    pub harvest_factor: i32,
    pub leaderboard_type: crate::assets::LeaderboardType,
    pub leaderboard_name: String,
    pub fully_generate_underground: bool,
    pub ground_feature_whitelist: Option<Vec<String>>,
    pub pretended_feature_chunks: Option<Vec<i32>>,
    pub pretended_chunk_depths: Option<Vec<i32>>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            unlocks: vec![],
            items: vec![],
            installed_dlcs: 0,
            reset_unlocks: false,
            world_size: None,
            starting_chunk: 0,
            single_drone: false,
            planting_disabled: false,
            action_ops: 200.0,
            operation_ops: 1.0,
            harvest_factor: 1,
            leaderboard_type: crate::assets::LeaderboardType::Simulation,
            leaderboard_name: String::new(),
            fully_generate_underground: true,
            ground_feature_whitelist: None,
            pretended_feature_chunks: None,
            pretended_chunk_depths: None,
        }
    }
}

/// How often a watering or fertilizer unlock at `level` delivers.
fn receive_interval(level: i32) -> Duration {
    Duration::from_seconds(20.0 / 1_i32.wrapping_shl(level as u32) as f64)
}

pub struct World {
    #[cfg(feature = "ordinary-farm")]
    pub(crate) controller_events: crate::live::events::ControllerEvents,
    #[cfg(feature = "ordinary-farm")]
    pub(crate) accepts_child_simulations: bool,
    #[cfg(feature = "ordinary-farm")]
    pub(crate) pending_simulation: Option<Box<crate::runtime::simulation::Call>>,
    pub catalogue: Arc<Catalogue>,
    pub math: Arc<dyn Math>,
    pub random: WorldRandoms,
    pub clock: Clock<Event>,
    pub stock: Stock,
    pub unlocks: Unlocks,
    pub size: Size,
    pub cells: Vec<Cell>,
    pub drones: Vec<Option<Drone>>,
    pub main_drone: usize,
    pub drone_generation: i32,
    pub used_power: f64,
    /// How often gaining the first Power cleared `used_power`.
    pub(crate) power_resets: u32,
    pub speed_factor: f64,
    pub op_duration: Duration,
    pub digging_speed: f64,
    pub had_incorrect_sunflower_harvest: bool,
    pub ground_seed: i32,
    pub hardness_seed: i32,
    pub bamboo_seed: i32,
    pub action_ops: f64,
    pub operation_ops: f64,
    pub harvest_factor: i32,
    pub single_drone: bool,
    pub planting_disabled: bool,
    pub leaderboard_type: crate::assets::LeaderboardType,
    pub leaderboard_name: String,
    pub underground: crate::underground::Terrain,
    pub mining: crate::mining::Controllers,
    size_limit: i32,
    world_override: Option<Size>,
    pub(crate) starting_chunk: i32,
    entities: Vec<EntitySlot>,
    free_entities: Vec<usize>,
    pumpkin_grid: PumpkinGrid,
    snakes: Vec<Option<Box<Snake>>>,
    retired: crate::fxhash::FxHashMap<EntityId, (Entity, usize)>,
    unbounded_goal: bool,
    non_zero_depth_cells: usize,
    wet_cells: usize,
    snake_occupied_count: usize,
    /// One bit per cell, set where an apple or a piece of a dinosaur stands.
    snake_cells: Vec<u64>,
    sunflower_petals: [u32; 32],
    sunflower_overflow: BTreeMap<i32, u32>,
    sunflower_count: usize,
    maze_treasure: Option<(Position, i32, Position)>,
    maze_scratch: MazeScratch,
    fields: field::Fields,
    pub(crate) ids: CachedIds,
    /// The ground maze cells and regrowth set most often.
    pub(crate) grassland: Option<Arc<crate::assets::GroundDef>>,
    /// The unlock id of each entity definition's yield upgrade, by entity id.
    yield_unlocks: Box<[Option<usize>]>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CachedIds {
    grass: u16,
    bush: u16,
    carrot: u16,
    tree: u16,
    hedge: u16,
    treasure: u16,
    dead_pumpkin: u16,
    apple: u16,
    dinosaur: u16,
    power_item: Option<usize>,
    water_item: Option<usize>,
    fertilizer_item: Option<usize>,
    weird_item: Option<usize>,
    cactus_item: Option<usize>,
    pub(crate) bone_item: Option<usize>,
    pub(crate) block_item: Option<usize>,
    pub(crate) dynamite_item: Option<usize>,
    pub(crate) do_caveins: Option<bool>,
    pub(crate) cave_in_eight: Option<bool>,
    pub(crate) allow_wrapping_dig: Option<bool>,
    polyculture_unlock: Option<usize>,
    watering_unlock: Option<usize>,
    fertilizer_unlock: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct MazeScratch {
    /// Bits 0..=3 of each cell: walls to the north, east, south and west.
    walls: Vec<u8>,
    /// The same with a border around the square, and all ones where the
    /// maze cannot go any more.
    bordered: Vec<u8>,
    taken: Vec<u32>,
    /// The path to the current cell, without it, and its dead ends.
    path: Vec<u32>,
    dead_ends: Vec<u32>,
}
impl MazeScratch {
    /// Where the search goes next. The original sorts the four directions by
    /// a draw each (a stable sort) and takes the first free neighbor in that
    /// order: the free one with the least draw, and the first of those.
    #[inline(always)]
    fn way(draws: [i32; 4], taken: [u32; 4]) -> Option<usize> {
        let key = |side: usize| (draws[side] as u32 | taken[side], side);
        let better = |a: (u32, usize), b: (u32, usize)| if b.0 < a.0 { b } else { a };
        let (least, side) = better(better(key(0), key(1)), better(key(2), key(3)));
        (least != u32::MAX).then_some(side)
    }
    /// Carves a maze by depth-first search and picks the treasure's cell.
    fn carve(&mut self, random: &mut streams::RandomStream, size: i32) -> Result<usize> {
        const ALL: u8 = 0b1111;
        let start = random.below(size * size).map_err(stream_error)? as usize;
        let side = size as usize;
        let row = side + 2;
        self.bordered.clear();
        self.bordered.resize(row * row, ALL);
        self.taken.clear();
        self.taken.resize(row * row, u32::MAX);
        for y in 1..=side {
            self.taken[y * row + 1..][..side].fill(0);
        }
        self.path.clear();
        self.path.resize(side * side + 1, 0);
        self.dead_ends.clear();
        let mut at = (start / side + 1) * row + start % side + 1;
        self.taken[at] = u32::MAX;
        let mut depth = 0;
        let mut dead = false;
        loop {
            let draws = random.next_i32_x4().map_err(stream_error)?;
            let near = &self.taken[at - row..][..2 * row + 1];
            let around = [near[2 * row], near[row + 1], near[0], near[row - 1]];
            if let Some(direction) = Self::way(draws, around) {
                let next = [at + row, at + 1, at - row, at - 1][direction];
                self.taken[next] = u32::MAX;
                self.bordered[at] &= !(1 << direction);
                self.bordered[next] = ALL & !(1 << (direction ^ 2));
                self.path[depth] = at as u32;
                depth += 1;
                at = next;
                dead = false;
            } else {
                if !dead {
                    self.dead_ends.push(at as u32);
                    dead = true;
                }
                if depth == 0 {
                    break;
                }
                depth -= 1;
                at = self.path[depth] as usize;
            }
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

#[derive(Clone, Debug, Default)]
struct PumpkinGrid {
    n: i32,
    ids: Vec<Option<EntityId>>,
    depth: Vec<Option<i32>>,
    sq: Vec<i32>,
    groups: Vec<Option<Rectangle>>,
    overflow_ids: BTreeMap<Position, EntityId>,
    overflow_groups: BTreeMap<EntityId, Rectangle>,
}

impl PumpkinGrid {
    fn reset(&mut self, n: i32) {
        self.n = n.max(0);
        let len = (self.n * self.n) as usize;
        self.ids.clear();
        self.ids.resize(len, None);
        self.depth.clear();
        self.depth.resize(len, None);
        self.sq.clear();
        self.sq.resize(len, 0);
        self.groups.clear();
        self.groups.resize(len, None);
        self.overflow_ids.clear();
        self.overflow_groups.clear();
    }
    #[inline]
    fn in_bounds(&self, p: Position) -> bool {
        p.x >= 0 && p.y >= 0 && p.x < self.n && p.y < self.n
    }
    #[inline]
    fn index(&self, x: i32, y: i32) -> usize {
        (x + self.n * y) as usize
    }
    #[inline]
    fn get_id(&self, p: Position) -> Option<EntityId> {
        if self.in_bounds(p) {
            self.ids[self.index(p.x, p.y)]
        } else {
            self.overflow_ids.get(&p).copied()
        }
    }
    #[inline]
    fn get_group(&self, p: Position, id: EntityId) -> Option<Rectangle> {
        if self.in_bounds(p) {
            let idx = self.index(p.x, p.y);
            if self.ids[idx] == Some(id) {
                return self.groups[idx];
            }
        }
        self.overflow_groups.get(&id).copied()
    }
    #[inline]
    fn set_group(&mut self, p: Position, id: EntityId, rect: Rectangle) {
        if self.in_bounds(p) {
            let idx = self.index(p.x, p.y);
            if self.ids[idx] == Some(id) {
                self.groups[idx] = Some(rect);
                return;
            }
        }
        self.overflow_groups.insert(id, rect);
    }
    #[inline]
    fn cell_sq(&self, x: i32, y: i32) -> i32 {
        let n = self.n;
        let idx = (x + n * y) as usize;
        let Some(own) = self.depth[idx] else {
            return 0;
        };
        if x + 1 < n && y + 1 < n {
            let row = n as usize;
            let same = |other: usize| {
                if self.depth[other] == Some(own) {
                    self.sq[other]
                } else {
                    0
                }
            };
            1 + same(idx + 1).min(same(idx + row)).min(same(idx + row + 1))
        } else {
            1
        }
    }
    /// Insert a pumpkin at `p` and incrementally update `sq`. Returns the
    /// largest side of any same-depth square containing `p`.
    fn insert(&mut self, p: Position, id: EntityId, depth: i32) -> i32 {
        if !self.in_bounds(p) {
            self.overflow_ids.insert(p, id);
            return 1;
        }
        let idx = self.index(p.x, p.y);
        self.ids[idx] = Some(id);
        self.depth[idx] = Some(depth);
        let sq_here = self.cell_sq(p.x, p.y);
        self.sq[idx] = sq_here;
        let mut max_containing = sq_here;
        let mut prev_min_x = p.x;
        let mut prev_max_x = p.x;
        // Row p.y to the left of p.x.
        let mut right_changed = true;
        for x in (0..p.x).rev() {
            if !right_changed {
                break;
            }
            let i = self.index(x, p.y);
            let new_sq = self.cell_sq(x, p.y);
            if new_sq != self.sq[i] {
                self.sq[i] = new_sq;
                prev_min_x = x;
                if x + new_sq > p.x {
                    max_containing = max_containing.max(new_sq);
                }
            } else {
                right_changed = false;
            }
        }
        // Rows above p.y (smaller y).
        for y in (0..p.y).rev() {
            let mut cur_min_x = i32::MAX;
            let mut cur_max_x = i32::MIN;
            let mut right_changed = false;
            for x in (0..=prev_max_x).rev() {
                if x + 1 < prev_min_x && !right_changed {
                    break;
                }
                let i = self.index(x, y);
                let new_sq = self.cell_sq(x, y);
                if new_sq != self.sq[i] {
                    self.sq[i] = new_sq;
                    cur_min_x = cur_min_x.min(x);
                    cur_max_x = cur_max_x.max(x);
                    right_changed = true;
                    if x + new_sq > p.x && y + new_sq > p.y {
                        max_containing = max_containing.max(new_sq);
                    }
                } else {
                    right_changed = false;
                }
            }
            if cur_max_x < cur_min_x {
                break;
            }
            prev_min_x = cur_min_x;
            prev_max_x = cur_max_x;
        }
        max_containing
    }
    fn remove_rect(&mut self, rect: Rectangle) {
        let mut any_in = false;
        for p in rect.positions() {
            if self.in_bounds(p) {
                let idx = self.index(p.x, p.y);
                if let Some(member) = self.ids[idx].take() {
                    self.overflow_groups.remove(&member);
                }
                self.groups[idx] = None;
                self.depth[idx] = None;
                self.sq[idx] = 0;
                any_in = true;
            } else if let Some(member) = self.overflow_ids.remove(&p) {
                self.overflow_groups.remove(&member);
            }
        }
        if !any_in || self.n <= 0 {
            return;
        }
        let x0 = rect.minimum.x.max(0);
        let x1 = (rect.minimum.x + rect.size).min(self.n - 1);
        let y0 = rect.minimum.y.max(0);
        let y1 = (rect.minimum.y + rect.size).min(self.n - 1);
        if x0 > x1 || y0 > y1 {
            return;
        }
        let mut prev_min_x = i32::MAX;
        let mut prev_max_x = i32::MIN;
        for y in (0..=y1).rev() {
            let in_rect_y = y >= y0;
            let start_x = if in_rect_y {
                prev_max_x.max(x1)
            } else {
                prev_max_x
            };
            let min_active = if in_rect_y {
                prev_min_x.min(x0)
            } else {
                prev_min_x
            };
            if start_x < 0 {
                break;
            }
            let mut cur_min_x = i32::MAX;
            let mut cur_max_x = i32::MIN;
            let mut right_changed = false;
            for x in (0..=start_x).rev() {
                if in_rect_y && x >= x0 && x <= x1 {
                    cur_min_x = cur_min_x.min(x);
                    cur_max_x = cur_max_x.max(x);
                    right_changed = true;
                    continue;
                }
                if x + 1 < min_active && !right_changed {
                    break;
                }
                let i = self.index(x, y);
                let new_sq = self.cell_sq(x, y);
                if new_sq != self.sq[i] {
                    self.sq[i] = new_sq;
                    cur_min_x = cur_min_x.min(x);
                    cur_max_x = cur_max_x.max(x);
                    right_changed = true;
                } else {
                    right_changed = false;
                }
            }
            if cur_max_x < cur_min_x {
                break;
            }
            prev_min_x = cur_min_x;
            prev_max_x = cur_max_x;
        }
    }
    /// Perimeter-only overlap test: an existing axis-aligned square `old`
    /// overlaps `rect` without being contained in `rect` iff at least one
    /// boundary cell of `rect` belongs to such an `old`.
    #[inline]
    fn overlaps(&self, rect: Rectangle) -> bool {
        let x0 = rect.minimum.x;
        let y0 = rect.minimum.y;
        let x1 = x0 + rect.size;
        let y1 = y0 + rect.size;
        let check = |x: i32, y: i32| {
            let old = if x >= 0 && y >= 0 && x < self.n && y < self.n {
                self.groups[(x + self.n * y) as usize]
            } else {
                self.overflow_ids
                    .get(&Position::new(x, y))
                    .and_then(|id| self.overflow_groups.get(id).copied())
            };
            old.is_some_and(|old| {
                old.minimum.x < x0
                    || old.minimum.y < y0
                    || old.minimum.x + old.size > x1
                    || old.minimum.y + old.size > y1
            })
        };
        for x in x0..=x1 {
            if check(x, y0) {
                return true;
            }
        }
        if y1 > y0 {
            for x in x0..=x1 {
                if check(x, y1) {
                    return true;
                }
            }
            for y in (y0 + 1)..y1 {
                if check(x0, y) || (x1 > x0 && check(x1, y)) {
                    return true;
                }
            }
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rectangle {
    pub minimum: Position,
    pub size: i32,
}
#[derive(Clone, Debug)]
struct AppleTarget {
    id: EntityId,
    position: Position,
    next: Position,
}
#[derive(Clone, Debug)]
struct Snake {
    #[cfg(feature = "ordinary-farm")]
    equipped_at: Duration,
    tail: VecDeque<EntityId>,
    target: Option<AppleTarget>,
    free_cells: FreeCells,
    surface: Vec<Position>,
    surface_size: Size,
    scratch: SnakeScratch,
    depth: i32,
    operations: i32,
}
/// The cells an apple can be moved to, in the order the game's search from the
/// dinosaur's head finds them.
#[derive(Clone, Debug, Default)]
struct FreeCells {
    /// The cells, when the search had to be made in full.
    listed: Vec<Position>,
    /// Otherwise the whole farm is one level, and the search is repeated only
    /// up to the cell that was drawn.
    level: Option<LevelSearch>,
    walk: Vec<u16>,
    seen: Vec<bool>,
}
#[derive(Clone, Copy, Debug)]
struct LevelSearch {
    origin: Position,
    size: Size,
    count: usize,
    /// `World::snake_cells` when the search was made.
    occupied: [u64; LevelSearch::WORDS],
}
impl LevelSearch {
    const WORDS: usize = 16;
}
impl FreeCells {
    fn len(&self) -> usize {
        self.level
            .as_ref()
            .map_or(self.listed.len(), |level| level.count)
    }
    fn get(&mut self, index: usize) -> Position {
        let Some(level) = &self.level else {
            return self.listed[index];
        };
        // The grid with a border that counts as already seen.
        let width = level.size.width as usize;
        let row = width + 2;
        let cells = row * (level.size.height as usize + 2);
        self.seen.clear();
        self.seen.resize(cells, false);
        self.seen[..row].fill(true);
        self.seen[cells - row..].fill(true);
        for edge in (row..cells - row).step_by(row) {
            self.seen[edge] = true;
            self.seen[edge + row - 1] = true;
        }
        let bordered =
            |position: Position| row * (position.y as usize + 1) + position.x as usize + 1;
        let mut remaining = index;
        let mut at = bordered(level.origin);
        self.seen[at] = true;
        self.walk.clear();
        loop {
            // The game puts north, east, south and west on its stack, so west
            // comes off first. Cells already seen would be dropped then.
            let mut next = 0;
            for neighbour in [at + row, at + 1, at - row, at - 1] {
                if !self.seen[neighbour] {
                    if next != 0 {
                        self.walk.push(next as u16);
                    }
                    next = neighbour;
                }
            }
            while next == 0 || self.seen[next] {
                next = self.walk.pop().expect("the drawn cell is on the farm") as usize;
            }
            at = next;
            self.seen[at] = true;
            let (x, y) = (at % row - 1, at / row - 1);
            let cell = y * width + x;
            if level.occupied[cell / 64] & (1 << (cell % 64)) == 0 {
                if remaining == 0 {
                    return Position::new(x as i32, y as i32);
                }
                remaining -= 1;
            }
        }
    }
}
#[derive(Clone, Debug, Default)]
struct SnakeScratch {
    visited: Vec<bool>,
    stack: Vec<Position>,
    surface: Vec<Position>,
}
impl Rectangle {
    fn positions(self) -> impl Iterator<Item = Position> {
        (self.minimum.x..=self.minimum.x + self.size).flat_map(move |x| {
            (self.minimum.y..=self.minimum.y + self.size).map(move |y| Position::new(x, y))
        })
    }
}

/// For each cell of an n-by-n board (row-major, `x + n * y`), the side of the
/// largest square whose top-left corner is that cell and whose cells all hold
/// pumpkins of one depth, plus the largest such side (at least 1).
#[cfg(test)]
fn pumpkin_squares<T: Copy + PartialEq>(depth: &[Option<T>], n: i32) -> (Vec<i32>, i32) {
    let mut squares = vec![0_i32; depth.len()];
    let mut largest = 1;
    let row = n.max(0) as usize;
    for y in (0..n).rev() {
        for x in (0..n).rev() {
            let index = (x + n * y) as usize;
            let Some(own) = depth[index] else { continue };
            squares[index] = if x + 1 < n && y + 1 < n {
                let same = |other: usize| {
                    if depth[other] == Some(own) {
                        squares[other]
                    } else {
                        0
                    }
                };
                1 + same(index + 1)
                    .min(same(index + row))
                    .min(same(index + row + 1))
            } else {
                1
            };
            largest = largest.max(squares[index]);
        }
    }
    (squares, largest)
}

fn stream_error(error: impl std::fmt::Display) -> Error {
    Error(error.to_string())
}

impl World {
    pub fn action(&mut self, drone_id: usize, action: Action) -> Result<Outcome> {
        let drone = self
            .drones
            .get(drone_id)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error("invalid_drone".into()))?;
        let position = drone.position;
        let flight_height = drone.flight_height;
        let dinosaur_hat = drone.hat == Name::DINOSAUR_HAT;
        if !self.fields.is_empty() && !self.fits_fields(&action, position, dinosaur_hat) {
            self.settle_fields()?;
        }
        let mut operations = self.operation_ops;
        let mut clear_spawned = false;
        let mut charges_power = true;
        let mut done = |(success, cost): (bool, f64)| {
            operations = cost;
            Value::Bool(success)
        };
        let value = match action {
            Action::CanHarvest => Value::Bool(self.ripe(position)),
            Action::CanMove(direction) => Value::Bool(self.can_move(drone_id, direction)?),
            Action::Harvest => done(self.harvest_below(drone_id)?),
            Action::Plant(def_id) => done(self.plant_below(drone_id, def_id)?),
            Action::Move(direction) => done(self.step(drone_id, direction)?),
            Action::Swap(direction) => done(self.swap_with(drone_id, direction)?),
            Action::Till => {
                operations = self.till_below(drone_id)?;
                Value::None
            }
            Action::UseItem { item, number } => done(self.apply_item(drone_id, item, number)?),
            Action::GetX => Value::Number(position.x as f64),
            Action::GetY => Value::Number(position.y as f64),
            Action::GetZ(direction) => {
                Value::Number(-self.at(self.sense_position(position, direction)).depth as f64)
            }
            Action::GetWorldSize => Value::Number(self.size.height as f64),
            Action::GetEntity(direction) => self
                .entity_type(self.sense_position(position, direction))
                .map_or(Value::None, |id| Value::Entity(id as usize)),
            Action::GetGround(direction) => {
                let target = self.sense_position(position, direction);
                self.ensure_surface_ground(target)?;
                self.ground_value(target)
            }
            Action::GetWater => Value::Number(self.at(position).water),
            Action::NumItems(id) => Value::Number(self.stock.items[id]),
            Action::EntityCost(def_id) => {
                let definition = self.def(def_id);
                let stock = Stock {
                    items: definition.cost.amounts.clone(),
                };
                let multiplier = if definition.yield_upgrade.is_empty() {
                    1.0
                } else {
                    1_i32.wrapping_shl(
                        self.num_unlocked(&definition.yield_upgrade)
                            .wrapping_sub(1)
                            .max(0) as u32,
                    ) as f64
                };
                Value::Cost(
                    stock
                        .scaled(multiplier)
                        .unwrap_or_else(|| Stock::empty(self.stock.items.len())),
                )
            }
            Action::UnlockCost { name, level } => {
                let definition = self
                    .catalogue
                    .unlocks
                    .get(&name)
                    .ok_or_else(|| Error(format!("unknown_unlock:{name}")))?;
                Value::Cost(self.unlocks.cost(
                    definition,
                    level,
                    &self.catalogue,
                    self.math.as_ref(),
                )?)
            }
            Action::Unlock(name) => {
                let success = self.purchase_unlock(&name, false)?;
                if success {
                    operations = self.action_ops;
                }
                Value::Bool(success)
            }
            Action::NumUnlocked(name) => Value::Number(self.num_unlocked(&name) as f64),
            Action::Companion => self
                .at(position)
                .entity
                .and_then(|id| {
                    if Self::is_field(id) {
                        self.field_companion(id, position)
                    } else {
                        self.entity(id)?.companion
                    }
                })
                .map_or(Value::None, |(def_id, p)| {
                    Value::Companion(def_id as usize, p)
                }),
            Action::Measure(direction) => {
                self.measure(drone_id, self.sense_position(position, direction))?
            }
            Action::SetExecutionSpeed(speed) => {
                let maximum = self.max_speed()?;
                self.change_speed(if speed.is_nan() || speed > maximum || speed < 0.1 {
                    maximum
                } else {
                    speed
                });
                operations = self.action_ops;
                Value::None
            }
            Action::SetWorldSize(size) => {
                if size != self.size.height
                    && (!self.catalogue.current_game_rules || size > 2 || self.size_limit > 0)
                {
                    let ids: Vec<_> = self.drones.iter().flatten().map(|d| d.id).collect();
                    for id in ids {
                        self.reset_drone(id)?;
                    }
                    if size > 2 {
                        self.size_limit = size;
                        self.generate_world()?;
                    } else if self.size_limit > 0 {
                        self.size_limit = 0;
                        self.generate_world()?;
                    }
                }
                operations = self.action_ops;
                Value::None
            }
            Action::Clear => {
                self.remove_spawned_drones()?;
                self.count_non_zero_depths();
                self.pumpkin_grid.reset(self.size.height);
                self.clear_grid()?;
                self.reset_drone(0)?;
                clear_spawned = true;
                operations = self.action_ops;
                Value::None
            }
            Action::GetTime => {
                operations = 0.0;
                Value::Number(self.clock.now.seconds())
            }
            Action::Hover(height) => {
                let hat = self
                    .catalogue
                    .hat(self.drones[drone_id].as_ref().unwrap().hat)
                    .ok_or_else(|| Error("unknown_hat".into()))?;
                let success = (0..=18).contains(&height)
                    && !hat.prevent_hover
                    && self.mining_hover_allowed(position, height);
                if success {
                    self.drones[drone_id].as_mut().unwrap().flight_height = height;
                    let depth = self.at(position).depth;
                    self.drones[drone_id].as_mut().unwrap().depth = depth;
                    if height > flight_height {
                        self.mining_bamboo_leave(drone_id, position)?;
                    }
                    operations = self.action_ops;
                }
                Value::Bool(success)
            }
            Action::GetHover => Value::Number(flight_height as f64),
            Action::ChangeHat(name) => {
                let definition = self
                    .catalogue
                    .hat(name)
                    .ok_or_else(|| Error("unknown_hat".into()))?;
                let old = self
                    .catalogue
                    .hat(self.drones[drone_id].as_ref().unwrap().hat)
                    .ok_or_else(|| Error("unknown_hat".into()))?;
                if definition.prevent_hover && !(old.prevent_hover && flight_height == 1) {
                    if old.prevent_hover {
                        return Ok(Outcome {
                            value: Value::None,
                            operations: self.operation_ops,
                            clear_spawned: false,
                            charges_power: true,
                        });
                    }
                    self.drones[drone_id].as_mut().unwrap().flight_height = 1;
                }
                self.change_hat(drone_id, name, false)?;
                operations = self.action_ops;
                Value::None
            }
            Action::DoFlip | Action::PetPiggy => {
                #[cfg(feature = "ordinary-farm")]
                if self.controller_events.attached()
                    && self.drones[drone_id]
                        .as_ref()
                        .and_then(|drone| self.catalogue.hat(drone.hat))
                        .is_some_and(|hat| !hat.rotate_drone_to_move)
                {
                    if matches!(action, Action::DoFlip) {
                        self.controller_events.stat("flips", 1);
                    } else {
                        self.controller_events.achievement("PET_THE_PIGGY");
                    }
                }
                operations = (1.0 / self.op_duration.seconds()).floor();
                charges_power = false;
                Value::None
            }
        };
        Ok(Outcome {
            value,
            operations,
            clear_spawned,
            charges_power,
        })
    }
    // The commonest actions. Each returns whether it did something, and the
    // operations it takes.

    /// The position of a drone that is about to act on the entity below it.
    fn over(&self, drone_id: usize) -> Result<Position> {
        self.drones
            .get(drone_id)
            .and_then(Option::as_ref)
            .map(|drone| drone.position)
            .ok_or_else(|| Error("invalid_drone".into()))
    }
    /// Whether something can be harvested at a cell.
    #[inline]
    pub(crate) fn ripe(&self, position: Position) -> bool {
        self.at(position)
            .entity
            .is_some_and(|id| self.harvestable(id))
    }
    pub(crate) fn ground_value(&self, position: Position) -> Value {
        let cell = self.at(position);
        let ground = self.underground.at(crate::underground::Point::new(
            position.x, position.y, cell.depth,
        ));
        Value::Ground(cell.ground, ground.managed_variant)
    }
    pub(crate) fn harvest_below(&mut self, drone_id: usize) -> Result<(bool, f64)> {
        let position = self.over(drone_id)?;
        if !self.fields.is_empty() && !self.fits_fields(&Action::Harvest, position, false) {
            self.settle_fields()?;
        }
        let Some(id) = self.at(position).entity else {
            return Ok((false, self.operation_ops));
        };
        if self.is_maze(id) {
            self.harvest_field(id, position)?;
        } else if Self::is_field(id) {
            // Grass that is still growing.
            self.remove_entity(position, true)?;
        } else {
            self.harvest(id)?;
        }
        let depth = self.at(position).depth;
        let drone = self.drones[drone_id].as_mut().unwrap();
        if drone.flight_height != 1 {
            drone.depth = depth;
            drone.flight_height = 1;
        }
        Ok((true, self.action_ops))
    }
    pub(crate) fn plant_below(&mut self, drone_id: usize, def_id: u16) -> Result<(bool, f64)> {
        let position = self.over(drone_id)?;
        if self.planting_disabled {
            return Err(Error("error_plant_not_allowed".into()));
        }
        let definition = self.def(def_id);
        let occupied = definition.class == EntityClass::Bamboo
            && self.drones.iter().flatten().any(|drone| {
                drone.id != drone_id && drone.position == position && drone.flight_height == 0
            });
        if occupied || !definition.can_be_planted || !self.plant(position, def_id)? {
            return Ok((false, self.operation_ops));
        }
        if let Some(id) = self.at(position).entity {
            self.mining_entity_planted(id)?;
        }
        self.reset_flight_height(drone_id, true);
        Ok((true, self.action_ops))
    }
    pub(crate) fn step(&mut self, drone_id: usize, direction: Direction) -> Result<(bool, f64)> {
        let position = self.over(drone_id)?;
        let snake = self.drones[drone_id]
            .as_ref()
            .is_some_and(|drone| drone.hat == Name::DINOSAUR_HAT);
        if snake && !self.fields.is_empty() {
            self.settle_fields()?;
        }
        if !self.can_move(drone_id, direction)? {
            return Ok((false, self.operation_ops));
        }
        let mut operations = if snake {
            self.snake_move(drone_id, direction)?
        } else {
            self.action_ops
        };
        let target = self.size.wrap(position.offset(direction));
        self.ensure_surface_ground(position)?;
        self.ensure_surface_ground(target)?;
        let has_map = [position, target].into_iter().any(|p| {
            self.catalogue
                .ground(self.at(p).ground)
                .is_some_and(|ground| ground.is_treasure_map)
        });
        if has_map {
            self.settle_fields()?;
            let mining_ops = self.mining_on_move(drone_id, position, target)?;
            if mining_ops > operations {
                operations = mining_ops;
            }
        }
        if operations <= 0.0 {
            operations = self.action_ops;
        }
        let drone = self.drones[drone_id].as_mut().unwrap();
        drone.position = target;
        let height = drone.flight_height;
        self.mining_bamboo_enter(target, height)?;
        let depth = self.at(target).depth;
        self.drones[drone_id].as_mut().unwrap().depth = depth;
        self.mining_bamboo_leave(drone_id, position)?;
        Ok((true, operations))
    }
    pub(crate) fn swap_with(
        &mut self,
        drone_id: usize,
        direction: Direction,
    ) -> Result<(bool, f64)> {
        let position = self.over(drone_id)?;
        self.settle_fields()?;
        if self.swap(position, direction)? {
            Ok((true, self.action_ops))
        } else {
            self.reset_flight_height(drone_id, true);
            Ok((false, self.operation_ops))
        }
    }
    pub(crate) fn till_below(&mut self, drone_id: usize) -> Result<f64> {
        let position = self.over(drone_id)?;
        self.settle_fields()?;
        self.ensure_surface_ground(position)?;
        let tillable = self
            .catalogue
            .ground(self.at(position).ground)
            .is_some_and(|ground| ground.is_tillable);
        self.till(position)?;
        if tillable {
            self.reset_flight_height(drone_id, true);
        }
        Ok(self.action_ops)
    }
    pub(crate) fn apply_item(
        &mut self,
        drone_id: usize,
        item: usize,
        number: i32,
    ) -> Result<(bool, f64)> {
        self.over(drone_id)?;
        if Some(item) != self.ids.weird_item {
            self.settle_fields()?;
        }
        if number < 1 {
            return Err(Error("error_negative_use_item".into()));
        }
        if !self.stock.contains_item(item, f64::from(number)) {
            return Ok((false, self.operation_ops));
        }
        let (success, acts) = self.use_item(drone_id, item, number)?;
        if success {
            let used = if Some(item) == self.ids.dynamite_item {
                1.0
            } else {
                f64::from(number)
            };
            self.stock.remove_item(item, used);
        }
        let operations = if acts {
            self.action_ops
        } else {
            self.operation_ops
        };
        Ok((success, operations))
    }
    /// Whether an action does its work with fields as they are. What it needs
    /// of them it handles itself.
    fn fits_fields(&self, action: &Action, position: Position, dinosaur_hat: bool) -> bool {
        match action {
            Action::CanHarvest
            | Action::Plant(_)
            | Action::CanMove(_)
            | Action::GetX
            | Action::GetY
            | Action::GetZ(_)
            | Action::GetWorldSize
            | Action::GetEntity(_)
            | Action::GetGround(_)
            | Action::GetWater
            | Action::NumItems(_)
            | Action::EntityCost(_)
            | Action::UnlockCost { .. }
            | Action::NumUnlocked(_)
            | Action::Companion
            | Action::Measure(_)
            | Action::SetExecutionSpeed(_)
            | Action::GetTime
            | Action::GetHover
            | Action::DoFlip
            | Action::PetPiggy => true,
            Action::Move(_) => !dinosaur_hat,
            Action::Harvest => self.at(position).entity.is_none_or(|id| {
                Self::is_field(id)
                    || self.entity(id).is_some_and(|entity| {
                        matches!(
                            entity.kind,
                            Kind::Generic
                                | Kind::Tree
                                | Kind::Hedge { .. }
                                | Kind::Treasure { .. }
                                | Kind::Sunflower { .. }
                                | Kind::Cactus { .. }
                                | Kind::Pumpkin { .. }
                                | Kind::DeadPumpkin
                        )
                    })
            }),
            Action::UseItem { item, .. } => Some(*item) == self.ids.weird_item,
            _ => false,
        }
    }
    pub(crate) fn reset_flight_height(&mut self, id: usize, update_position: bool) {
        let drone = self.drones[id].as_ref().unwrap();
        let position = drone.position;
        let old = drone.flight_height;
        let height = match self
            .at(position)
            .entity
            .filter(|id| !Self::is_field(*id))
            .and_then(|entity| self.entity(entity))
            .map(|entity| &entity.kind)
        {
            Some(Kind::Bamboo { height, .. }) => (*height).min(old),
            _ => 1,
        };
        if height != old {
            let depth = self.at(position).depth;
            let drone = self.drones[id].as_mut().unwrap();
            drone.flight_height = height;
            if update_position {
                drone.depth = depth;
            }
        }
    }
    fn sense_position(&self, position: Position, direction: Option<Direction>) -> Position {
        direction.map_or(position, |direction| {
            self.size.wrap(position.offset(direction))
        })
    }
    /// Script feature checks repeat the same static names on every call.
    pub fn assert_feature_unlocked(&self, name: &'static str) -> Result<()> {
        if self.unlocks.proven(name) {
            return Ok(());
        }
        self.assert_unlocked(name)?;
        self.unlocks.prove(name);
        Ok(())
    }
    pub fn assert_unlocked(&self, name: &str) -> Result<()> {
        if self.unlocks.is_unlocked(name, &self.catalogue) {
            return Ok(());
        }
        let known = self.catalogue.unlocks.values().any(|definition| {
            definition.dlc.allowed(self.unlocks.installed_dlcs())
                && (definition.name == name
                    || definition
                        .unlock_names
                        .iter()
                        .any(|key| key == name || key.get(1..) == Some(name)))
        });
        Err(Error(
            if known {
                "error_missing_x_unlock"
            } else {
                "error_missing_unlock"
            }
            .into(),
        ))
    }
    fn plant(&mut self, position: Position, def_id: u16) -> Result<bool> {
        if let Some(id) = self.entity_type(position)
            && !self.def(id).can_be_overplanted
        {
            return Ok(false);
        }
        if self.at(position).entity.is_some_and(|id| self.is_maze(id)) {
            self.settle_fields()?;
        }
        self.ensure_surface_ground(position)?;
        let definition = &self.catalogue.entity_defs[def_id as usize];
        if definition.placeable_on.is_empty() {
            return Ok(false);
        }
        let all = definition.placeable_on[0] == Name::ALL;
        let has = definition.placeable_on.contains(&self.at(position).ground);
        if all == has {
            return Ok(false);
        }
        self.assert_unlocked(&definition.name)?;
        let multiplier = planting_multiplier(self.yield_level(definition));
        if !self
            .stock
            .remove_scaled(&definition.cost.amounts, multiplier)
        {
            return Ok(false);
        }
        self.set_entity_by_id(position, def_id)?;
        #[cfg(feature = "ordinary-farm")]
        if self.controller_events.attached() {
            let definition = &self.catalogue.entity_defs[def_id as usize];
            let key = match definition.name.as_str() {
                "bush" => Some("PLANT_BUSH"),
                "carrot" => Some("PLANT_CARROTS"),
                "tree" => Some("PLANT_TREE"),
                "pumpkin" => Some("PLANT_PUMPKIN"),
                "sunflower" => Some("PLANT_SUNFLOWER"),
                "cactus" => Some("PLANT_CACTUS"),
                "bamboo" => Some("PLANT_BAMBOO"),
                "rice"
                    if self.cells.iter().all(|cell| {
                        cell.entity
                            .and_then(|id| self.entity(id))
                            .is_some_and(|e| self.entity_def(e).name == "rice")
                    }) =>
                {
                    Some("RICE_TERRACE")
                }
                _ => None,
            };
            if let Some(key) = key {
                self.controller_events.achievement(key);
            }
        }
        Ok(true)
    }
    pub(crate) fn can_move(&self, drone_id: usize, direction: Direction) -> Result<bool> {
        let drone = self.drones[drone_id]
            .as_ref()
            .ok_or_else(|| Error("invalid_drone".into()))?;
        let unwrapped = drone.position.offset(direction);
        let target = self.size.wrap(unwrapped);
        let hat = self
            .catalogue
            .hat(drone.hat)
            .ok_or_else(|| Error("unknown_hat".into()))?;
        if hat.prevent_wrapping && target != unwrapped {
            return Ok(false);
        }
        if drone.hat == Name::DINOSAUR_HAT && self.at(target).depth != self.at(drone.position).depth
        {
            return Ok(false);
        }
        for (position, direction) in [(target, direction.reverse()), (drone.position, direction)] {
            let id = self.at(position).entity;
            if let Some(id) = id.filter(|id| Self::is_field(*id)) {
                if self.field_walls(id, position)[direction as usize] {
                    return Ok(false);
                }
            } else if let Some(entity) = id.and_then(|id| self.entity(id)) {
                match entity.kind {
                    Kind::Hedge { walls, .. } | Kind::Treasure { walls, .. }
                        if walls[direction as usize] =>
                    {
                        return Ok(false);
                    }
                    Kind::Dinosaur {
                        can_move_to: false, ..
                    } if position == target => return Ok(false),
                    _ => (),
                }
            }
        }
        Ok(true)
    }
    pub(crate) fn till(&mut self, position: Position) -> Result<()> {
        self.ensure_surface_ground(position)?;
        let ground = self
            .catalogue
            .ground(self.at(position).ground)
            .ok_or_else(|| Error("unknown_ground".into()))?;
        if !ground.is_tillable {
            #[cfg(feature = "ordinary-farm")]
            if self.at(position).ground == Name::ROCK {
                self.controller_events.achievement("TILL_ROCK");
            }
            return Ok(());
        }
        let hedge = self
            .at(position)
            .entity
            .and_then(|id| self.entity(id))
            .is_some_and(|entity| {
                matches!(entity.kind, Kind::Hedge { .. } | Kind::Treasure { .. })
            });
        if !hedge {
            self.remove_entity(position, false)?;
        }
        let depth = self.at(position).depth;
        let hardness = self.at(position).hardness;
        if self.at(position).ground == Name::SOIL {
            self.set_mining_ground(
                crate::underground::Point::new(position.x, position.y, depth),
                Name::GRASSLAND,
                Some(hardness),
            )?;
            if !hedge {
                self.set_entity(position, "grass")?;
            }
        } else {
            self.set_mining_ground(
                crate::underground::Point::new(position.x, position.y, depth),
                Name::SOIL,
                Some(hardness),
            )?;
        }
        Ok(())
    }
    fn swap(&mut self, position: Position, direction: Direction) -> Result<bool> {
        let target = position.offset(direction);
        if !self.size.contains(target) || self.at(position).depth != self.at(target).depth {
            return Ok(false);
        }
        let left = self.at(position).entity;
        let right = self.at(target).entity;
        for id in [left, right].into_iter().flatten() {
            if !self.entity_def(self.entity(id).unwrap()).can_be_swapped {
                return Ok(false);
            }
        }
        let number = self.at(position).cactus_number;
        self.at_mut(position).cactus_number = self.at(target).cactus_number;
        self.at_mut(target).cactus_number = number;
        self.at_mut(target).entity = left;
        if let Some(id) = left {
            let depth = self.at(target).depth;
            let entity = self.entity_mut(id).unwrap();
            entity.position = target;
            entity.depth = depth;
            self.update_entity(id)?;
            self.update_neighbors(target)?;
            #[cfg(feature = "ordinary-farm")]
            self.check_reverse_cactus_order(id);
        }
        self.at_mut(position).entity = right;
        if let Some(id) = right {
            let depth = self.at(position).depth;
            let entity = self.entity_mut(id).unwrap();
            entity.position = position;
            entity.depth = depth;
            self.update_entity(id)?;
            self.update_neighbors(position)?;
            #[cfg(feature = "ordinary-farm")]
            self.check_reverse_cactus_order(id);
        }
        Ok(true)
    }
    pub(crate) fn purchase_unlock(&mut self, name: &str, require_parent: bool) -> Result<bool> {
        let definition = self
            .catalogue
            .unlocks
            .get(name)
            .cloned()
            .ok_or_else(|| Error(format!("unknown_unlock:{name}")))?;
        if (require_parent
            && !definition.parent_unlock.is_empty()
            && !self
                .unlocks
                .is_unlocked(&definition.parent_unlock, &self.catalogue))
            || self.unlocks.num_definition(&definition) >= definition.max_level
            || definition
                .additional_requirement
                .as_ref()
                .is_some_and(|(name, level)| self.num_unlocked(name) < *level)
            || (self.single_drone && (name == "megafarm" || name == "expand"))
        {
            return Ok(false);
        }
        let payment = self
            .unlocks
            .cost(&definition, -1, &self.catalogue, self.math.as_ref())?;
        if !self.stock.remove(Some(&payment)) {
            return Ok(false);
        }
        self.unlock(
            name,
            self.unlocks.num_definition(&definition).wrapping_add(1),
        )?;
        self.unlock_all_in(name)?;
        Ok(true)
    }
    fn use_item(&mut self, drone_id: usize, item: usize, number: i32) -> Result<(bool, bool)> {
        let position = self.drones[drone_id].as_ref().unwrap().position;
        match Some(item) {
            item if item == self.ids.water_item => {
                self.set_water(position, self.at(position).water + 0.25 * number as f64)?;
                #[cfg(feature = "ordinary-farm")]
                if self.controller_events.attached()
                    && self.cells.iter().all(|cell| cell.water >= 0.5)
                {
                    self.controller_events.achievement("MUD_FARM");
                }
                self.reset_flight_height(drone_id, true);
                Ok((true, true))
            }
            item if item == self.ids.fertilizer_item => {
                let Some(id) = self.at(position).entity else {
                    return Ok((false, false));
                };
                let (def_id, has_growth) = {
                    let e = self.entity(id).unwrap();
                    (e.def_id, e.growth.is_some())
                };
                let def = self.def(def_id);
                if !has_growth || !def.can_be_weird {
                    return Ok((false, false));
                }
                let mean = def.grow_time_mean;
                let factor = self.factor(id)?;
                let mut growth = self.entity_mut(id).unwrap().growth.take().unwrap();
                let was_grown = growth.grown;
                let immediate =
                    growth.fertilize(number, mean, factor, &mut self.clock, Event::Grow(id));
                self.entity_mut(id).unwrap().growth = Some(growth);
                if !was_grown && !immediate {
                    self.record_entity_timer_scheduled(id);
                }
                if immediate {
                    self.fully_grown(id)?;
                }
                self.reset_flight_height(drone_id, true);
                Ok((true, true))
            }
            item if item == self.ids.weird_item => {
                let Some(mut id) = self.at(position).entity else {
                    return Ok((false, false));
                };
                if Self::is_field(id) {
                    if self.entity_type(position) == Some(self.ids.hedge) {
                        return Ok((false, false));
                    }
                    self.settle_fields()?;
                    id = self.at(position).entity.expect("settled entity");
                }
                let (def_id, is_treasure, has_growth) = {
                    let e = self.entity(id).unwrap();
                    (
                        e.def_id,
                        matches!(e.kind, Kind::Treasure { .. }),
                        e.growth.is_some(),
                    )
                };
                let (is_bush, can_be_weird) = {
                    let def = self.def(def_id);
                    (def.class_name == "BushPlant", def.can_be_weird)
                };
                if is_bush && self.unlocks.is_unlocked("mazes", &self.catalogue) {
                    let divisor =
                        1_i32.wrapping_shl(self.num_unlocked("mazes").wrapping_sub(1) as u32);
                    let size = number / divisor;
                    if size < 1 {
                        self.toggle_weird(id)?;
                        return Ok((false, false));
                    }
                    self.generate_maze(id, size)?;
                    return Ok((true, true));
                }
                if is_treasure && self.unlocks.is_unlocked("mazes", &self.catalogue) {
                    let size = number
                        / 1_i32.wrapping_shl(self.num_unlocked("mazes").wrapping_sub(1) as u32);
                    if size >= 1 {
                        return self.reposition_treasure(id, size);
                    }
                    return Ok((false, false));
                }
                if has_growth && can_be_weird {
                    self.toggle_weird(id)?;
                    return Ok((true, true));
                }
                Ok((false, false))
            }
            item if item == self.ids.dynamite_item => {
                let depth = self.at(position).depth;
                let energy = self.mining_explosion_energy()?;
                self.explode_mining(
                    crate::underground::Point::new(position.x, position.y, depth),
                    energy,
                    0.2_f32,
                    false,
                )?;
                Ok((true, true))
            }
            _ => Ok((false, false)),
        }
    }
    fn toggle_weird(&mut self, id: EntityId) -> Result<()> {
        self.settle_fields()?;
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        let position = entity.position;
        let goo_mesh_count = self.def(entity.def_id).goo_mesh_count;
        let goo = self
            .random
            .various
            .below(goo_mesh_count as i32 - 1)
            .map_err(stream_error)?;
        let growth = self
            .entity_mut(id)
            .unwrap()
            .growth
            .as_mut()
            .ok_or_else(|| Error("not_growable".into()))?;
        growth.weird = !growth.weird;
        growth.goo_index = goo;
        #[cfg(feature = "ordinary-farm")]
        let mut healed = !growth.weird;
        for neighbor in self.neighbors(position).into_iter().flatten() {
            let (def_id, has_growth) = {
                let e = self.entity(neighbor).unwrap();
                (e.def_id, e.growth.is_some())
            };
            let def = self.def(def_id);
            if def.can_be_weird && has_growth {
                let goo_max = def.goo_mesh_count as i32 - 1;
                let goo = self.random.various.below(goo_max).map_err(stream_error)?;
                let growth = self.entity_mut(neighbor).unwrap().growth.as_mut().unwrap();
                growth.weird = !growth.weird;
                growth.goo_index = goo;
                #[cfg(feature = "ordinary-farm")]
                {
                    healed |= !growth.weird;
                }
            }
        }
        #[cfg(feature = "ordinary-farm")]
        if healed {
            self.controller_events.achievement("HEALER");
        }
        Ok(())
    }
    pub fn add_drone(&mut self, parent: usize) -> Result<usize> {
        self.drone_generation = self.drone_generation.wrapping_add(1);
        let position = self.drones[parent]
            .as_ref()
            .ok_or_else(|| Error("invalid_drone".into()))?
            .position;
        let depth = self.at(position).depth;
        for id in 0..self.drones.len() {
            if self.drones[id].is_none() {
                self.drones[id] = Some(Drone::new(id, position, depth));
                return Ok(id);
            }
        }
        if self.drones.len() as i32 >= self.unlocks.max_drones(&self.catalogue) {
            return Err(Error("error_max_drones_reached".into()));
        }
        let id = self.drones.len();
        self.drones.push(Some(Drone::new(id, position, depth)));
        Ok(id)
    }
    pub fn remove_drone(&mut self, id: usize) -> Result<()> {
        if id == self.main_drone
            && let Some(next) = self.drones.iter().flatten().find(|drone| drone.id != id)
        {
            self.main_drone = next.id;
        }
        self.unequip_hat(id)?;
        if let Some(drone) = self.drones[id].as_ref() {
            self.mining_bamboo_leave(id, drone.position)?;
        }
        self.mining_remove_drone(id)?;
        self.drones[id] = None;
        Ok(())
    }
    pub fn remove_spawned_drones(&mut self) -> Result<()> {
        let old_main = self.main_drone;
        for id in (0..self.drones.len()).rev() {
            if id != old_main {
                self.unequip_hat(id)?;
                if let Some(drone) = self.drones[id].as_ref() {
                    self.mining_bamboo_leave(id, drone.position)?;
                }
                self.mining_remove_drone(id)?;
                self.drones.remove(id);
            }
        }
        self.main_drone = 0;
        if let Some(drone) = self.drones[0].as_mut() {
            drone.id = 0;
        }
        if old_main != 0 {
            self.mining_change_drone_id(old_main, 0);
            if let Some(snake) = self.take_snake(old_main) {
                self.put_snake(0, snake);
            }
        }
        for slot in &mut self.entities {
            if let Some(Entity {
                kind: Kind::Dinosaur { owner, .. },
                ..
            }) = &mut slot.value
                && *owner == old_main
            {
                *owner = 0;
            }
        }
        Ok(())
    }
    fn reset_drone(&mut self, id: usize) -> Result<()> {
        self.unequip_hat(id)?;
        let depth = self.at(Position::default()).depth;
        let drone = self.drones[id]
            .as_mut()
            .ok_or_else(|| Error("invalid_drone".into()))?;
        drone.position = Position::default();
        drone.depth = depth;
        drone.flight_height = 1;
        drone.hat = Name::STRAW_HAT;
        drone.default_hat = true;
        #[cfg(feature = "ordinary-farm")]
        self.notify_hat_equipped(true);
        Ok(())
    }
    pub(crate) fn change_hat(&mut self, id: usize, name: Name, default: bool) -> Result<()> {
        let catalogue = Arc::clone(&self.catalogue);
        let definition = catalogue
            .hat(name)
            .ok_or_else(|| Error("unknown_hat".into()))?;
        if !definition.hidden && !self.unlocks.is_unlocked(&definition.name, &self.catalogue) {
            return Err(Error("error_missing_x_unlock".into()));
        }
        let old = std::mem::replace(&mut self.drones[id].as_mut().unwrap().hat, name);
        self.unequip_named_hat(id, old)?;
        self.drones[id].as_mut().unwrap().default_hat = default;
        if definition.class_name == "DinosaurHat" {
            #[cfg(feature = "ordinary-farm")]
            self.controller_events.achievement("EQUIP_DINO_HAT");
            self.equip_snake(id)?;
        } else if definition.class_name == "DynamiteHat" {
            if self
                .drones
                .iter()
                .flatten()
                .filter(|drone| drone.hat == name)
                .count()
                > 1
            {
                let drone = self.drones[id].as_mut().unwrap();
                drone.hat = Name::STRAW_HAT;
                drone.default_hat = true;
                return Err(Error("error_explosive_drill_already_used".into()));
            }
        } else if definition.class_name != "Hat" {
            return Err(Error(format!(
                "hat_class_not_implemented:{}",
                definition.class_name
            )));
        }
        #[cfg(feature = "ordinary-farm")]
        self.notify_hat_equipped(default);
        Ok(())
    }

    #[cfg(feature = "ordinary-farm")]
    pub(crate) fn notify_hat_equipped(&self, default: bool) {
        if !self.controller_events.attached() {
            return;
        }
        if !default {
            self.controller_events.achievement("EQUIP_A_NEW_HAT");
        }
        if self
            .drones
            .iter()
            .flatten()
            .map(|drone| &drone.hat)
            .collect::<std::collections::HashSet<_>>()
            .len()
            >= 5
        {
            self.controller_events.achievement("FASHION_SHOW");
        }
    }
    fn unequip_hat(&mut self, id: usize) -> Result<()> {
        if let Some(drone) = self.drones.get(id).and_then(Option::as_ref) {
            self.unequip_named_hat(id, drone.hat)?;
        }
        Ok(())
    }
    fn take_snake(&mut self, id: usize) -> Option<Box<Snake>> {
        self.snakes.get_mut(id).and_then(Option::take)
    }
    fn put_snake(&mut self, id: usize, snake: Box<Snake>) {
        if self.snakes.len() <= id {
            self.snakes.resize_with(id + 1, || None);
        }
        self.snakes[id] = Some(snake);
    }
    fn unequip_named_hat(&mut self, id: usize, name: Name) -> Result<()> {
        if name != Name::DINOSAUR_HAT {
            return Ok(());
        }
        self.settle_fields()?;
        let Some(mut snake) = self.take_snake(id) else {
            return Ok(());
        };
        if !snake.tail.is_empty() {
            let count = self
                .entities()
                .filter(|entity| matches!(entity.kind, Kind::Dinosaur { .. }))
                .count();
            let multiplier = 1_i32
                .wrapping_shl(self.num_unlocked("dinosaurs").wrapping_sub(1).max(0) as u32)
                as f64;
            let amount = self.math.pow(count as f64, 2.0)?.floor() * multiplier;
            let bone = self
                .ids
                .bone_item
                .ok_or_else(|| Error("unknown_item:bone".into()))?;
            #[cfg(feature = "ordinary-farm")]
            self.collect_single_over(bone, amount, self.clock.now - snake.equipped_at)?;
            #[cfg(not(feature = "ordinary-farm"))]
            self.collect_single(bone, amount)?;
        }
        for member in snake.tail {
            if let Some(entity) = self.entity_mut(member) {
                let position = entity.position;
                if let Kind::Dinosaur { in_snake, .. } = &mut entity.kind {
                    *in_snake = false;
                }
                self.remove_entity(position, true)?;
            }
        }
        self.remove_apple(&mut snake.target)
    }
    fn equip_snake(&mut self, id: usize) -> Result<()> {
        if self
            .drones
            .iter()
            .flatten()
            .filter(|drone| drone.hat == Name::DINOSAUR_HAT)
            .count()
            > 1
        {
            let drone = self.drones[id].as_mut().unwrap();
            drone.hat = Name::STRAW_HAT;
            drone.default_hat = true;
            return Err(Error("error_dino_hat_already_used".into()));
        }
        let position = self.drones[id].as_ref().unwrap().position;
        let mut snake = Box::new(Snake {
            #[cfg(feature = "ordinary-farm")]
            equipped_at: self.clock.now,
            tail: VecDeque::new(),
            target: None,
            free_cells: FreeCells::default(),
            surface: vec![],
            surface_size: self.size,
            scratch: SnakeScratch::default(),
            depth: 0,
            operations: 400,
        });
        let can_place = self
            .at(position)
            .entity
            .and_then(|entity| self.entity(entity))
            .is_none_or(|entity| self.entity_def(entity).can_be_overplanted);
        if can_place {
            let multiplier = planting_multiplier(self.num_unlocked("dinosaurs"));
            let apple_id = self.ids.apple;
            self.find_snake_cells(position, &mut snake.scratch, &mut snake.free_cells);
            snake.surface.extend_from_slice(&snake.scratch.surface);
            snake.depth = self.at(position).depth;
            let can_pay = self
                .stock
                .contains_scaled(&self.def(apple_id).cost.amounts, multiplier);
            if can_pay
                && let Some(next) =
                    self.choose_snake_target(&mut snake.free_cells, Some(position))?
            {
                let base = &self.catalogue.entity_defs[apple_id as usize].cost.amounts;
                self.stock.remove_scaled_partially(base, multiplier);
                let apple = self.set_entity_by_id(position, apple_id)?;
                self.entity_mut(apple).unwrap().kind = Kind::Apple { next: Some(next) };
                snake.target = Some(AppleTarget {
                    id: apple,
                    position,
                    next,
                });
            }
        }
        self.put_snake(id, snake);
        Ok(())
    }
    fn remove_apple(&mut self, target: &mut Option<AppleTarget>) -> Result<()> {
        if let Some(apple) = target.take()
            && self.size.contains(apple.position)
            && self.at(apple.position).entity == Some(apple.id)
        {
            self.remove_entity(apple.position, true)?;
        }
        Ok(())
    }
    fn find_snake_cells(&self, origin: Position, scratch: &mut SnakeScratch, free: &mut FreeCells) {
        free.level = None;
        let free = &mut free.listed;
        scratch.visited.resize(self.cells.len(), false);
        scratch.visited.fill(false);
        scratch.stack.clear();
        scratch.surface.clear();
        free.clear();
        let position = origin;
        let depth = if self.size.contains(position) {
            scratch.visited[self.size.index(position)] = true;
            self.at(position).depth
        } else {
            0
        };
        scratch.stack.extend(
            Direction::ALL
                .into_iter()
                .map(|direction| position.offset(direction)),
        );
        while let Some(position) = scratch.stack.pop() {
            if !self.size.contains(position) {
                continue;
            }
            let index = self.size.index(position);
            let cell = &self.cells[index];
            if !scratch.visited[index] && cell.depth == depth {
                scratch.visited[index] = true;
                scratch.stack.extend(
                    Direction::ALL
                        .into_iter()
                        .map(|direction| position.offset(direction)),
                );
                if self.snake_cell_is_free(cell) {
                    free.push(position);
                }
            }
        }
        // Position's ordering is x, then y. Keeping that canonical order makes
        // equality identical to the former set, independent of the grid shape.
        // Apple selection still uses the untouched DFS order in `free`.
        for x in 0..self.size.width {
            for y in 0..self.size.height {
                let position = Position::new(x, y);
                if scratch.visited[self.size.index(position)] {
                    scratch.surface.push(position);
                }
            }
        }
        if !self.size.contains(origin) {
            let index = scratch.surface.binary_search(&origin).unwrap_err();
            scratch.surface.insert(index, origin);
        }
    }
    fn snake_cell_is_free(&self, cell: &Cell) -> bool {
        cell.entity
            .and_then(|id| self.entity(id))
            .is_none_or(|entity| !matches!(entity.kind, Kind::Dinosaur { .. } | Kind::Apple { .. }))
    }
    fn choose_snake_target(
        &mut self,
        free: &mut FreeCells,
        current: Option<Position>,
    ) -> Result<Option<Position>> {
        let count = free.len();
        if self.size.height <= 1 || count == 0 || (count == 1 && Some(free.get(0)) == current) {
            return Ok(None);
        }
        loop {
            let position = free.get(
                self.random
                    .snake
                    .below(count as i32)
                    .map_err(stream_error)? as usize,
            );
            if Some(position) != current {
                return Ok(Some(position));
            }
        }
    }
    fn snake_move(&mut self, id: usize, direction: Direction) -> Result<f64> {
        let position = self.drones[id].as_ref().unwrap().position;
        let target_position = position.offset(direction);
        let Some(mut snake) = self.take_snake(id) else {
            return Err(Error("missing_snake_state".into()));
        };
        let origin = self.size.index(position);
        let depth = self.cells[origin].depth;
        let needs_target_order = snake
            .target
            .as_ref()
            .is_some_and(|apple| apple.position == position || apple.next == position);
        debug_assert_eq!(
            self.non_zero_depth_cells,
            self.cells.iter().filter(|cell| cell.depth != 0).count()
        );
        let all_same_depth = (depth == 0 && self.non_zero_depth_cells == 0)
            || self.cells.iter().all(|cell| cell.depth == depth);
        let (same_surface, has_free_cell) = if snake.surface_size == self.size
            && all_same_depth
            && (!needs_target_order || self.snake_cells.len() <= LevelSearch::WORDS)
        {
            debug_assert!(self.cells.iter().enumerate().all(|(index, cell)| {
                self.snake_cell_is_free(cell)
                    == (self.snake_cells[index / 64] & (1 << (index % 64)) == 0)
            }));
            let origin_free = self.snake_cells[origin / 64] & (1 << (origin % 64)) == 0;
            let taken = self.snake_occupied_count + usize::from(origin_free);
            if needs_target_order {
                let mut occupied = [0; LevelSearch::WORDS];
                occupied[..self.snake_cells.len()].copy_from_slice(&self.snake_cells);
                snake.free_cells.level = Some(LevelSearch {
                    origin: position,
                    size: self.size,
                    count: self.cells.len() - taken,
                    occupied,
                });
            }
            (
                snake.surface.len() == self.cells.len(),
                taken < self.cells.len(),
            )
        } else {
            self.find_snake_cells(position, &mut snake.scratch, &mut snake.free_cells);
            (
                snake.scratch.surface == snake.surface,
                snake.free_cells.len() != 0,
            )
        };
        if snake.target.is_some() && (depth != snake.depth || !same_surface) {
            self.remove_apple(&mut snake.target)?;
        }
        let mut ate = false;
        if let Some(apple) = snake.target.clone()
            && apple.position == position
            && self.at(position).entity == Some(apple.id)
        {
            let multiplier = planting_multiplier(self.num_unlocked("dinosaurs"));
            let apple_id = self.ids.apple;
            let can_pay = self
                .stock
                .contains_scaled(&self.def(apple_id).cost.amounts, multiplier);
            ate = true;
            let overplantable = self
                .at(apple.next)
                .entity
                .and_then(|id| self.entity(id))
                .is_none_or(|entity| self.entity_def(entity).can_be_overplanted);
            let next = if overplantable && can_pay {
                self.choose_snake_target(&mut snake.free_cells, Some(apple.next))?
            } else {
                None
            };
            if let Some(next) = next {
                let base = &self.catalogue.entity_defs[apple_id as usize].cost.amounts;
                self.stock.remove_scaled_partially(base, multiplier);
                let created = self.set_entity_by_id(apple.next, apple_id)?;
                self.entity_mut(created).unwrap().kind = Kind::Apple { next: Some(next) };
                snake.target = Some(AppleTarget {
                    id: created,
                    position: apple.next,
                    next,
                });
                snake.operations -= ((snake.operations as f64) * 0.03).floor() as i32;
            } else {
                snake.target = None;
            }
        }
        if ate || !snake.tail.is_empty() {
            let body = self.set_entity_by_id(position, self.ids.dinosaur)?;
            let orientation =
                if let Some(first) = snake.tail.front().and_then(|member| self.entity(*member)) {
                    direction_from_delta(Position::new(
                        position.x - first.position.x,
                        position.y - first.position.y,
                    ))
                } else {
                    direction
                };
            if !ate
                && let Some(last) = snake.tail.pop_back()
                && let Some(entity) = self.entity_mut(last)
            {
                let p = entity.position;
                if let Kind::Dinosaur { in_snake, .. } = &mut entity.kind {
                    *in_snake = false;
                }
                self.remove_entity(p, true)?;
            }
            let entity = self.entity_mut(body).unwrap();
            entity.orientation = orientation;
            entity.kind = Kind::Dinosaur {
                owner: id,
                in_snake: true,
                can_move_to: false,
            };
            snake.tail.push_front(body);
            #[cfg(feature = "ordinary-farm")]
            if snake.tail.len() as i32 == self.size.width * self.size.height - 2 {
                self.controller_events.achievement("LONG_DINOSAUR");
            } else if snake.tail.len() >= 1000 {
                self.controller_events.achievement("SIZE_MATTERS");
            }
            if has_free_cell
                && snake.tail.len() > 1
                && self.at(target_position).entity != snake.target.as_ref().map(|target| target.id)
            {
                let last = *snake.tail.back().unwrap();
                if let Kind::Dinosaur { can_move_to, .. } = &mut self.entity_mut(last).unwrap().kind
                {
                    *can_move_to = true;
                }
            }
        }
        if snake
            .target
            .as_ref()
            .is_some_and(|target| target.next == position)
            && let Some(next) = self.choose_snake_target(&mut snake.free_cells, None)?
        {
            let target = snake.target.as_mut().unwrap();
            target.next = next;
            if let Some(entity) = self.entity_mut(target.id) {
                entity.kind = Kind::Apple { next: Some(next) };
            }
        }
        let operations = snake.operations as f64;
        self.put_snake(id, snake);
        Ok(operations)
    }
}

fn direction_from_delta(delta: Position) -> Direction {
    if delta.x > 0 {
        Direction::East
    } else if delta.x < 0 {
        Direction::West
    } else if delta.y > 0 {
        Direction::North
    } else {
        Direction::South
    }
}
impl World {
    fn allocate_entity(
        &mut self,
        position: Position,
        def_id: u16,
        depth: i32,
        kind: Kind,
        growable: bool,
    ) -> EntityId {
        let slot = if let Some(slot) = self.free_entities.pop() {
            self.entities[slot].generation = self.entities[slot].generation.wrapping_add(1);
            slot
        } else {
            self.entities.push(EntitySlot {
                generation: 0,
                value: None,
            });
            self.entities.len() - 1
        };
        let id = EntityId {
            slot,
            generation: self.entities[slot].generation,
        };
        self.entities[slot].value = Some(Entity {
            id,
            def_id,
            position,
            depth,
            orientation: Direction::South,
            growth: growable.then(Growth::default),
            companion: None,
            kind,
            removed: false,
            pending_timers: 0,
        });
        self.at_mut(position).entity = Some(id);
        id
    }
    /// An entity `allocate_entity` just returned: it is live in its slot.
    #[inline]
    fn allocated_mut(&mut self, id: EntityId) -> &mut Entity {
        let slot = &mut self.entities[id.slot];
        debug_assert_eq!(slot.generation, id.generation);
        slot.value.as_mut().unwrap()
    }
    pub fn set_entity(&mut self, position: Position, name: &str) -> Result<EntityId> {
        let def_id = self.definition_id(name)?;
        self.set_entity_by_id(position, def_id)
    }
    pub fn set_entity_by_id(&mut self, position: Position, def_id: u16) -> Result<EntityId> {
        if let Some(id) = self.at(position).entity {
            self.free_at(id, position)?;
        }
        let (class, random_rotation, goo_mesh_count, can_have_companion, dev, mean) = {
            let definition = &self.catalogue.entity_defs[def_id as usize];
            (
                definition.class,
                definition.random_rotation,
                definition.goo_mesh_count,
                definition.can_have_companion,
                definition.grow_time_deviation,
                definition.grow_time_mean,
            )
        };
        let (kind, growable) = match class {
            EntityClass::Entity => (Kind::Generic, false),
            EntityClass::Growable => (Kind::Generic, true),
            EntityClass::Tree => (Kind::Tree, true),
            EntityClass::Pumpkin => (Kind::Pumpkin { number: 0 }, true),
            EntityClass::Sunflower => (
                Kind::Sunflower {
                    number: 0,
                    boost: false,
                    pyramid_yield: None,
                    pyramid_size: 0,
                },
                true,
            ),
            EntityClass::Cactus => (
                Kind::Cactus {
                    number: 0,
                    popped: false,
                    planted: self.clock.now,
                },
                true,
            ),
            EntityClass::DeadPumpkin => (Kind::DeadPumpkin, false),
            EntityClass::UndergroundTreasure => {
                (Kind::UndergroundTreasure { path_length: 0 }, false)
            }
            EntityClass::Dynamite => (Kind::Dynamite, true),
            EntityClass::Rice => (Kind::Rice, true),
            EntityClass::Bamboo => (
                Kind::Bamboo {
                    flowers: [0; 3],
                    next: 0,
                    height: 1,
                },
                true,
            ),
            EntityClass::Apple => (Kind::Apple { next: None }, true),
            EntityClass::Dinosaur => (
                Kind::Dinosaur {
                    owner: 0,
                    in_snake: true,
                    can_move_to: false,
                },
                false,
            ),
            EntityClass::Hedge => (
                Kind::Hedge {
                    walls: [false; 4],
                    corner: position,
                    size: 0,
                },
                false,
            ),
            EntityClass::Treasure => (
                Kind::Treasure {
                    walls: [false; 4],
                    corner: position,
                    size: 0,
                    factor: 1,
                    next: Position::default(),
                    repositioning: false,
                },
                false,
            ),
            EntityClass::Unknown => {
                let other = &self.catalogue.entity_defs[def_id as usize].class_name;
                return Err(Error(format!("entity_class_not_implemented:{other}")));
            }
        };
        if matches!(class, EntityClass::Dinosaur | EntityClass::Apple) {
            self.snake_occupied_count += 1;
            let index = self.size.index(position);
            self.snake_cells[index / 64] |= 1 << (index % 64);
        }
        let depth = self.at(position).depth;
        let id = self.allocate_entity(position, def_id, depth, kind, growable);
        let orientation = if class == EntityClass::UndergroundTreasure {
            Direction::North
        } else if random_rotation {
            Direction::ALL[self.random.various.below(4).map_err(stream_error)? as usize]
        } else {
            Direction::South
        };
        self.allocated_mut(id).orientation = orientation;
        if growable {
            let maximum = i32::try_from(goo_mesh_count)
                .map_err(stream_error)?
                .wrapping_sub(1);
            let goo = self.random.various.below(maximum).map_err(stream_error)?;
            self.allocated_mut(id).growth.as_mut().unwrap().goo_index = goo;
            if can_have_companion {
                self.choose_companion(id)?;
            }
            let sample = self.random.various.next_double().map_err(stream_error)?;
            let factor = self.factor(id)?;
            let entity = self.entities[id.slot].value.as_mut().unwrap();
            let immediate = entity.growth.as_mut().unwrap().restart(
                sample,
                dev,
                mean,
                factor,
                &mut self.clock,
                Event::Grow(id),
            );
            if !immediate {
                entity.pending_timers += 1;
            }
            if immediate {
                self.fully_grown(id)?;
            }
        }
        match class {
            EntityClass::Tree => self.update_neighbors(position)?,
            EntityClass::Pumpkin => {
                let number = streams::sha_seed(&mut self.random.pumpkin).map_err(stream_error)?;
                if let Some(entity) = self.entity_mut(id) {
                    entity.kind = Kind::Pumpkin { number };
                }
            }
            EntityClass::Sunflower => {
                let number = self.random.sunflower.between(7, 16).map_err(stream_error)?;
                if let Some(entity) = self.entity_mut(id) {
                    entity.kind = Kind::Sunflower {
                        number,
                        boost: false,
                        pyramid_yield: None,
                        pyramid_size: 0,
                    };
                    self.add_sunflower_petal(number);
                }
            }
            EntityClass::Cactus => {
                if self.at(position).cactus_number == -1 {
                    self.at_mut(position).cactus_number =
                        self.random.cactus.below(10).map_err(stream_error)?;
                }
                let number = self.at(position).cactus_number;
                let planted = self.clock.now;
                if let Some(entity) = self.entity_mut(id) {
                    entity.kind = Kind::Cactus {
                        number,
                        popped: false,
                        planted,
                    };
                }
            }
            EntityClass::Dinosaur => {
                self.ensure_surface_ground(position)?;
                if self.at(position).ground == Name::GRASSLAND {
                    let depth = self.at(position).depth;
                    let hardness = self.at(position).hardness;
                    self.set_mining_ground(
                        crate::underground::Point::new(position.x, position.y, depth),
                        Name::SOIL,
                        Some(hardness),
                    )?;
                }
            }
            EntityClass::Bamboo => {
                self.mining_entity_restarted(id)?;
            }
            _ => (),
        }
        Ok(id)
    }
    #[inline]
    fn add_sunflower_petal(&mut self, number: i32) {
        self.sunflower_count += 1;
        if (0..32).contains(&number) {
            self.sunflower_petals[number as usize] += 1;
        } else {
            *self.sunflower_overflow.entry(number).or_default() += 1;
        }
    }
    #[inline]
    fn remove_sunflower_petal(&mut self, number: i32) {
        self.sunflower_count = self.sunflower_count.saturating_sub(1);
        if (0..32).contains(&number) {
            self.sunflower_petals[number as usize] =
                self.sunflower_petals[number as usize].saturating_sub(1);
        } else if let Some(count) = self.sunflower_overflow.get_mut(&number) {
            *count -= 1;
            if *count == 0 {
                self.sunflower_overflow.remove(&number);
            }
        }
    }
    #[inline]
    fn max_sunflower_petal(&self) -> (i32, usize) {
        if self.sunflower_count == 0 {
            return (i32::MIN, 0);
        }
        let mut max = i32::MIN;
        if let Some((&k, _)) = self.sunflower_overflow.last_key_value() {
            max = max.max(k);
        }
        for i in (0..32).rev() {
            if self.sunflower_petals[i] > 0 {
                max = max.max(i as i32);
                break;
            }
        }
        (max, self.sunflower_count)
    }
    fn choose_companion(&mut self, id: EntityId) -> Result<()> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        let position = entity.position;
        let entity_type = entity.def_id;
        let offset = loop {
            let offset = Position::new(
                self.random.poly.between(-3, 4).map_err(stream_error)?,
                self.random.poly.between(-3, 4).map_err(stream_error)?,
            );
            let target = self
                .size
                .wrap(Position::new(position.x + offset.x, position.y + offset.y));
            if self.size.height == 1 || (target != position && offset.x.abs() + offset.y.abs() <= 3)
            {
                break offset;
            }
        };
        let target = self
            .size
            .wrap(Position::new(position.x + offset.x, position.y + offset.y));
        let choices = [
            self.ids.grass,
            self.ids.bush,
            self.ids.carrot,
            self.ids.tree,
        ];
        let companion = loop {
            let pick = match self.random.poly.below(4).map_err(stream_error)? {
                0 => choices[0],
                1 => choices[1],
                2 => choices[2],
                _ => choices[3],
            };
            if pick != entity_type {
                break pick;
            }
        };
        self.entity_mut(id).unwrap().companion = Some((companion, target));
        Ok(())
    }
    #[inline]
    fn free_at(&mut self, id: EntityId, position: Position) -> Result<()> {
        if Self::is_field(id) {
            self.leave_field(id, position);
            return Ok(());
        }
        self.free(id)
    }
    fn free(&mut self, id: EntityId) -> Result<()> {
        let Some(mut entity) = self
            .entities
            .get_mut(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.value.take())
        else {
            return Ok(());
        };
        if self.size.contains(entity.position) && self.at(entity.position).entity == Some(id) {
            self.at_mut(entity.position).entity = None;
        }
        self.free_entities.push(id.slot);
        if let Some(growth) = entity.growth.as_mut() {
            growth.stop(&mut self.clock);
        }
        let kind = entity.kind;
        let position = entity.position;
        let removed = entity.removed;
        match kind {
            Kind::Dinosaur { .. } | Kind::Apple { .. } => {
                self.snake_occupied_count = self.snake_occupied_count.saturating_sub(1);
                if self.size.contains(position) {
                    let index = self.size.index(position);
                    self.snake_cells[index / 64] &= !(1 << (index % 64));
                }
            }
            Kind::Sunflower { number, .. } => {
                self.remove_sunflower_petal(number);
            }
            Kind::Treasure { .. }
                if self
                    .maze_treasure
                    .is_some_and(|(_, _, pos)| pos == position) =>
            {
                self.maze_treasure = None;
            }
            _ => (),
        }
        let has_live_reposition = matches!(
            kind,
            Kind::Treasure {
                repositioning: true,
                ..
            }
        );
        let count = entity.pending_timers as usize;
        if count > 0 && (has_live_reposition || !self.unbounded_goal) {
            self.retired.insert(id, (entity, count));
        }
        match kind {
            Kind::Tree => self.update_neighbors(position)?,
            Kind::Pumpkin { .. } => {
                self.remove_pumpkin_group(id, position)?;
            }
            Kind::Hedge { corner, size, .. } | Kind::Treasure { corner, size, .. } if !removed => {
                self.remove_maze(corner, size)?
            }
            Kind::Dinosaur {
                owner,
                in_snake: true,
                ..
            } if self
                .drones
                .get(owner)
                .and_then(Option::as_ref)
                .is_some_and(|d| d.hat == Name::DINOSAUR_HAT) =>
            {
                self.change_hat(owner, Name::STRAW_HAT, true)?;
            }
            _ => (),
        }
        Ok(())
    }
    pub(crate) fn remove_entity(&mut self, position: Position, regrow: bool) -> Result<()> {
        if let Some(id) = self.at(position).entity {
            self.free_at(id, position)?;
            if regrow {
                let fast_grass = !self.underground.generation.enabled
                    && self.underground.chunk(0).is_some()
                    && {
                        let cell = &self.cells[self.size.index(position)];
                        cell.depth == 0
                            && cell.ground == Name::GRASSLAND
                            && self
                                .grassland
                                .as_ref()
                                .is_some_and(|g| cell.hardness == g.max_hardness)
                    };
                if !fast_grass {
                    self.ensure_surface_ground(position)?;
                }
                if fast_grass || self.at(position).ground == Name::GRASSLAND {
                    self.set_entity_by_id(position, self.ids.grass)?;
                }
            }
        }
        Ok(())
    }
    fn has_companion(&self, entity: &Entity, definition: &EntityDef) -> bool {
        definition.can_have_companion
            && entity
                .companion
                .is_some_and(|(comp_id, position)| self.entity_type(position) == Some(comp_id))
    }
    pub(crate) fn entity_yield_factor(&self, id: EntityId) -> Result<f64> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        if matches!(entity.kind, Kind::Dynamite) {
            return Ok(1.0);
        }
        let definition = self.entity_def(entity);
        let mut factor = if entity.growth.is_some() {
            let ground = self
                .catalogue
                .ground(self.at(entity.position).ground)
                .ok_or_else(|| Error("unknown_ground".into()))?;
            yield_factor(
                self.yield_level(definition),
                self.harvest_factor,
                self.has_companion(entity, definition),
                self.unlock_level(self.ids.polyculture_unlock, "polyculture"),
                ground.yield_multiplier_for_growables,
            )
        } else {
            (1_i32
                .wrapping_shl(self.yield_level(definition).wrapping_sub(1) as u32)
                .max(1))
            .wrapping_mul(self.harvest_factor) as f64
        };
        if let Kind::Sunflower {
            boost,
            pyramid_yield,
            ..
        } = entity.kind
        {
            if let Some(value) = pyramid_yield {
                return Ok(value);
            }
            if boost {
                factor *= 8.0;
            }
        }
        Ok(factor)
    }
    pub(crate) fn harvestable(&self, id: EntityId) -> bool {
        if Self::is_field(id) {
            // Grass in a field is always still growing.
            return self.is_maze(id);
        }
        self.entity(id).is_some_and(|entity| match entity.kind {
            Kind::DeadPumpkin | Kind::Apple { .. } => false,
            Kind::Treasure { repositioning, .. } => !repositioning,
            _ => entity.growth.as_ref().is_none_or(|growth| growth.grown),
        })
    }
    fn generic_yield_items(&self, id: EntityId) -> Result<([(usize, f64); 2], usize)> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        let definition = self.entity_def(entity);
        if definition.drop_amount <= 0.0 {
            return Ok(([(0, 0.0); 2], 0));
        }
        let mut amount = definition.drop_amount * self.entity_yield_factor(id)?;
        let mut out = [(0, 0.0); 2];
        let mut len = 0;
        if entity.growth.as_ref().is_some_and(|growth| growth.weird) {
            amount *= 0.5;
            let weird = self
                .ids
                .weird_item
                .ok_or_else(|| Error("unknown_item:weird_substance".into()))?;
            let weird_amount = amount.trunc();
            if weird_amount != 0.0 {
                out[len] = (weird, weird_amount);
                len += 1;
            }
            amount = amount.ceil();
        }
        if let Some(drop) = definition.drop_item {
            if amount != 0.0 {
                if len == 1 && out[0].0 == drop {
                    out[0].1 += amount;
                } else {
                    out[len] = (drop, amount);
                    len += 1;
                }
            }
        } else {
            return Err(Error(format!("missing_drop_item:{}", definition.name)));
        }
        Ok((out, len))
    }
    pub(crate) fn collect_single(&mut self, item_id: usize, amount: f64) -> Result<()> {
        self.collect_single_over(item_id, amount, Duration(0))
    }
    fn collect_single_over(
        &mut self,
        item_id: usize,
        amount: f64,
        _duration: Duration,
    ) -> Result<()> {
        if amount == 0.0 {
            return Ok(());
        }
        let power_id = self
            .ids
            .power_item
            .ok_or_else(|| Error("unknown_item:power".into()))?;
        if item_id == power_id
            && self.stock.items[power_id] == 0.0
            && amount > 0.0
            && self.speed_factor == self.max_speed()?
        {
            self.used_power = 0.0;
            self.power_resets += 1;
            self.stock.add_item(item_id, amount);
            self.change_speed(self.max_speed()?);
        } else {
            self.stock.add_item(item_id, amount);
        }
        #[cfg(feature = "ordinary-farm")]
        if self.controller_events.attached() && amount > 0.0 {
            let item = &self.catalogue.items[item_id];
            if item.track_rate || item.track_total {
                self.controller_events.emit(
                    || {
                        serde_json::json!({
                            "kind":"collection", "item":item.id, "amount_bits":format!("{:016x}",amount.to_bits()),
                            "time_ns":self.clock.now.0, "duration_ns":_duration.0, "track_rate":item.track_rate, "track_total":item.track_total
                        })
                    },
                    false,
                );
            }
        }
        Ok(())
    }
    fn collect_pairs_over(&mut self, items: &[(usize, f64)], _duration: Duration) -> Result<()> {
        if items.is_empty() || items.iter().all(|(_, a)| *a == 0.0) {
            return Ok(());
        }
        let power_id = self
            .ids
            .power_item
            .ok_or_else(|| Error("unknown_item:power".into()))?;
        let power_added: f64 = items
            .iter()
            .filter(|(id, _)| *id == power_id)
            .map(|(_, a)| *a)
            .sum();
        if self.stock.items[power_id] == 0.0
            && power_added > 0.0
            && self.speed_factor == self.max_speed()?
        {
            self.used_power = 0.0;
            self.power_resets += 1;
            for &(id, amount) in items {
                self.stock.add_item(id, amount);
            }
            self.change_speed(self.max_speed()?);
        } else {
            for &(id, amount) in items {
                self.stock.add_item(id, amount);
            }
        }
        #[cfg(feature = "ordinary-farm")]
        if self.controller_events.attached() {
            for &(id, amount) in items {
                let item = &self.catalogue.items[id];
                if amount > 0.0 && (item.track_rate || item.track_total) {
                    self.controller_events.emit(
                        || {
                            serde_json::json!({
                                "kind":"collection", "item":item.id, "amount_bits":format!("{:016x}",amount.to_bits()),
                                "time_ns":self.clock.now.0, "duration_ns":_duration.0, "track_rate":item.track_rate, "track_total":item.track_total
                            })
                        },
                        false,
                    );
                }
            }
        }
        Ok(())
    }
    pub(crate) fn collect(&mut self, stock: Stock) -> Result<()> {
        self.collect_over(stock, Duration(0))
    }
    fn collect_over(&mut self, stock: Stock, _duration: Duration) -> Result<()> {
        if stock.is_empty() {
            return Ok(());
        }
        let id = self
            .ids
            .power_item
            .ok_or_else(|| Error("unknown_item:power".into()))?;
        if self.stock.items[id] == 0.0
            && stock.items[id] > 0.0
            && self.speed_factor == self.max_speed()?
        {
            self.used_power = 0.0;
            self.power_resets += 1;
            self.stock.add(Some(&stock));
            self.change_speed(self.max_speed()?);
        } else {
            self.stock.add(Some(&stock));
        }
        #[cfg(feature = "ordinary-farm")]
        if self.controller_events.attached() {
            for item in &self.catalogue.items {
                let amount = stock.items[item.id];
                if amount > 0.0 && (item.track_rate || item.track_total) {
                    self.controller_events.emit(||serde_json::json!({
                        "kind":"collection", "item":item.id, "amount_bits":format!("{:016x}",amount.to_bits()),
                        "time_ns":self.clock.now.0, "duration_ns":_duration.0, "track_rate":item.track_rate, "track_total":item.track_total
                    }),false);
                }
            }
        }
        Ok(())
    }
    /// Groups a newly grown pumpkin into the largest square that contains it.
    ///
    /// The game sweeps an n-by-n DP once per possible square size and then
    /// scans every cell in row-major order. This computes the same table with
    /// the equivalent single-pass recurrence (largest same-depth square whose
    /// top-left corner is each cell) and scans only the cells whose square can
    /// contain the new pumpkin, in the same order, so the selection is identical.
    fn add_pumpkin(&mut self, id: EntityId) -> Result<()> {
        let (position, depth) = {
            let entity = self
                .entity(id)
                .ok_or_else(|| Error("stale_entity".into()))?;
            (entity.position, entity.depth)
        };
        let n = self.size.height;
        if self.pumpkin_grid.n != n {
            self.pumpkin_grid.reset(n);
        }
        let largest = self.pumpkin_grid.insert(position, id, depth);
        let mut selected = Rectangle {
            minimum: position,
            size: 0,
        };
        let mut side = largest;
        'search: while side > 1 {
            let reach = side - 1;
            for y in (position.y - reach).max(0)..=position.y.min(n - 1) {
                for x in (position.x - reach).max(0)..=position.x.min(n - 1) {
                    let rect = Rectangle {
                        minimum: Position::new(x, y),
                        size: reach,
                    };
                    if self.pumpkin_grid.sq[(x + n * y) as usize] >= side
                        && !self.pumpkin_grid.overlaps(rect)
                    {
                        selected = rect;
                        break 'search;
                    }
                }
            }
            side -= 1;
        }
        let first = selected.positions().next().unwrap();
        let first_id = self
            .pumpkin_grid
            .get_id(first)
            .ok_or_else(|| Error("missing_pumpkin_group".into()))?;
        let number = match self.entity(first_id).unwrap().kind {
            Kind::Pumpkin { number } => number,
            _ => return Err(Error("invalid_pumpkin_group".into())),
        };
        for p in selected.positions() {
            let id = self
                .pumpkin_grid
                .get_id(p)
                .ok_or_else(|| Error("missing_pumpkin_group".into()))?;
            self.pumpkin_grid.set_group(p, id, selected);
            if let Some(entity) = self.entity_mut(id) {
                entity.kind = Kind::Pumpkin { number };
                let [n, e, s, w] = [
                    p.y < selected.minimum.y + selected.size,
                    p.x < selected.minimum.x + selected.size,
                    p.y > selected.minimum.y,
                    p.x > selected.minimum.x,
                ];
                entity.orientation = match [n, e, s, w].into_iter().filter(|v| *v).count() {
                    3 => {
                        if !n {
                            Direction::South
                        } else if !w {
                            Direction::East
                        } else if s {
                            Direction::West
                        } else {
                            Direction::North
                        }
                    }
                    2 => {
                        if n && s {
                            Direction::North
                        } else if e && w {
                            Direction::East
                        } else if !n {
                            if !w {
                                Direction::East
                            } else {
                                Direction::South
                            }
                        } else if w {
                            Direction::West
                        } else {
                            Direction::North
                        }
                    }
                    1 => {
                        if n {
                            Direction::North
                        } else if w {
                            Direction::West
                        } else if !s {
                            Direction::East
                        } else {
                            Direction::South
                        }
                    }
                    _ => Direction::North,
                };
            }
        }
        Ok(())
    }
    pub(crate) fn pumpkin_mesh(&self, entity: &Entity) -> i32 {
        let Some(group) = self.pumpkin_grid.get_group(entity.position, entity.id) else {
            return 0;
        };
        let p = entity.position;
        let maximum = Position::new(group.minimum.x + group.size, group.minimum.y + group.size);
        let horizontal = i32::from(p.x > group.minimum.x) + i32::from(p.x < maximum.x);
        let vertical = i32::from(p.y > group.minimum.y) + i32::from(p.y < maximum.y);
        let mesh = match horizontal + vertical {
            4 => 5,
            3 => 4,
            2 if horizontal == 1 => 3,
            count => count,
        };
        if mesh != 0 && p == Position::new((maximum.x + 1) / 2, (maximum.y + 1) / 2) {
            mesh + 5
        } else {
            mesh
        }
    }

    fn remove_pumpkin_group(&mut self, id: EntityId, position: Position) -> Result<(i32, i32)> {
        let Some(rect) = self.pumpkin_grid.get_group(position, id) else {
            self.remove_entity(position, true)?;
            return Ok((0, 0));
        };
        self.pumpkin_grid.remove_rect(rect);
        let mut weird = 0;
        for p in rect.positions() {
            if self
                .at(p)
                .entity
                .and_then(|id| self.entity(id))
                .is_some_and(|e| {
                    matches!(e.kind, Kind::Pumpkin { .. })
                        && e.growth.as_ref().is_some_and(|g| g.weird)
                })
            {
                weird += 1;
            }
            self.remove_entity(p, true)?;
        }
        Ok((rect.size + 1, weird))
    }
    /// Fast path for planting plain grass on a known-empty surface grassland
    /// cell (used in `remove_maze`). Draws and schedules identically to
    /// `set_entity_by_id(position, self.ids.grass)`.
    fn plant_grass_empty(&mut self, cell_idx: usize, position: Position) -> Result<()> {
        let grass_id = self.ids.grass;
        let (random_rotation, goo_mesh_count, can_have_companion, dev, mean) = {
            let def = &self.catalogue.entity_defs[grass_id as usize];
            (
                def.random_rotation,
                def.goo_mesh_count,
                def.can_have_companion,
                def.grow_time_deviation,
                def.grow_time_mean,
            )
        };
        let slot = if let Some(slot) = self.free_entities.pop() {
            self.entities[slot].generation = self.entities[slot].generation.wrapping_add(1);
            slot
        } else {
            self.entities.push(EntitySlot {
                generation: 0,
                value: None,
            });
            self.entities.len() - 1
        };
        let id = EntityId {
            slot,
            generation: self.entities[slot].generation,
        };
        let orientation = if random_rotation {
            Direction::ALL[self.random.various.below(4).map_err(stream_error)? as usize]
        } else {
            Direction::South
        };
        let maximum = i32::try_from(goo_mesh_count)
            .map_err(stream_error)?
            .wrapping_sub(1);
        let goo_index = self.random.various.below(maximum).map_err(stream_error)?;
        let companion = if can_have_companion {
            let offset = loop {
                let offset = Position::new(
                    self.random.poly.between(-3, 4).map_err(stream_error)?,
                    self.random.poly.between(-3, 4).map_err(stream_error)?,
                );
                let target = self
                    .size
                    .wrap(Position::new(position.x + offset.x, position.y + offset.y));
                if self.size.height == 1
                    || (target != position && offset.x.abs() + offset.y.abs() <= 3)
                {
                    break offset;
                }
            };
            let target = self
                .size
                .wrap(Position::new(position.x + offset.x, position.y + offset.y));
            let choices = [
                self.ids.grass,
                self.ids.bush,
                self.ids.carrot,
                self.ids.tree,
            ];
            let pick = loop {
                let p = choices[self.random.poly.below(4).map_err(stream_error)? as usize];
                if p != grass_id {
                    break p;
                }
            };
            Some((pick, target))
        } else {
            None
        };
        let sample = self.random.various.next_double().map_err(stream_error)?;
        let factor = 1.0 / (1.0 + self.cells[cell_idx].water * 4.0);
        let mut growth = crate::crops::Growth {
            goo_index,
            ..Default::default()
        };
        let immediate = growth.restart(sample, dev, mean, factor, &mut self.clock, Event::Grow(id));
        self.entities[slot].value = Some(Entity {
            id,
            def_id: grass_id,
            position,
            depth: 0,
            orientation,
            growth: Some(growth),
            companion,
            kind: Kind::Generic,
            removed: false,
            pending_timers: u32::from(!immediate),
        });
        self.cells[cell_idx].entity = Some(id);
        if immediate {
            self.fully_grown(id)?;
        }
        Ok(())
    }
    fn remove_maze(&mut self, corner: Position, size: i32) -> Result<()> {
        let grass_id = self.ids.grass;
        let (random_rotation, goo_mesh_count, can_have_companion, dev, mean, grass_class) = {
            let def = &self.catalogue.entity_defs[grass_id as usize];
            (
                def.random_rotation,
                def.goo_mesh_count,
                def.can_have_companion,
                def.grow_time_deviation,
                def.grow_time_mean,
                def.class,
            )
        };
        let can_fast_grass = grass_class == EntityClass::Growable
            && !self.underground.generation.enabled
            && self.underground.chunk(0).is_some()
            && self.grassland.is_some();
        let grass_max_h = self.grassland.as_ref().map(|g| g.max_hardness);
        let maximum = i32::try_from(goo_mesh_count)
            .map_err(stream_error)?
            .wrapping_sub(1);
        let choices = [
            self.ids.grass,
            self.ids.bush,
            self.ids.carrot,
            self.ids.tree,
        ];
        let w = self.size.width;
        for x in 0..size {
            let px = x + corner.x;
            for y in 0..size {
                let py = y + corner.y;
                let cell_idx = (py * w + px) as usize;
                let Some(id) = self.cells[cell_idx].entity else {
                    continue;
                };
                let is_maze = self.entities[id.slot]
                    .value
                    .as_ref()
                    .filter(|_| self.entities[id.slot].generation == id.generation)
                    .is_some_and(|e| {
                        matches!(e.kind, Kind::Hedge { .. } | Kind::Treasure { .. }) && !e.removed
                    });
                if !is_maze {
                    continue;
                }
                let p = Position::new(px, py);
                if can_fast_grass {
                    let cell = &self.cells[cell_idx];
                    if cell.depth == 0
                        && cell.ground == Name::GRASSLAND
                        && grass_max_h == Some(cell.hardness)
                        && self.entities[id.slot]
                            .value
                            .as_ref()
                            .is_some_and(|e| e.pending_timers == 0)
                    {
                        // Overwrite the hedge/treasure slot in place with grass
                        // without touching `free_entities`.
                        let was_treasure = matches!(
                            self.entities[id.slot].value.as_ref().unwrap().kind,
                            Kind::Treasure { .. }
                        );
                        if was_treasure && self.maze_treasure.is_some_and(|(_, _, pos)| pos == p) {
                            self.maze_treasure = None;
                        }
                        let new_gen = self.entities[id.slot].generation.wrapping_add(1);
                        self.entities[id.slot].generation = new_gen;
                        let new_id = EntityId {
                            slot: id.slot,
                            generation: new_gen,
                        };
                        let (orientation, goo_index, companion, sample) = if let (
                            crate::streams::RandomStream::Crypto(various),
                            crate::streams::RandomStream::Crypto(poly),
                        ) =
                            (&mut self.random.various, &mut self.random.poly)
                        {
                            let orientation = if random_rotation {
                                Direction::ALL[various.below(4).map_err(stream_error)? as usize]
                            } else {
                                Direction::South
                            };
                            let goo_index = various.below(maximum).map_err(stream_error)?;
                            let companion = if can_have_companion {
                                let offset = loop {
                                    let offset = Position::new(
                                        poly.between(-3, 4).map_err(stream_error)?,
                                        poly.between(-3, 4).map_err(stream_error)?,
                                    );
                                    let target = self
                                        .size
                                        .wrap(Position::new(p.x + offset.x, p.y + offset.y));
                                    if self.size.height == 1
                                        || (target != p && offset.x.abs() + offset.y.abs() <= 3)
                                    {
                                        break offset;
                                    }
                                };
                                let target = self
                                    .size
                                    .wrap(Position::new(p.x + offset.x, p.y + offset.y));
                                let pick = loop {
                                    let q = choices[poly.below(4).map_err(stream_error)? as usize];
                                    if q != grass_id {
                                        break q;
                                    }
                                };
                                Some((pick, target))
                            } else {
                                None
                            };
                            let sample = various.next_double().map_err(stream_error)?;
                            (orientation, goo_index, companion, sample)
                        } else {
                            let orientation = if random_rotation {
                                Direction::ALL
                                    [self.random.various.below(4).map_err(stream_error)? as usize]
                            } else {
                                Direction::South
                            };
                            let goo_index =
                                self.random.various.below(maximum).map_err(stream_error)?;
                            let companion = if can_have_companion {
                                let offset = loop {
                                    let offset = Position::new(
                                        self.random.poly.between(-3, 4).map_err(stream_error)?,
                                        self.random.poly.between(-3, 4).map_err(stream_error)?,
                                    );
                                    let target = self
                                        .size
                                        .wrap(Position::new(p.x + offset.x, p.y + offset.y));
                                    if self.size.height == 1
                                        || (target != p && offset.x.abs() + offset.y.abs() <= 3)
                                    {
                                        break offset;
                                    }
                                };
                                let target = self
                                    .size
                                    .wrap(Position::new(p.x + offset.x, p.y + offset.y));
                                let pick = loop {
                                    let q = choices
                                        [self.random.poly.below(4).map_err(stream_error)? as usize];
                                    if q != grass_id {
                                        break q;
                                    }
                                };
                                Some((pick, target))
                            } else {
                                None
                            };
                            let sample = self.random.various.next_double().map_err(stream_error)?;
                            (orientation, goo_index, companion, sample)
                        };
                        let factor = 1.0 / (1.0 + self.cells[cell_idx].water * 4.0);
                        let mut growth = crate::crops::Growth {
                            goo_index,
                            ..Default::default()
                        };
                        let immediate = growth.restart(
                            sample,
                            dev,
                            mean,
                            factor,
                            &mut self.clock,
                            Event::Grow(new_id),
                        );
                        self.entities[id.slot].value = Some(Entity {
                            id: new_id,
                            def_id: grass_id,
                            position: p,
                            depth: 0,
                            orientation,
                            growth: Some(growth),
                            companion,
                            kind: Kind::Generic,
                            removed: false,
                            pending_timers: u32::from(!immediate),
                        });
                        self.cells[cell_idx].entity = Some(new_id);
                        if immediate {
                            self.fully_grown(new_id)?;
                        }
                        continue;
                    }
                    let slot_val = self.entities[id.slot].value.take().unwrap();
                    self.cells[cell_idx].entity = None;
                    self.free_entities.push(id.slot);
                    if matches!(slot_val.kind, Kind::Treasure { .. })
                        && self.maze_treasure.is_some_and(|(_, _, pos)| pos == p)
                    {
                        self.maze_treasure = None;
                    }
                    let has_live_reposition = matches!(
                        slot_val.kind,
                        Kind::Treasure {
                            repositioning: true,
                            ..
                        }
                    );
                    let count = slot_val.pending_timers as usize;
                    if count > 0 && (has_live_reposition || !self.unbounded_goal) {
                        self.retired.insert(id, (slot_val, count));
                    }
                    let cell = &self.cells[cell_idx];
                    if cell.depth == 0
                        && cell.ground == Name::GRASSLAND
                        && grass_max_h == Some(cell.hardness)
                    {
                        self.plant_grass_empty(cell_idx, p)?;
                    } else {
                        self.ensure_surface_ground(p)?;
                        if self.cells[cell_idx].ground == Name::GRASSLAND {
                            self.set_entity_by_id(p, self.ids.grass)?;
                        }
                    }
                } else {
                    self.entity_mut(id).unwrap().removed = true;
                    self.remove_entity(p, true)?;
                }
            }
        }
        Ok(())
    }
    fn complete_reposition(&mut self, id: EntityId) -> Result<()> {
        let Some(entity) = self.entity(id).cloned() else {
            return Ok(());
        };
        let Kind::Treasure {
            walls,
            corner,
            size,
            factor,
            next,
            repositioning: true,
        } = entity.kind
        else {
            return Ok(());
        };
        if entity.removed {
            return Ok(());
        }
        if let Kind::Treasure { repositioning, .. } = &mut self.entity_mut(id).unwrap().kind {
            *repositioning = false;
        }
        if !self.size.contains(entity.position)
            || self.at(entity.position).entity != Some(id)
            || !self.size.contains(next)
        {
            return Ok(());
        }
        let Some(target) = self.at(next).entity else {
            return Ok(());
        };
        if !self.same_maze(target, corner, size) {
            return Ok(());
        }
        let target_walls = match self.entity(target).unwrap().kind {
            Kind::Hedge { walls, .. } | Kind::Treasure { walls, .. } => walls,
            _ => unreachable!(),
        };
        self.entity_mut(target).unwrap().removed = true;
        let moved = self.set_entity_by_id(next, self.ids.treasure)?;
        let following = self.choose_treasure_position(next, corner, size)?;
        self.entity_mut(moved).unwrap().kind = Kind::Treasure {
            walls: target_walls,
            corner,
            size,
            factor: factor.wrapping_add(1),
            next: following,
            repositioning: false,
        };
        self.maze_treasure = Some((corner, size, next));
        #[cfg(feature = "ordinary-farm")]
        if factor.wrapping_add(1) >= 300 {
            self.controller_events.achievement("RECYCLING");
        }
        self.entity_mut(id).unwrap().removed = true;
        let old = self.set_entity_by_id(entity.position, self.ids.hedge)?;
        self.entity_mut(old).unwrap().kind = Kind::Hedge {
            walls,
            corner,
            size,
        };
        for x in corner.x..corner.x + size {
            for y in corner.y..corner.y + size {
                if (x + y) % 2 == 1 {
                    continue;
                }
                let p = Position::new(x, y);
                for direction in Direction::ALL {
                    let target = p.offset(direction);
                    let roll = self.random.maze.next_double().map_err(stream_error)?;
                    if roll <= 0.002
                        && target.x >= corner.x
                        && target.y >= corner.y
                        && target.x < corner.x + size
                        && target.y < corner.y + size
                        && let (Some(left), Some(right)) =
                            (self.at(p).entity, self.at(target).entity)
                        && self.same_maze(left, corner, size)
                        && self.same_maze(right, corner, size)
                    {
                        self.open_wall(left, direction);
                        self.open_wall(right, direction.reverse());
                    }
                }
            }
        }
        Ok(())
    }
    fn same_maze(&self, id: EntityId, corner: Position, size: i32) -> bool {
        self.entity(id).is_some_and(|entity| {
            !entity.removed
                && match entity.kind {
                    Kind::Hedge {
                        corner: c, size: s, ..
                    }
                    | Kind::Treasure {
                        corner: c, size: s, ..
                    } => c == corner && s == size,
                    _ => false,
                }
        })
    }
    fn open_wall(&mut self, id: EntityId, direction: Direction) {
        if let Some(entity) = self.entity_mut(id) {
            match &mut entity.kind {
                Kind::Hedge { walls, .. } | Kind::Treasure { walls, .. } => {
                    walls[direction as usize] = false
                }
                _ => (),
            }
        }
    }
    fn choose_treasure_position(
        &mut self,
        position: Position,
        corner: Position,
        size: i32,
    ) -> Result<Position> {
        if size <= 1 {
            return Ok(Position::default());
        }
        loop {
            let target = Position::new(
                self.random.maze.below(size).map_err(stream_error)? + corner.x,
                self.random.maze.below(size).map_err(stream_error)? + corner.y,
            );
            if target != position {
                return Ok(target);
            }
        }
    }
    fn reposition_treasure(&mut self, id: EntityId, desired: i32) -> Result<(bool, bool)> {
        let entity = self
            .entity(id)
            .cloned()
            .ok_or_else(|| Error("stale_entity".into()))?;
        let Kind::Treasure {
            size,
            factor,
            repositioning,
            ..
        } = entity.kind
        else {
            return Ok((false, false));
        };
        if size <= 1 || desired < size || factor >= 301 {
            return Ok((false, false));
        }
        if repositioning {
            return Ok((false, true));
        }
        if let Kind::Treasure { repositioning, .. } = &mut self.entity_mut(id).unwrap().kind {
            *repositioning = true;
        }
        let (drop_item, drop_amount) = {
            let def = self.def(entity.def_id);
            (def.drop_item, def.drop_amount)
        };
        if let Some(drop) = drop_item {
            let amount = drop_amount * size as f64 * size as f64 * self.entity_yield_factor(id)?;
            self.collect_single(drop, amount)?;
        }
        self.clock
            .schedule(Event::Reposition(id), self.op_duration * 200.0);
        self.record_entity_timer_scheduled(id);
        Ok((true, true))
    }
    fn generate_maze(&mut self, id: EntityId, desired: i32) -> Result<()> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        let depth = entity.depth;
        let mut corner = entity.position;
        let mut diagonal = Position::new(-1, -1);
        let mut size = 1;
        let mut tried = [false; 4];
        while size < desired {
            let mut first = corner;
            let mut last = corner;
            first.y += if diagonal.y > 0 { size } else { -1 };
            if diagonal.x > 0 {
                last.x += size;
                if diagonal.y < 0 {
                    last.y += size - 1;
                }
            } else {
                first.x += size - 1;
                last.x -= 1;
                if diagonal.y < 0 {
                    last.y += size - 1;
                }
            }
            let mut valid = self.size.contains(first) && self.size.contains(last);
            // Without dug cells every depth is the same.
            let level = self.non_zero_depth_cells == 0;
            if valid && !level {
                let step = if last.x - first.x >= 0 { 1 } else { -1 };
                let mut x = first.x;
                while x != last.x {
                    if self.at(Position::new(x, first.y)).depth != depth {
                        valid = false;
                        break;
                    }
                    x += step;
                }
            }
            if valid && !level {
                let step = if last.y - first.y >= 0 { 1 } else { -1 };
                let mut y = first.y;
                while y != last.y {
                    if self.at(Position::new(last.x, y)).depth != depth {
                        valid = false;
                        break;
                    }
                    y += step;
                }
            }
            if valid && !level {
                valid = self.at(last).depth == depth;
            }
            if valid {
                size += 1;
                if diagonal.x < 0 {
                    corner.x -= 1;
                }
                if diagonal.y < 0 {
                    corner.y -= 1;
                }
                diagonal = Position::new(-diagonal.x, -diagonal.y);
                continue;
            }
            let index = usize::from(diagonal.x > 0) + 2 * usize::from(diagonal.y > 0);
            tried[index] = true;
            let mut found = false;
            for _ in 0..3 {
                diagonal = Position::new(-diagonal.y, diagonal.x);
                let index = usize::from(diagonal.x > 0) + 2 * usize::from(diagonal.y > 0);
                if !tried[index] {
                    found = true;
                    break;
                }
            }
            if !found {
                break;
            }
        }
        let mut scratch = std::mem::take(&mut self.maze_scratch);
        let treasure = scratch.carve(&mut self.random.maze, size)?;
        if self.field_maze(corner, size, &scratch.walls, treasure)?
            || (!self.fields.is_empty() && {
                self.settle_fields()?;
                self.field_maze(corner, size, &scratch.walls, treasure)?
            })
        {
            self.maze_scratch = scratch;
            #[cfg(feature = "ordinary-farm")]
            self.controller_events.achievement("SPAWN_MAZE");
            return Ok(());
        }
        let hedge_id = self.ids.hedge;
        let treasure_id = self.ids.treasure;
        let hedge_fast = {
            let hd = &self.catalogue.entity_defs[hedge_id as usize];
            let td = &self.catalogue.entity_defs[treasure_id as usize];
            hd.class == EntityClass::Hedge
                && !hd.random_rotation
                && td.class == EntityClass::Treasure
                && !td.random_rotation
        };
        let fast_ground = hedge_fast
            && !self.underground.generation.enabled
            && self.underground.chunk(0).is_some()
            && self.grassland.as_ref().is_some_and(|g| {
                self.non_zero_depth_cells == 0 && g.max_hardness == self.cells[0].hardness
            });
        let grass_max_h = self.grassland.as_ref().map(|g| g.max_hardness);
        for x in 0..size {
            for y in 0..size {
                let position = Position::new(x + corner.x, y + corner.y);
                let cell_idx = self.size.index(position);
                let depth = self.cells[cell_idx].depth;
                let skip_ground = fast_ground
                    && depth == 0
                    && self.cells[cell_idx].ground == Name::GRASSLAND
                    && grass_max_h == Some(self.cells[cell_idx].hardness);
                if !skip_ground {
                    self.set_mining_ground(
                        crate::underground::Point::new(position.x, position.y, depth),
                        Name::GRASSLAND,
                        None,
                    )?;
                }
                let is_treasure = (x + size * y) as usize == treasure;
                let bits = scratch.walls[(x + size * y) as usize];
                let walls = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0];
                let can_fast_place = skip_ground && {
                    if let Some(old_id) = self.cells[cell_idx].entity {
                        self.entities[old_id.slot]
                            .value
                            .as_ref()
                            .filter(|_| self.entities[old_id.slot].generation == old_id.generation)
                            .is_some_and(|e| matches!(e.kind, Kind::Generic) && self.unbounded_goal)
                    } else {
                        self.unbounded_goal
                    }
                };
                if can_fast_place {
                    let old_slot = if let Some(old_id) = self.cells[cell_idx].entity.take() {
                        let mut old = self.entities[old_id.slot].value.take().unwrap();
                        if let Some(growth) = old.growth.as_mut() {
                            growth.stop(&mut self.clock);
                        }
                        self.entities[old_id.slot].generation =
                            self.entities[old_id.slot].generation.wrapping_add(1);
                        old_id.slot
                    } else if let Some(slot) = self.free_entities.pop() {
                        self.entities[slot].generation =
                            self.entities[slot].generation.wrapping_add(1);
                        slot
                    } else {
                        self.entities.push(EntitySlot {
                            generation: 0,
                            value: None,
                        });
                        self.entities.len() - 1
                    };
                    let id = EntityId {
                        slot: old_slot,
                        generation: self.entities[old_slot].generation,
                    };
                    let kind = if is_treasure {
                        self.maze_treasure = Some((corner, size, position));
                        Kind::Treasure {
                            walls,
                            corner,
                            size,
                            factor: 1,
                            next: self.choose_treasure_position(position, corner, size)?,
                            repositioning: false,
                        }
                    } else {
                        Kind::Hedge {
                            walls,
                            corner,
                            size,
                        }
                    };
                    self.entities[old_slot].value = Some(Entity {
                        id,
                        def_id: if is_treasure { treasure_id } else { hedge_id },
                        position,
                        depth,
                        orientation: Direction::South,
                        growth: None,
                        companion: None,
                        kind,
                        removed: false,
                        pending_timers: 0,
                    });
                    self.cells[cell_idx].entity = Some(id);
                } else {
                    let entity = self.set_entity_by_id(
                        position,
                        if is_treasure { treasure_id } else { hedge_id },
                    )?;
                    let kind = if is_treasure {
                        self.maze_treasure = Some((corner, size, position));
                        Kind::Treasure {
                            walls,
                            corner,
                            size,
                            factor: 1,
                            next: self.choose_treasure_position(position, corner, size)?,
                            repositioning: false,
                        }
                    } else {
                        Kind::Hedge {
                            walls,
                            corner,
                            size,
                        }
                    };
                    self.allocated_mut(entity).kind = kind;
                }
            }
        }
        self.maze_scratch = scratch;
        #[cfg(feature = "ordinary-farm")]
        self.controller_events.achievement("SPAWN_MAZE");
        Ok(())
    }
    #[cfg(feature = "ordinary-farm")]
    fn check_reverse_cactus_order(&self, id: EntityId) {
        if !self.controller_events.attached()
            || !matches!(self.entity(id).map(|e| &e.kind), Some(Kind::Cactus { .. }))
        {
            return;
        }
        let value = |p: Position| {
            let entity = self.at(p).entity.and_then(|id| self.entity(id))?;
            if let Kind::Cactus { number, .. } = entity.kind
                && self.harvestable(entity.id)
            {
                Some((entity.depth, number))
            } else {
                None
            }
        };
        for y in 0..self.size.height {
            for x in 0..self.size.width {
                let p = Position::new(x, y);
                let Some((depth, number)) = value(p) else {
                    return;
                };
                for neighbor in [p.offset(Direction::East), p.offset(Direction::North)] {
                    if self.size.contains(neighbor)
                        && !value(neighbor).is_some_and(|(d, n)| d == depth && number >= n)
                    {
                        return;
                    }
                }
            }
        }
        self.controller_events.achievement("WRONG_ORDER");
    }
    fn cactus_sorted_pair(&self, left: Option<EntityId>, right: Option<EntityId>) -> bool {
        let (Some(left), Some(right)) = (
            left.and_then(|id| self.entity(id)),
            right.and_then(|id| self.entity(id)),
        ) else {
            return true;
        };
        let (
            Kind::Cactus {
                number: left_number,
                ..
            },
            Kind::Cactus {
                number: right_number,
                ..
            },
        ) = (&left.kind, &right.kind)
        else {
            return true;
        };
        left.depth != right.depth
            || (self.harvestable(left.id)
                && self.harvestable(right.id)
                && left_number <= right_number)
    }
    fn cactus_at(&self, position: Position) -> Option<EntityId> {
        if !self.size.contains(position) {
            return None;
        }
        self.at(position).entity.filter(|id| {
            self.entity(*id)
                .is_some_and(|entity| matches!(entity.kind, Kind::Cactus { .. }))
        })
    }
    pub(crate) fn cactus_sorted(&self, id: EntityId) -> bool {
        let Some(entity) = self.entity(id) else {
            return false;
        };
        if !self.harvestable(id) {
            return false;
        }
        let p = entity.position;
        self.cactus_sorted_pair(Some(id), self.cactus_at(p.offset(Direction::North)))
            && self.cactus_sorted_pair(Some(id), self.cactus_at(p.offset(Direction::East)))
            && self.cactus_sorted_pair(self.cactus_at(p.offset(Direction::South)), Some(id))
            && self.cactus_sorted_pair(self.cactus_at(p.offset(Direction::West)), Some(id))
    }
    fn pop_cactus(
        &mut self,
        id: EntityId,
        popped: &mut Vec<EntityId>,
        weird: &mut i32,
    ) -> Result<()> {
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        if !self.harvestable(id) || matches!(entity.kind, Kind::Cactus { popped: true, .. }) {
            return Ok(());
        }
        let position = entity.position;
        let depth = entity.depth;
        if entity.growth.as_ref().is_some_and(|g| g.weird) {
            *weird += 1;
        }
        if let Kind::Cactus { popped, .. } = &mut self.entity_mut(id).unwrap().kind {
            *popped = true;
        }
        popped.push(id);
        let neighbors: Vec<_> = Direction::ALL
            .into_iter()
            .filter_map(|direction| self.cactus_at(position.offset(direction)))
            .collect();
        if neighbors
            .iter()
            .all(|id| self.entity(*id).unwrap().depth != depth || self.cactus_sorted(*id))
        {
            for id in neighbors {
                if self.entity(id).unwrap().depth == depth {
                    self.pop_cactus(id, popped, weird)?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn snapshot_yield_factor(&self, entity: &Entity) -> Result<f64> {
        let definition = self.entity_def(entity);
        let factor = if entity.growth.is_some() {
            let ground = self
                .catalogue
                .ground(self.at(entity.position).ground)
                .ok_or_else(|| Error("unknown_ground".into()))?;
            yield_factor(
                self.yield_level(definition),
                self.harvest_factor,
                self.has_companion(entity, definition),
                self.unlock_level(self.ids.polyculture_unlock, "polyculture"),
                ground.yield_multiplier_for_growables,
            )
        } else {
            (1_i32
                .wrapping_shl(self.yield_level(definition).wrapping_sub(1) as u32)
                .max(1))
            .wrapping_mul(self.harvest_factor) as f64
        };
        if let Kind::Sunflower {
            boost,
            pyramid_yield,
            ..
        } = entity.kind
        {
            if let Some(value) = pyramid_yield {
                return Ok(value);
            }
            if boost {
                return Ok(8.0 * factor);
            }
        }
        Ok(factor)
    }
    fn harvest(&mut self, id: EntityId) -> Result<()> {
        let entity = self
            .entity(id)
            .cloned()
            .ok_or_else(|| Error("stale_entity".into()))?;
        let (drop_item, drop_amount) = {
            let def = self.def(entity.def_id);
            (def.drop_item, def.drop_amount)
        };
        #[cfg(feature = "ordinary-farm")]
        let duration = match &entity.kind {
            Kind::Cactus { planted, .. } => self.clock.now - *planted,
            _ => Duration(0),
        };
        #[cfg(not(feature = "ordinary-farm"))]
        let duration = Duration(0);
        match entity.kind {
            Kind::Apple { .. } => Ok(()),
            Kind::DeadPumpkin => {
                self.remove_entity(entity.position, true)?;
                Ok(())
            }
            Kind::Bamboo { .. } => {
                let drops = self.mining_harvest_bamboo(id)?;
                self.collect_over(drops, duration)
            }
            Kind::UndergroundTreasure { path_length } => {
                self.remove_entity(entity.position, true)?;
                #[cfg(feature = "ordinary-farm")]
                self.controller_events.stat("total_treasure_map", 1);
                if let Some(drop) = drop_item {
                    let amount =
                        drop_amount * path_length as f64 * self.snapshot_yield_factor(&entity)?;
                    self.collect_single_over(drop, amount, duration)?;
                }
                Ok(())
            }
            Kind::Pumpkin { .. } => {
                let (size, weird) = self.remove_pumpkin_group(id, entity.position)?;
                #[cfg(feature = "ordinary-farm")]
                if size == 32 {
                    self.controller_events.achievement("GIANT_PUMPKIN");
                }
                let factor = size.min(6) as f64 * self.snapshot_yield_factor(&entity)?;
                let unusual = (weird as f64 * 0.5 * factor).floor();
                let mut pairs = [(0, 0.0); 2];
                let mut len = 0;
                if let Some(drop) = drop_item {
                    pairs[len] = (drop, size.wrapping_mul(size) as f64 * factor - unusual);
                    len += 1;
                }
                if unusual > 0.0 {
                    let weird_id = self
                        .ids
                        .weird_item
                        .ok_or_else(|| Error("unknown_item:weird_substance".into()))?;
                    pairs[len] = (weird_id, unusual);
                    len += 1;
                }
                self.collect_pairs_over(&pairs[..len], duration)
            }
            Kind::Cactus { .. } => {
                if !self.harvestable(id) {
                    self.remove_entity(entity.position, true)?;
                    return Ok(());
                }
                let mut popped = vec![];
                let mut weird = 0;
                self.pop_cactus(id, &mut popped, &mut weird)?;
                let count = popped.len() as i32;
                for member in popped {
                    if let Some(entity) = self.entity(member) {
                        let position = entity.position;
                        self.remove_entity(position, true)?;
                    }
                }
                let factor = self.snapshot_yield_factor(&entity)? * count as f64;
                let unusual = (0.5 * weird as f64 * factor).floor();
                let drop = self
                    .ids
                    .cactus_item
                    .ok_or_else(|| Error("unknown_item:cactus".into()))?;
                let mut pairs = [(drop, count as f64 * factor - unusual), (0, 0.0)];
                let mut len = 1;
                if unusual > 0.0 {
                    let weird_id = self
                        .ids
                        .weird_item
                        .ok_or_else(|| Error("unknown_item:weird_substance".into()))?;
                    pairs[len] = (weird_id, unusual);
                    len += 1;
                }
                self.collect_pairs_over(&pairs[..len], duration)
            }
            Kind::Sunflower { number, .. } => {
                let (maximum, count) = self.max_sunflower_petal();
                let raw = number == maximum && count >= 10;
                #[cfg(feature = "ordinary-farm")]
                if matches!(
                    entity.kind,
                    Kind::Sunflower {
                        pyramid_yield: Some(_),
                        ..
                    }
                ) {
                    self.controller_events.stat("total_pyramid", 1);
                }
                let previous = self.had_incorrect_sunflower_harvest;
                self.had_incorrect_sunflower_harvest = !raw;
                if let Kind::Sunflower { boost, .. } = &mut self.entity_mut(id).unwrap().kind {
                    *boost = raw && !previous;
                }
                let (pairs, len) = if self.harvestable(id) {
                    self.ensure_surface_ground(entity.position)?;
                    self.generic_yield_items(id)?
                } else {
                    ([(0, 0.0); 2], 0)
                };
                self.remove_entity(entity.position, true)?;
                self.collect_pairs_over(&pairs[..len], duration)
            }
            Kind::Hedge { corner, size, .. } => {
                self.remove_maze(corner, size)?;
                Ok(())
            }
            Kind::Treasure {
                corner,
                size,
                repositioning,
                ..
            } => {
                if repositioning {
                    return Ok(());
                }
                #[cfg(feature = "ordinary-farm")]
                if size == self.size.width {
                    self.controller_events.achievement("TREASURE_HUNTER");
                }
                self.remove_maze(corner, size)?;
                if let Some(drop) = drop_item {
                    let amount = drop_amount
                        * size as f64
                        * size as f64
                        * self.snapshot_yield_factor(&entity)?;
                    self.collect_single_over(drop, amount, duration)?;
                }
                Ok(())
            }
            _ => {
                if entity.growth.is_some() {
                    let (pairs, len) = if self.harvestable(id) {
                        if !matches!(entity.kind, Kind::Dynamite) {
                            self.ensure_surface_ground(entity.position)?;
                        }
                        self.generic_yield_items(id)?
                    } else {
                        ([(0, 0.0); 2], 0)
                    };
                    self.remove_entity(entity.position, true)?;
                    return self.collect_pairs_over(&pairs[..len], duration);
                }
                Ok(())
            }
        }
    }
    pub(crate) fn measure(&mut self, drone: usize, position: Position) -> Result<Value> {
        if self.at(position).entity.is_none()
            && let Some(value) = self.measure_mining(drone, position)?
        {
            return Ok(value);
        }
        if let Some(id) = self.at(position).entity.filter(|id| Self::is_field(*id)) {
            return Ok(self.measure_field(id));
        }
        let Some(entity) = self.at(position).entity.and_then(|id| self.entity(id)) else {
            return Ok(Value::None);
        };
        Ok(match entity.kind {
            Kind::Bamboo { flowers, next, .. } => Value::Number(flowers[next] as f64 - 1.0),
            Kind::Cactus { number, .. }
            | Kind::Sunflower { number, .. }
            | Kind::Pumpkin { number } => Value::Number(number as f64),
            Kind::Treasure { .. } => Value::Position(position),
            Kind::Hedge { corner, size, .. } => {
                if let Some((cached_corner, cached_size, pos)) = self.maze_treasure
                    && cached_corner == corner
                    && cached_size == size
                    && self.size.contains(pos)
                    && self
                        .at(pos)
                        .entity
                        .and_then(|id| self.entity(id))
                        .is_some_and(|e| matches!(e.kind, Kind::Treasure { .. }))
                {
                    return Ok(Value::Position(pos));
                }
                let mut found = None;
                for x in corner.x..corner.x + size {
                    for y in corner.y..corner.y + size {
                        let p = Position::new(x, y);
                        if self
                            .at(p)
                            .entity
                            .and_then(|id| self.entity(id))
                            .is_some_and(|entity| matches!(entity.kind, Kind::Treasure { .. }))
                        {
                            found = Some(p);
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                found.map_or(Value::None, Value::Position)
            }
            Kind::Apple { next: Some(next) } => {
                let next_dinosaur = self
                    .at(next)
                    .entity
                    .and_then(|id| self.entity(id))
                    .is_some_and(|entity| matches!(entity.kind, Kind::Dinosaur { .. }));
                let mut target = next;
                if next_dinosaur {
                    let mut count = 0;
                    let mut empty = None;
                    let mut two = false;
                    for cell in &self.cells {
                        if cell
                            .entity
                            .and_then(|id| self.entity(id))
                            .is_some_and(|entity| matches!(entity.kind, Kind::Dinosaur { .. }))
                        {
                            count += 1;
                        } else if cell.entity.is_none() {
                            if empty.is_some() {
                                two = true;
                                break;
                            }
                            empty = Some(cell.position);
                        }
                    }
                    if !two
                        && count == self.size.width * self.size.height - 2
                        && let Some(empty) = empty
                    {
                        target = empty;
                    }
                }
                Value::Position(target)
            }
            _ => Value::None,
        })
    }
}

impl World {
    pub fn new(
        catalogue: Arc<Catalogue>,
        random: WorldRandoms,
        math: Arc<dyn Math>,
        config: Config,
    ) -> Result<Self> {
        if !config.items.is_empty() && config.items.len() != catalogue.items.len() {
            return Err(Error("initial_item_count_mismatch".into()));
        }
        let mut clock = Clock::new();
        clock.schedule(Event::WaterDecay, Duration::from_seconds(0.1));
        let eid = |name: &str| catalogue.entities.get(name).map_or(0, |d| d.id as u16);
        let grassland = catalogue.grounds.get("grassland").cloned();
        let ids = CachedIds {
            grass: eid("grass"),
            bush: eid("bush"),
            carrot: eid("carrot"),
            tree: eid("tree"),
            hedge: eid("hedge"),
            treasure: eid("treasure"),
            dead_pumpkin: eid("dead_pumpkin"),
            apple: eid("apple"),
            dinosaur: eid("dinosaur"),
            power_item: catalogue.item_id("power").ok(),
            water_item: catalogue.item_id("water").ok(),
            fertilizer_item: catalogue.item_id("fertilizer").ok(),
            weird_item: catalogue.item_id("weird_substance").ok(),
            cactus_item: catalogue.item_id("cactus").ok(),
            bone_item: catalogue.item_id("bone").ok(),
            block_item: catalogue.item_id("block").ok(),
            dynamite_item: catalogue.item_id("dynamite").ok(),
            do_caveins: catalogue
                .design
                .object("caveIn")
                .and_then(|c| c.boolean("doCaveins"))
                .ok(),
            cave_in_eight: catalogue
                .design
                .object("caveIn")
                .and_then(|c| c.integer("neighborsInStabilityPropagation"))
                .map(|v| v == 1)
                .ok(),
            allow_wrapping_dig: catalogue
                .design
                .object("caveIn")
                .and_then(|c| c.boolean("allowWrappingDigAndMeasure"))
                .ok(),
            polyculture_unlock: catalogue.unlocks.get("polyculture").map(|u| u.id),
            watering_unlock: catalogue.unlocks.get("watering").map(|u| u.id),
            fertilizer_unlock: catalogue.unlocks.get("fertilizer").map(|u| u.id),
        };
        let yield_unlocks = catalogue
            .entity_defs
            .iter()
            .map(|d| catalogue.unlocks.get(&d.yield_upgrade).map(|u| u.id))
            .collect();
        let mut world = Self {
            #[cfg(feature = "ordinary-farm")]
            controller_events: Default::default(),
            stock: if config.items.is_empty() {
                Stock::empty(catalogue.items.len())
            } else {
                Stock {
                    items: config.items,
                }
            },
            unlocks: Unlocks::new(config.installed_dlcs),
            catalogue,
            random,
            math,
            clock,
            size: Size {
                width: 0,
                height: 0,
            },
            cells: vec![],
            drones: vec![Some(Drone::new(0, Position::default(), 0))],
            main_drone: 0,
            drone_generation: 0,
            used_power: 0.0,
            power_resets: 0,
            speed_factor: 1.0,
            op_duration: Duration::from_seconds(0.0025),
            digging_speed: 1.0,
            had_incorrect_sunflower_harvest: false,
            ground_seed: 0,
            hardness_seed: 0,
            bamboo_seed: 0,
            action_ops: config.action_ops,
            operation_ops: config.operation_ops,
            harvest_factor: config.harvest_factor,
            single_drone: config.single_drone,
            planting_disabled: config.planting_disabled
                || (config.leaderboard_type == crate::assets::LeaderboardType::FarmResources
                    && config.fully_generate_underground
                    && !matches!(config.leaderboard_name.as_str(), "rice" | "rice_single")),
            leaderboard_type: config.leaderboard_type,
            #[cfg(feature = "ordinary-farm")]
            accepts_child_simulations: false,
            #[cfg(feature = "ordinary-farm")]
            pending_simulation: None,
            leaderboard_name: config.leaderboard_name,
            underground: crate::underground::Terrain::new(Size {
                width: 0,
                height: 0,
            }),
            mining: crate::mining::Controllers::default(),
            size_limit: 0,
            world_override: config.world_size,
            starting_chunk: config.starting_chunk,
            entities: vec![],
            free_entities: vec![],
            pumpkin_grid: PumpkinGrid::default(),
            snakes: vec![],
            retired: Default::default(),
            unbounded_goal: false,
            non_zero_depth_cells: 0,
            wet_cells: 0,
            snake_occupied_count: 0,
            snake_cells: vec![],
            sunflower_petals: [0; 32],
            sunflower_overflow: BTreeMap::new(),
            sunflower_count: 0,
            maze_treasure: None,
            maze_scratch: MazeScratch::default(),
            fields: Default::default(),
            ids,
            grassland,
            yield_unlocks,
        };
        world.underground.generation = crate::underground::generate::Generation {
            enabled: config.fully_generate_underground,
            leaderboard_features: config.ground_feature_whitelist.unwrap_or_default(),
            pretended_chunks: config.pretended_feature_chunks.unwrap_or_default(),
            pretended_depths: config.pretended_chunk_depths.unwrap_or_default(),
            ..Default::default()
        };
        for name in [
            "grass",
            "soil",
            "harvest",
            "pass",
            "do_a_flip",
            "pet_the_piggy",
            "grassland",
            "hay",
            "straw_hat",
            "tap",
            "stats",
            "comments",
        ] {
            world.unlock(name, 1)?;
        }
        let mut expansion = None;
        for name in config.unlocks {
            if name.contains("expand") {
                expansion = Some(name);
            } else {
                world.initial_unlock(&name, config.reset_unlocks)?;
            }
        }
        if let Some(name) = expansion {
            world.initial_unlock(&name, config.reset_unlocks)?;
        } else {
            world.generate_world()?;
        }
        world.clock.schedule(
            Event::ReceiveWater,
            receive_interval(world.num_unlocked("watering")),
        );
        world.clock.schedule(
            Event::ReceiveFertilizer,
            receive_interval(world.num_unlocked("fertilizer")),
        );
        world
            .clock
            .schedule(Event::UsePower, Duration::from_seconds(0.2));
        world.speed_factor = world.max_speed()?;
        world.op_duration = operation_duration(world.speed_factor);
        world.digging_speed = world
            .unlocks
            .digging_speed(world.math.as_ref(), world.catalogue.current_game_rules)?;
        Ok(world)
    }
    /// The entity `id`, which must not stand for a field.
    pub fn entity(&self, id: EntityId) -> Option<&Entity> {
        debug_assert!(!Self::is_field(id));
        self.entities
            .get(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.value.as_ref())
            .or_else(|| self.retired.get(&id).map(|entry| &entry.0))
    }
    pub(crate) fn entity_mut(&mut self, id: EntityId) -> Option<&mut Entity> {
        debug_assert!(!Self::is_field(id));
        if self
            .entities
            .get(id.slot)
            .is_some_and(|slot| slot.generation == id.generation && slot.value.is_some())
        {
            self.entities[id.slot].value.as_mut()
        } else {
            self.retired.get_mut(&id).map(|entry| &mut entry.0)
        }
    }
    pub fn entities(&self) -> impl Iterator<Item = &Entity> {
        self.entities.iter().filter_map(|slot| slot.value.as_ref())
    }
    pub fn at(&self, position: Position) -> &Cell {
        &self.cells[self.size.index(position)]
    }
    pub fn at_mut(&mut self, position: Position) -> &mut Cell {
        let index = self.size.index(position);
        &mut self.cells[index]
    }
    #[inline]
    pub fn def(&self, def_id: u16) -> &EntityDef {
        &self.catalogue.entity_defs[def_id as usize]
    }
    #[inline]
    pub fn entity_def(&self, entity: &Entity) -> &EntityDef {
        &self.catalogue.entity_defs[entity.def_id as usize]
    }
    /// Lets mazes be kept as fields (see `field`).
    pub(crate) fn enable_fields(&mut self) {
        self.fields.enabled = true;
    }
    pub fn set_unbounded_goal(&mut self, value: bool) {
        self.unbounded_goal = value;
        self.clock.set_defer_enabled(value);
    }
    /// Recounts the dug cells after cells change other than through
    /// `set_cell_depth`.
    fn count_non_zero_depths(&mut self) {
        self.non_zero_depth_cells = self.cells.iter().filter(|cell| cell.depth != 0).count();
    }
    /// Every change to a cell's depth goes through here, which keeps the
    /// count of dug cells.
    #[inline]
    pub(crate) fn set_cell_depth(&mut self, p: Position, new_depth: i32) {
        let cell = self.at_mut(p);
        let old = cell.depth;
        if old == new_depth {
            return;
        }
        cell.depth = new_depth;
        if old == 0 {
            self.non_zero_depth_cells += 1;
        } else if new_depth == 0 {
            self.non_zero_depth_cells -= 1;
        }
    }
    pub(crate) fn definition_id(&self, name: &str) -> Result<u16> {
        self.catalogue
            .entities
            .get(name)
            .map(|d| d.id as u16)
            .ok_or_else(|| Error(format!("unknown_entity:{name}")))
    }
    pub fn num_unlocked(&self, name: &str) -> i32 {
        self.unlocks.num(name, &self.catalogue)
    }
    /// `num_unlocked(name)`, read by catalogue id when `name` has one.
    #[inline]
    fn unlock_level(&self, id: Option<usize>, name: &str) -> i32 {
        match id {
            Some(id) => self.unlocks.num_id(id),
            None => self.num_unlocked(name),
        }
    }
    /// `num_unlocked` of an entity definition's yield upgrade.
    #[inline]
    fn yield_level(&self, definition: &crate::assets::EntityDef) -> i32 {
        let id = self.yield_unlocks.get(definition.id).copied().flatten();
        self.unlock_level(id, &definition.yield_upgrade)
    }
    pub fn max_speed(&self) -> Result<f64> {
        let power_id = self
            .ids
            .power_item
            .ok_or_else(|| Error("unknown_item:power".into()))?;
        let power = self.stock.items[power_id];
        self.unlocks.max_speed(power, self.math.as_ref())
    }
    pub fn change_speed(&mut self, factor: f64) {
        self.speed_factor = factor;
        self.op_duration = operation_duration(factor);
    }
    pub fn add_operations(&mut self, ops: f64) {
        self.clock.now = self.clock.now + self.op_duration * ops;
    }
    /// Power in stock.
    pub(crate) fn power(&self) -> f64 {
        self.ids.power_item.map_or(0.0, |id| self.stock.items[id])
    }
    pub fn consume_power_operations(&mut self, ops: f64) {
        self.used_power += ops / 200.0 / 30.0;
    }

    fn initial_unlock(&mut self, name: &str, reset: bool) -> Result<()> {
        let split = name
            .rsplit_once('_')
            .filter(|_| !name.starts_with("debug"))
            .and_then(|(base, level)| {
                level
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .map(|level| (base.to_owned(), level))
            });
        let (base, mut level) = split.clone().unwrap_or_else(|| (name.into(), 1));
        if split.is_some() {
            if reset && let Some(definition) = self.catalogue.unlocks.get(&base) {
                let value = self.math.log(level.wrapping_add(1) as f64, 2.0)?;
                let value = if value < 1.0 {
                    1.0
                } else if value > definition.max_level as f64 {
                    definition.max_level as f64
                } else {
                    value
                };
                level = crate::numeric::mono_i32(value);
            }
            self.unlock(&base, level)?;
        }
        if let Some(name) = self.catalogue.unlocks.get(&base).map(|d| d.name.clone()) {
            self.unlock(&base, level)?;
            self.unlock_all_in(&name)?;
        } else {
            self.unlock(&base, level)?;
        }
        Ok(())
    }
    pub fn unlock(&mut self, name: &str, level: i32) -> Result<()> {
        let key = crate::case::lower(name, crate::case::Culture::EnGb);
        let previous_speed = if key == "speed" {
            Some(self.max_speed()?)
        } else {
            None
        };
        if !self.unlocks.set(&key, level, &self.catalogue) {
            return Ok(());
        }
        match key.as_str() {
            "expand" => {
                self.size_limit = 0;
                self.generate_world()?;
                #[cfg(feature = "ordinary-farm")]
                {
                    self.controller_events.emit(
                        || serde_json::json!({"kind":"achievement","key":"EXPAND"}),
                        false,
                    );
                    if level >= 9 {
                        self.controller_events.emit(
                            || serde_json::json!({"kind":"achievement","key":"BIG_FARM"}),
                            false,
                        );
                    }
                }
            }
            "speed" => {
                if previous_speed == Some(self.speed_factor) {
                    self.change_speed(self.max_speed()?);
                }
            }
            "mining" => {
                self.digging_speed = self
                    .unlocks
                    .digging_speed(self.math.as_ref(), self.catalogue.current_game_rules)?;
            }
            _ => (),
        }
        Ok(())
    }
    fn unlock_all_in(&mut self, name: &str) -> Result<()> {
        let catalogue = Arc::clone(&self.catalogue);
        let definition = catalogue
            .unlocks
            .get(name)
            .ok_or_else(|| Error(format!("unknown_unlock:{name}")))?;
        for value in &definition.unlock_names {
            let first = value
                .chars()
                .next()
                .ok_or_else(|| Error("empty_unlock_name".into()))?;
            if *value == definition.name
                || (first.is_ascii_digit()
                    && first.to_digit(10).unwrap() as i32 > self.num_unlocked(&definition.name))
            {
                continue;
            }
            let key = if first.is_ascii_digit() {
                &value[1..]
            } else {
                value
            };
            let old = self.unlocks.is_unlocked(key, &self.catalogue);
            self.unlock(key, 1)?;
            if !old && self.catalogue.unlocks.contains_key(key) {
                self.unlock_all_in(key)?;
            }
        }
        Ok(())
    }
    pub fn advance(
        &mut self,
        goal: Duration,
        execution_next: Option<Duration>,
        stop_on_finished: bool,
    ) -> Result<Advance> {
        debug_assert!(!self.unbounded_goal || goal.0 == i64::MAX);
        let record_discarded = !self.unbounded_goal || !self.retired.is_empty();
        let mut next = self.clock.advance_with_discard(
            goal,
            execution_next,
            stop_on_finished,
            record_discarded,
        );
        if matches!(next, Next::Held) {
            self.settle_fields()?;
            next = self.clock.advance_with_discard(
                goal,
                execution_next,
                stop_on_finished,
                record_discarded,
            );
        }
        if record_discarded {
            for event in self.clock.take_discarded() {
                self.release_event(&event);
            }
        }
        match next {
            Next::Timer { event, .. } => {
                let id = Self::event_entity(&event);
                self.apply_event(event)?;
                if let Some(id) = id {
                    self.release_entity_timer(id);
                }
                Ok(Advance::Timer)
            }
            Next::Execute { budget } => Ok(Advance::Execute { budget }),
            Next::Idle => Ok(Advance::Idle),
            Next::Paused => Ok(Advance::Paused),
            Next::Held => Err(Error("timers were held".into())),
        }
    }
    fn event_entity(event: &Event) -> Option<EntityId> {
        match event {
            Event::Grow(id) | Event::Reposition(id) => Some(*id),
            _ => None,
        }
    }
    fn release_event(&mut self, event: &Event) {
        if let Some(id) = Self::event_entity(event) {
            self.release_entity_timer(id);
        }
    }
    fn release_entity_timer(&mut self, id: EntityId) {
        if let Some(entity) = self
            .entities
            .get_mut(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.value.as_mut())
        {
            entity.pending_timers = entity.pending_timers.saturating_sub(1);
            return;
        }
        if !self.retired.is_empty()
            && let Some((_, count)) = self.retired.get_mut(&id)
        {
            *count -= 1;
            if *count == 0 {
                self.retired.remove(&id);
            }
        }
    }
    pub(crate) fn record_entity_timer_scheduled(&mut self, id: EntityId) {
        if let Some(entity) = self
            .entities
            .get_mut(id.slot)
            .filter(|slot| slot.generation == id.generation)
            .and_then(|slot| slot.value.as_mut())
        {
            entity.pending_timers += 1;
        } else if let Some((_, count)) = self.retired.get_mut(&id) {
            *count += 1;
        }
    }
    fn apply_event(&mut self, event: Event) -> Result<()> {
        if !self.fields.is_empty()
            && match event {
                Event::WaterDecay => self.wet_cells != 0,
                Event::ReceiveWater | Event::ReceiveFertilizer | Event::UsePower => false,
                Event::Grow(id) => self
                    .entity(id)
                    .is_some_and(|entity| !matches!(entity.kind, Kind::Generic | Kind::Tree)),
                Event::Reposition(_) | Event::Mining(_) => true,
            }
        {
            self.settle_fields()?;
        }
        match event {
            Event::WaterDecay => {
                let count = self.cells.len();
                if self.wet_cells == 0 {
                    debug_assert!(self.cells.iter().all(|c| c.water == 0.0));
                    self.random
                        .various
                        .skip_draws(count)
                        .map_err(stream_error)?;
                } else {
                    const WATER_DECAY_LIMIT: i32 = 214_748_365;
                    debug_assert_eq!(WATER_DECAY_LIMIT, streams::RandomStream::limit_below(0.1));
                    // One draw per cell in order; a cell that draws below 0.1
                    // loses water before the next cell draws.
                    let mut index = 0;
                    while let Some(skipped) = self
                        .random
                        .various
                        .first_below_limit(count - index, WATER_DECAY_LIMIT)
                        .map_err(stream_error)?
                    {
                        index += skipped;
                        let water = self.cells[index].water;
                        if water != 0.0 {
                            let p = self.cells[index].position;
                            self.set_water(p, water * 0.99)?;
                        }
                        index += 1;
                    }
                }
                self.clock
                    .schedule(Event::WaterDecay, Duration::from_seconds(0.1));
            }
            Event::ReceiveWater | Event::ReceiveFertilizer => {
                let (name, unlock, item_id) = if matches!(event, Event::ReceiveWater) {
                    ("watering", self.ids.watering_unlock, self.ids.water_item)
                } else {
                    (
                        "fertilizer",
                        self.ids.fertilizer_unlock,
                        self.ids.fertilizer_item,
                    )
                };
                let level = self.unlock_level(unlock, name);
                if level > 0 {
                    let id = item_id.ok_or_else(|| Error("unknown_item".into()))?;
                    self.stock.add_item(id, self.harvest_factor as f64);
                }
                self.clock.schedule(event, receive_interval(level));
            }
            Event::UsePower => {
                let id = self
                    .ids
                    .power_item
                    .ok_or_else(|| Error("unknown_item:power".into()))?;
                if self.stock.items[id] > 0.0 {
                    if !self.stock.remove_item(id, self.used_power) {
                        self.stock.set(id, 0.0);
                    }
                    let max = self.max_speed()?;
                    if self.speed_factor > max {
                        self.change_speed(max);
                    }
                }
                self.used_power = 0.0;
                self.clock
                    .schedule(Event::UsePower, Duration::from_seconds(0.2));
            }
            Event::Grow(id) => self.fully_grown(id)?,
            Event::Reposition(id) => self.complete_reposition(id)?,
            Event::Mining(event) => self.apply_mining_event(event)?,
        }
        Ok(())
    }
    pub(crate) fn generate_world(&mut self) -> Result<()> {
        for index in 0..self.cells.len() {
            if let Some(id) = self.cells[index].entity {
                self.free(id)?;
            }
        }
        let old_size = self.size;
        let old = std::mem::take(&mut self.cells);
        self.size = self
            .world_override
            .unwrap_or_else(|| Size::from_expansion(self.num_unlocked("expand"), self.size_limit));
        if self.size.width <= 0 || self.size.height <= 0 {
            return Err(Error("invalid_world_size".into()));
        }
        let dirt = self
            .catalogue
            .grounds
            .get("dirt")
            .ok_or_else(|| Error("missing_dirt".into()))?;
        for y in 0..self.size.height {
            for x in 0..self.size.width {
                let p = Position::new(x, y);
                let water = if old_size.contains(p) {
                    old[old_size.index(p)].water
                } else {
                    0.0
                };
                self.cells.push(Cell {
                    position: p,
                    depth: 0,
                    ground: Name::DIRT,
                    hardness: dirt.max_hardness,
                    water,
                    cactus_number: -1,
                    entity: None,
                });
            }
        }
        self.count_non_zero_depths();
        self.snake_cells.clear();
        self.snake_cells.resize(self.cells.len().div_ceil(64), 0);
        self.wet_cells = self.cells.iter().filter(|c| c.water != 0.0).count();
        self.pumpkin_grid.reset(self.size.height);
        self.clear_grid()
    }
    pub(crate) fn clear_grid(&mut self) -> Result<()> {
        self.mining.clear(self.num_unlocked("treasure_map"));
        self.ground_seed = streams::sha_seed(&mut self.random.worldgen).map_err(stream_error)?;
        self.hardness_seed = self.random.worldgen.next_i32().map_err(stream_error)?;
        self.bamboo_seed = self.random.bamboo.next_i32().map_err(stream_error)?;
        let starting_chunk = self.starting_chunk.max(0);
        self.begin_mining_terrain_reset();
        let depth = starting_chunk.wrapping_mul(16);
        let spawn_grass = depth == 0
            && self
                .underground
                .generation
                .pretended_depths
                .first()
                .is_none_or(|depth| *depth == 0);
        for index in 0..self.cells.len() {
            let p = self.cells[index].position;
            self.initialize_mining_column(p, starting_chunk)?;
            if spawn_grass {
                self.set_entity_by_id(p, self.ids.grass)?;
            } else {
                self.remove_entity(p, false)?;
            }
        }
        self.underground.maximum_uncovered_depth = depth;
        Ok(())
    }
    #[allow(clippy::manual_clamp)] // Keep the native comparison and IEEE value boundaries explicit.
    pub fn set_water(&mut self, position: Position, volume: f64) -> Result<()> {
        let old = self.at(position).water;
        let volume = if volume < 0.0 {
            0.0
        } else if volume > 1.0 {
            1.0
        } else {
            volume
        };
        if (old != 0.0) != (volume != 0.0) {
            if volume != 0.0 {
                self.wet_cells += 1;
            } else {
                self.wet_cells -= 1;
            }
        }
        self.at_mut(position).water = volume;
        if old != volume
            && let Some(id) = self.at(position).entity
        {
            self.update_entity(id)?;
        }
        Ok(())
    }
    fn neighbors(&self, position: Position) -> [Option<EntityId>; 4] {
        Direction::ALL.map(|d| {
            let p = position.offset(d);
            self.size.contains(p).then(|| self.at(p).entity).flatten()
        })
    }
    pub(crate) fn factor(&self, id: EntityId) -> Result<f64> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        let mut factor = 1.0 / (1.0 + self.at(entity.position).water * 4.0);
        if matches!(entity.kind, Kind::Tree) {
            let mut neighbors_factor = 1.0;
            let tree_id = self.ids.tree;
            for neighbor in self.neighbors(entity.position).into_iter().flatten() {
                if !Self::is_field(neighbor)
                    && self.entity(neighbor).is_some_and(|e| e.def_id == tree_id)
                {
                    neighbors_factor *= 2.0;
                }
            }
            factor *= neighbors_factor;
        }
        Ok(factor)
    }
    pub(crate) fn update_neighbors(&mut self, position: Position) -> Result<()> {
        for id in self.neighbors(position).into_iter().flatten() {
            self.update_entity(id)?;
        }
        Ok(())
    }
    pub(crate) fn update_entity(&mut self, id: EntityId) -> Result<()> {
        if Self::is_field(id) {
            // Only water changes the growth of grass.
            return Ok(());
        }
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        if entity.growth.is_none() {
            return Ok(());
        }
        let factor = self.factor(id)?;
        if entity.growth.as_ref().unwrap().previous_factor != factor {
            self.reschedule(id, factor)?;
        }
        Ok(())
    }
    pub(crate) fn reschedule(&mut self, id: EntityId, factor: f64) -> Result<()> {
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        let mean = self.def(entity.def_id).grow_time_mean;
        let mut growth = self.entity_mut(id).unwrap().growth.take().unwrap();
        let was_grown = growth.grown;
        let immediate = growth.schedule(mean, factor, &mut self.clock, Event::Grow(id));
        self.entity_mut(id).unwrap().growth = Some(growth);
        if !was_grown && !immediate {
            self.record_entity_timer_scheduled(id);
        }
        if immediate {
            self.fully_grown(id)?;
        }
        Ok(())
    }
    pub(crate) fn fully_grown(&mut self, id: EntityId) -> Result<()> {
        let Some(entity) = self.entity_mut(id) else {
            return Ok(());
        };
        if let Some(growth) = &mut entity.growth {
            growth.grown = true;
        }
        let kind = entity.kind;
        let position = entity.position;
        match kind {
            Kind::Pumpkin { .. } => {
                if self.random.pumpkin.next_double().map_err(stream_error)? <= 0.2 {
                    self.set_entity_by_id(position, self.ids.dead_pumpkin)?;
                } else {
                    self.add_pumpkin(id)?;
                }
            }
            Kind::Cactus { .. } => {
                self.at_mut(position).cactus_number = -1;
                #[cfg(feature = "ordinary-farm")]
                self.check_reverse_cactus_order(id);
            }
            Kind::Rice | Kind::Bamboo { .. } | Kind::Dynamite => {
                self.mining_entity_fully_grown(id)?;
            }
            _ => (),
        }
        self.update_neighbors(position)
    }
    pub fn finish_execution(&mut self) -> Result<()> {
        self.settle_fields()?;
        self.change_speed(self.max_speed()?);
        if self.size_limit > 0 {
            self.size_limit = 0;
            self.generate_world()?;
            if let Some(drone) = self.drones[self.main_drone].as_ref() {
                let depth = self.at(drone.position).depth;
                self.drones[self.main_drone].as_mut().unwrap().depth = depth;
            }
        }
        self.remove_spawned_drones()?;
        self.clock.paused = false;
        Ok(())
    }
}

#[cfg(test)]
mod pumpkin_tests {
    use super::pumpkin_squares;

    /// The game's original multi-pass sweep, kept verbatim as the reference.
    fn sweep(depth: &[Option<i32>], n: i32) -> (Vec<i32>, i32) {
        let mut dp: Vec<(i32, i32)> = depth
            .iter()
            .map(|cell| cell.map_or((0, 0), |depth| (1, depth)))
            .collect();
        let mut growing = true;
        let mut side = 1;
        while growing {
            side += 1;
            growing = false;
            for index in 0..dp.len() {
                let x = index as i32 % n;
                let y = index as i32 / n;
                if x + 1 < n && y + 1 < n {
                    let a = dp[index];
                    let b = dp[(x + 1 + n * y) as usize];
                    let c = dp[(x + n * (y + 1)) as usize];
                    let d = dp[(x + 1 + n * (y + 1)) as usize];
                    if a.0 == side - 1
                        && b.0 == side - 1
                        && c.0 == side - 1
                        && d.0 == side - 1
                        && a.1 == b.1
                        && a.1 == c.1
                        && a.1 == d.1
                    {
                        dp[index].0 = side;
                        growing = true;
                    }
                }
            }
        }
        (dp.into_iter().map(|cell| cell.0).collect(), side - 1)
    }

    #[test]
    fn matches_the_original_sweep_on_random_boards() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        for _ in 0..4000 {
            let n = 1 + next(12) as i32;
            let density = 1 + next(10);
            let depths = 1 + next(3) as i32;
            let depth: Vec<Option<i32>> = (0..n * n)
                .map(|_| (next(10) < density).then(|| next(depths as u64) as i32))
                .collect();
            let (expected, largest) = sweep(&depth, n);
            let (squares, fast_largest) = pumpkin_squares(&depth, n);
            assert_eq!(squares, expected, "n={n} depth={depth:?}");
            assert_eq!(fast_largest, largest.max(1));
        }
    }

    #[test]
    fn incremental_pumpkin_grid_and_perimeter_overlap_match_reference() {
        use super::{EntityId, Position, PumpkinGrid, Rectangle};
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        for _ in 0..200 {
            let n = 1 + next(10) as i32;
            let mut grid = PumpkinGrid::default();
            grid.reset(n);
            let mut ref_depth: Vec<Option<i32>> = vec![None; (n * n) as usize];
            let mut ref_groups: Vec<Option<Rectangle>> = vec![None; (n * n) as usize];
            let mut next_slot = 1usize;
            for _ in 0..80 {
                let px = next(n as u64) as i32;
                let py = next(n as u64) as i32;
                let p = Position::new(px, py);
                let idx = (px + n * py) as usize;
                if ref_depth[idx].is_some() {
                    let rect = ref_groups[idx].unwrap_or(Rectangle {
                        minimum: p,
                        size: 0,
                    });
                    grid.remove_rect(rect);
                    for q in rect.positions() {
                        let qi = (q.x + n * q.y) as usize;
                        ref_depth[qi] = None;
                        ref_groups[qi] = None;
                    }
                    let (expected_sq, _) = sweep(&ref_depth, n);
                    assert_eq!(grid.sq, expected_sq);
                } else {
                    let d = next(3) as i32;
                    let id = EntityId {
                        slot: next_slot,
                        generation: 0,
                    };
                    next_slot += 1;
                    ref_depth[idx] = Some(d);
                    let max_containing = grid.insert(p, id, d);
                    let (expected_sq, expected_largest) = sweep(&ref_depth, n);
                    assert_eq!(grid.sq, expected_sq);
                    let ref_overlap = |rect: Rectangle| {
                        rect.positions().any(|q| {
                            ref_groups[(q.x + n * q.y) as usize].is_some_and(|old| {
                                old.minimum.x < rect.minimum.x
                                    || old.minimum.y < rect.minimum.y
                                    || old.minimum.x + old.size > rect.minimum.x + rect.size
                                    || old.minimum.y + old.size > rect.minimum.y + rect.size
                            })
                        })
                    };
                    let mut ref_sel = Rectangle {
                        minimum: p,
                        size: 0,
                    };
                    let mut side = expected_largest;
                    'ref_s: while side > 1 {
                        let reach = side - 1;
                        for y in (p.y - reach).max(0)..=p.y.min(n - 1) {
                            for x in (p.x - reach).max(0)..=p.x.min(n - 1) {
                                let rect = Rectangle {
                                    minimum: Position::new(x, y),
                                    size: reach,
                                };
                                if expected_sq[(x + n * y) as usize] >= side {
                                    assert_eq!(grid.overlaps(rect), ref_overlap(rect));
                                    if !ref_overlap(rect) {
                                        ref_sel = rect;
                                        break 'ref_s;
                                    }
                                }
                            }
                        }
                        side -= 1;
                    }
                    let mut fast_sel = Rectangle {
                        minimum: p,
                        size: 0,
                    };
                    let mut side = max_containing;
                    'fast_s: while side > 1 {
                        let reach = side - 1;
                        for y in (p.y - reach).max(0)..=p.y.min(n - 1) {
                            for x in (p.x - reach).max(0)..=p.x.min(n - 1) {
                                let rect = Rectangle {
                                    minimum: Position::new(x, y),
                                    size: reach,
                                };
                                if grid.sq[(x + n * y) as usize] >= side && !grid.overlaps(rect) {
                                    fast_sel = rect;
                                    break 'fast_s;
                                }
                            }
                        }
                        side -= 1;
                    }
                    assert_eq!(fast_sel, ref_sel);
                    for q in fast_sel.positions() {
                        let qi = (q.x + n * q.y) as usize;
                        ref_groups[qi] = Some(fast_sel);
                        let qid = grid.get_id(q).unwrap();
                        grid.set_group(q, qid, fast_sel);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod maze_tests {
    use super::*;
    use crate::streams::{BufferedCrypto, Entropy, RandomStream};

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
            let taken = std::array::from_fn(|lane| {
                if state >> (60 + lane) & 1 == 0 {
                    0
                } else {
                    u32::MAX
                }
            });
            let expected = sorted(draws)
                .into_iter()
                .find(|direction| taken[*direction] == 0);
            assert_eq!(MazeScratch::way(draws, taken), expected, "{draws:?}");
        }
    }
    #[test]
    fn carving_matches_the_original_search() {
        let mut scratch = MazeScratch::default();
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
                assert_eq!(scratch.carve(&mut fast, size).unwrap(), end as usize);
                let carved: Vec<[bool; 4]> = scratch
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

#[cfg(test)]
mod free_cells_tests {
    use super::{Direction, FreeCells, LevelSearch, Position, Size};

    /// The game's search: every free cell in the order it is found.
    fn search(origin: Position, size: Size, occupied: &[u64; LevelSearch::WORDS]) -> Vec<Position> {
        let around = |position: Position| Direction::ALL.map(|way| position.offset(way));
        let mut seen = vec![false; (size.width * size.height) as usize];
        seen[size.index(origin)] = true;
        let mut stack = around(origin).to_vec();
        let mut found = vec![];
        while let Some(position) = stack.pop() {
            if !size.contains(position) || seen[size.index(position)] {
                continue;
            }
            let index = size.index(position);
            seen[index] = true;
            stack.extend(around(position));
            if occupied[index / 64] & (1 << (index % 64)) == 0 {
                found.push(position);
            }
        }
        found
    }

    #[test]
    fn repeated_searches_find_the_same_cells() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut free = FreeCells::default();
        for (width, height) in [(1, 3), (3, 3), (4, 7), (8, 8), (32, 32)] {
            let size = Size { width, height };
            for _ in 0..20 {
                let mut draw = |limit: i32| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state % limit as u64) as i32
                };
                let origin = Position::new(draw(width), draw(height));
                let mut occupied = [0; LevelSearch::WORDS];
                for _ in 0..draw(width * height) {
                    let cell = draw(width * height) as usize;
                    occupied[cell / 64] |= 1 << (cell % 64);
                }
                let expected = search(origin, size, &occupied);
                free.level = Some(LevelSearch {
                    origin,
                    size,
                    count: expected.len(),
                    occupied,
                });
                for _ in 0..expected.len().min(20) {
                    let index = draw(expected.len() as i32) as usize;
                    assert_eq!(free.get(index), expected[index]);
                }
            }
        }
    }
}
