//! Grown pumpkins and the squares they have merged into.
//!
//! Normally all of them have one depth. Then bits say which cells have a
//! grown pumpkin and which cells beside each other belong together, so that
//! the largest square is found without a table that every pumpkin changes, and
//! merging takes a few bits per row. A pumpkin's number and orientation, which
//! merging changes, follow from its square when something asks for them.
//! Otherwise there is a table of squares, and merging writes to the pumpkins.
use super::*;

/// A row of the farm: which cells have a grown pumpkin, and which belong to
/// the same square as the next cell in the row, and in the next row.
#[derive(Clone, Copy, Debug, Default)]
struct Row {
    grown: u64,
    across: u64,
    up: u64,
}
/// The first and the last of the ones around bit `x`, which is one.
#[inline]
fn run(bits: u64, x: usize) -> (usize, usize) {
    let below = (!(bits << (63 - x))).leading_zeros() as usize;
    let above = (!(bits >> x)).trailing_zeros() as usize;
    (x + 1 - below, x + above - 1)
}
#[inline]
fn ones(count: usize) -> u64 {
    u64::MAX >> (64 - count)
}

/// The first and last of the grown pumpkins in a row around one place that the
/// rows from there to each further one have in common.
struct Common([(u8, u8); 64]);
impl Common {
    fn new((first, last): (usize, usize)) -> Self {
        let mut common = [(0, 0); 64];
        common[0] = (first as u8, last as u8);
        Self(common)
    }
    /// How many of these rows a square with the place in it can extend to.
    #[inline]
    fn extend<'a>(&mut self, rows: impl Iterator<Item = &'a Row>, x: usize) -> usize {
        let mut count = 0;
        for row in rows {
            if row.grown >> x & 1 == 0 {
                break;
            }
            let (first, last) = run(row.grown, x);
            let common = self.0[count];
            let common = (common.0.max(first as u8), common.1.min(last as u8));
            // The square would be higher than wide.
            if usize::from(common.1 - common.0) <= count {
                break;
            }
            count += 1;
            self.0[count] = common;
        }
        count
    }
}

/// Grown pumpkins of one depth, all on the grid.
#[derive(Clone, Debug, Default)]
struct Level {
    depth: i32,
    count: usize,
    ids: Vec<Option<EntityId>>,
    rows: Vec<Row>,
}
impl Level {
    const LARGEST: i32 = 64;
    fn reset(&mut self, n: usize) {
        self.count = 0;
        self.ids.clear();
        self.ids.resize(n * n, None);
        self.rows.clear();
        self.rows.resize(n, Row::default());
    }
    fn has(&self, x: usize, y: usize) -> bool {
        self.rows[y].grown >> x & 1 != 0
    }
    /// Adds a pumpkin and merges the largest square that contains it and cuts
    /// none.
    fn add(&mut self, x: usize, y: usize, id: EntityId) {
        let place = x + self.rows.len() * y;
        self.ids[place] = Some(id);
        self.rows[y].grown |= 1 << x;
        self.count += 1;
        if let Some((left, low, side)) = self.square(x, y) {
            let (cells, links) = (ones(side) << left, ones(side - 1) << left);
            for row in &mut self.rows[low..low + side] {
                row.across |= links;
            }
            for row in &mut self.rows[low..low + side - 1] {
                row.up |= cells;
            }
        }
    }
    /// The game takes the largest squares first, then the lowest rows, then
    /// the first in a row.
    #[inline]
    fn square(&self, x: usize, y: usize) -> Option<(usize, usize, usize)> {
        let own = run(self.rows[y].grown, x);
        let longest = own.1 - own.0 + 1;
        let (mut below, mut above) = (Common::new(own), Common::new(own));
        let lower = below.extend(self.rows[..y].iter().rev(), x);
        let upper = above.extend(self.rows[y + 1..].iter(), x);
        for side in (2..=longest.min(lower + 1 + upper)).rev() {
            let highest = y.min(y + upper + 1 - side);
            for low in y - lower.min(side - 1)..=highest {
                let (under, over) = (below.0[y - low], above.0[low + side - 1 - y]);
                let first = usize::from(under.0.max(over.0));
                let last = usize::from(under.1.min(over.1));
                if last + 1 < first + side {
                    continue;
                }
                for left in first.max((x + 1).saturating_sub(side))..=x.min(last + 1 - side) {
                    if !self.cuts(left, low, side) {
                        return Some((left, low, side));
                    }
                }
            }
        }
        None
    }
    /// Whether a square has only a part of another.
    #[inline]
    fn cuts(&self, left: usize, low: usize, side: usize) -> bool {
        let rows = &self.rows[low..low + side];
        let across = rows.iter().fold(0, |all, row| all | row.across);
        let up = rows[side - 1].up | if low > 0 { self.rows[low - 1].up } else { 0 };
        // Links from the cell before the square, and from its last one.
        let ends = across << 1 >> left | across >> (left + side - 1);
        ends & 1 != 0 || up & ones(side) << left != 0
    }
    /// The square of a grown pumpkin.
    fn group(&self, x: usize, y: usize) -> Rectangle {
        let across = self.rows[y].across;
        let left = if across << 1 >> x & 1 != 0 {
            run(across, x - 1).0
        } else {
            x
        };
        let right = if across >> x & 1 != 0 {
            run(across, x).1 + 1
        } else {
            x
        };
        let linked = |row: &&Row| row.up >> x & 1 != 0;
        let low = y - self.rows[..y].iter().rev().take_while(linked).count();
        Rectangle {
            minimum: Position::new(left as i32, low as i32),
            size: (right - left) as i32,
        }
    }
    fn remove(&mut self, square: Rectangle) {
        let (left, low) = (square.minimum.x as usize, square.minimum.y as usize);
        let side = square.size as usize + 1;
        let cells = ones(side) << left;
        for y in low..low + side {
            let row = &mut self.rows[y];
            row.grown &= !cells;
            row.across &= !cells;
            row.up &= !cells;
            let first = left + self.rows.len() * y;
            self.ids[first..first + side].fill(None);
        }
        self.count -= side * side;
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Pumpkins {
    n: i32,
    level: Level,
    /// Takes the place of `level` when it cannot hold the pumpkins.
    uneven: Option<Box<PumpkinGrid>>,
}
impl Pumpkins {
    pub fn reset(&mut self, n: i32) {
        self.n = n;
        self.uneven = None;
        self.level.reset(n.clamp(0, Level::LARGEST) as usize);
    }
    /// Adds a pumpkin and merges it with others, if they are level with it.
    fn add(&mut self, p: Position, id: EntityId, depth: i32) -> bool {
        let level = &mut self.level;
        let n = self.n;
        if self.uneven.is_some()
            || n > Level::LARGEST
            || !(0..n).contains(&p.x)
            || !(0..n).contains(&p.y)
            || (level.count > 0 && level.depth != depth)
        {
            return false;
        }
        let (x, y) = (p.x as usize, p.y as usize);
        if level.has(x, y) {
            return false;
        }
        level.depth = depth;
        level.add(x, y, id);
        true
    }
    /// The square of the pumpkin `id`, if it is grown.
    pub fn group(&self, p: Position, id: EntityId) -> Option<Rectangle> {
        if let Some(grid) = &self.uneven {
            return grid.get_group(p, id);
        }
        let known = self.level_id(p) == Some(id);
        known.then(|| self.level.group(p.x as usize, p.y as usize))
    }
    fn level_id(&self, p: Position) -> Option<EntityId> {
        let n = self.n.min(Level::LARGEST);
        if !(0..n).contains(&p.x) || !(0..n).contains(&p.y) {
            return None;
        }
        self.level.ids[(p.x + n * p.y) as usize]
    }
    fn remove(&mut self, square: Rectangle) {
        match &mut self.uneven {
            Some(grid) => grid.remove_rect(square),
            None => self.level.remove(square),
        }
    }
    /// Goes on with a table of squares.
    fn grid(&mut self) -> &mut PumpkinGrid {
        let (n, level) = (self.n, &self.level);
        self.uneven.get_or_insert_with(|| {
            let mut grid = Box::<PumpkinGrid>::default();
            grid.reset(n);
            for (index, id) in level.ids.iter().enumerate().filter(|(_, id)| id.is_some()) {
                let (x, y) = (index % level.rows.len(), index / level.rows.len());
                grid.ids[index] = *id;
                grid.depth[index] = Some(level.depth);
                grid.groups[index] = Some(level.group(x, y));
            }
            grid.sq = pumpkin_squares(&grid.depth, n).0;
            grid
        })
    }
}

impl World {
    /// Merges a newly grown pumpkin with others.
    pub(super) fn add_pumpkin(&mut self, id: EntityId) -> Result<()> {
        let (position, depth) = {
            let entity = self
                .entity(id)
                .ok_or_else(|| Error("stale_entity".into()))?;
            (entity.position, entity.depth)
        };
        let n = self.size.height;
        if self.pumpkins.n != n {
            self.pumpkins.reset(n);
        }
        // One that is gone from its cell may still end growing.
        let stands = self.size.contains(position) && self.at(position).entity == Some(id);
        if stands && self.pumpkins.add(position, id, depth) {
            return Ok(());
        }
        self.add_uneven_pumpkin(id, position, depth)
    }
    #[cold]
    fn add_uneven_pumpkin(&mut self, id: EntityId, position: Position, depth: i32) -> Result<()> {
        if self.pumpkins.uneven.is_none() {
            // From here on the pumpkins have their numbers and orientations
            // themselves.
            for index in 0..self.pumpkins.level.ids.len() {
                if let Some(id) = self.pumpkins.level.ids[index]
                    && let Some(entity) = self.entity(id)
                {
                    let number = self.pumpkin_number(entity);
                    let orientation = self.orientation(entity);
                    let entity = self.entity_mut(id).expect("known entity");
                    entity.kind = Kind::Pumpkin { number };
                    entity.orientation = orientation;
                }
            }
        }
        let grid = self.pumpkins.grid();
        let selected = grid.add(position, id, depth);
        let first = grid.get_id(selected.minimum);
        let first = first.and_then(|first| self.entity(first));
        let Some(Kind::Pumpkin { number }) = first.map(|entity| entity.kind) else {
            return Err(Error("invalid_pumpkin_group".into()));
        };
        for p in selected.positions() {
            let id = self.pumpkins.grid().get_id(p);
            if let Some(entity) = id.and_then(|id| self.entity_mut(id)) {
                entity.kind = Kind::Pumpkin { number };
                entity.orientation = selected.orientation(p);
            }
        }
        Ok(())
    }
    /// The number of a pumpkin: that of the first in its square.
    pub(crate) fn pumpkin_number(&self, entity: &Entity) -> PumpkinNumber {
        let number = |entity: &Entity| match entity.kind {
            Kind::Pumpkin { number } => number,
            _ => PumpkinNumber::default(),
        };
        if self.pumpkins.uneven.is_none()
            && let Some(square) = self.pumpkins.group(entity.position, entity.id)
            && let Some(first) = self.pumpkins.level_id(square.minimum)
            && let Some(first) = self.entity(first)
        {
            return number(first);
        }
        number(entity)
    }
    /// The way an entity faces. Those of a merged pumpkin follow its edge.
    pub(crate) fn orientation(&self, entity: &Entity) -> Direction {
        if self.pumpkins.uneven.is_none()
            && matches!(entity.kind, Kind::Pumpkin { .. })
            && let Some(square) = self.pumpkins.group(entity.position, entity.id)
        {
            return square.orientation(entity.position);
        }
        entity.orientation
    }
    pub(crate) fn pumpkin_mesh(&self, entity: &Entity) -> i32 {
        let Some(group) = self.pumpkins.group(entity.position, entity.id) else {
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

    pub(super) fn remove_pumpkin_group(
        &mut self,
        id: EntityId,
        position: Position,
    ) -> Result<(i32, i32)> {
        let Some(rect) = self.pumpkins.group(position, id) else {
            self.remove_entity(position, true)?;
            return Ok((0, 0));
        };
        self.pumpkins.remove(rect);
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
}

impl Rectangle {
    /// The way the part of a merged pumpkin at `p` faces.
    fn orientation(self, p: Position) -> Direction {
        let [n, e, s, w] = [
            p.y < self.minimum.y + self.size,
            p.x < self.minimum.x + self.size,
            p.y > self.minimum.y,
            p.x > self.minimum.x,
        ];
        match [n, e, s, w].into_iter().filter(|v| *v).count() {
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
        }
    }
}

/// Grown pumpkins of any depth, on the grid or not.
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
    /// Adds a pumpkin and groups it into the largest square that contains it.
    ///
    /// The game sweeps an n-by-n DP once per possible square size and then
    /// scans every cell in row-major order. This computes the same table with
    /// the equivalent single-pass recurrence (largest same-depth square whose
    /// top-left corner is each cell) and scans only the cells whose square can
    /// contain the new pumpkin, in the same order, so the selection is identical.
    fn add(&mut self, position: Position, id: EntityId, depth: i32) -> Rectangle {
        let n = self.n;
        let largest = self.insert(position, id, depth);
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
                    if self.sq[(x + n * y) as usize] >= side && !self.overlaps(rect) {
                        selected = rect;
                        break 'search;
                    }
                }
            }
            side -= 1;
        }
        for p in selected.positions() {
            if let Some(id) = self.get_id(p) {
                self.set_group(p, id, selected);
            }
        }
        selected
    }
}

/// For each cell of an n-by-n board (row-major, `x + n * y`), the side of the
/// largest square whose top-left corner is that cell and whose cells all hold
/// pumpkins of one depth, plus the largest such side (at least 1).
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

#[cfg(test)]
mod tests {
    use super::*;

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
                    let id = EntityId::new(next_slot, 0);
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

    #[test]
    fn level_pumpkins_merge_as_the_table_says() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as i32
        };
        let mut squares = 0;
        for round in 0..300 {
            let n = [1, 2, 3, 6, 7, 12, 32, 63, 64][round % 9];
            let cells = (n * n) as usize;
            let mut grid = PumpkinGrid::default();
            grid.reset(n);
            let mut pumpkins = Pumpkins::default();
            pumpkins.reset(n);
            // Some boards fill up a part at a time, others anywhere.
            let near = 1 + next(n as usize);
            let from = [next((n - near + 1) as usize), next((n - near + 1) as usize)];
            for turn in 0..(3 * cells).min(3000) {
                let anywhere = round % 2 == 0;
                let p = if anywhere {
                    Position::new(next(n as usize), next(n as usize))
                } else {
                    Position::new(from[0] + next(near as usize), from[1] + next(near as usize))
                };
                if let Some(id) = grid.get_id(p) {
                    if next(20) > 0 {
                        continue;
                    }
                    let square = grid.get_group(p, id).unwrap();
                    assert_eq!(pumpkins.group(p, id), Some(square));
                    grid.remove_rect(square);
                    pumpkins.remove(square);
                } else {
                    let id = EntityId::new(turn, 1);
                    squares += usize::from(grid.add(p, id, 7).size > 0);
                    assert!(pumpkins.add(p, id, 7));
                    assert!(!pumpkins.add(p, EntityId::new(turn, 2), 7));
                    assert!(!pumpkins.add(p, id, 8));
                }
                if turn % 16 == 0 || cells < 100 {
                    for index in 0..cells {
                        let p = Position::new(index as i32 % n, index as i32 / n);
                        let id = grid.get_id(p);
                        assert_eq!(pumpkins.level_id(p), id);
                        if let Some(id) = id {
                            assert_eq!(pumpkins.group(p, id), grid.get_group(p, id));
                        }
                    }
                }
            }
            assert!(pumpkins.uneven.is_none());
            let table = pumpkins.grid();
            assert_eq!(table.ids, grid.ids);
            assert_eq!(table.depth, grid.depth);
            assert_eq!(table.sq, grid.sq);
            assert_eq!(table.groups, grid.groups);
        }
        assert!(squares > 10_000, "{squares} merged");
    }
}
