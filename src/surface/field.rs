//! A maze, or the grass that grows where one was, kept as one object.
//!
//! Scripts that farm mazes replace every cell of the farm thousands of times
//! and look at very few of them. A field stands for the entities of a square
//! of cells: it holds the random draws and the clock they were made with, and
//! `World::settle_fields` turns it into ordinary entities, exactly as they
//! would have been, before anything needs them. The common requests of such
//! scripts are answered from the field itself.
//!
//! Only runs without a time limit use fields, and only on dry, undug
//! grassland.
use super::*;
use crate::streams::{BufferedCrypto, RandomStream};
use std::sync::OnceLock;

/// `Cell::entity` of a cell of field `n` has slot `FIELDS + n`.
const FIELDS: usize = (u32::MAX - 256) as usize;
const MAXIMUM: usize = 64;
/// Grass among the plants that can be companions.
const GRASS: usize = 0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Free,
    Grass,
    Maze,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Field {
    state: State,
    corner: Position,
    size: i32,
    /// Cells that have left the grass: they have their own entity, or none.
    left: Vec<usize>,
    /// Grass: when it was planted, the draws of each cell from `various`,
    /// what the draws for its companions mean, and once one is asked for the
    /// companions as offset and plant (see `companion`).
    planted: Duration,
    draws: Vec<u8>,
    kinds: Vec<u8>,
    companions: OnceLock<Vec<u8>>,
    /// Maze: walls per cell in rows of `size`, and the treasure's cell and
    /// next cell.
    walls: Vec<u8>,
    treasure: Position,
    next: Position,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Fields {
    pub enabled: bool,
    live: usize,
    all: Vec<Field>,
}
impl Fields {
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }
}

/// How grass is planted: what its definition says, if fields can hold it.
#[derive(Clone, Copy)]
struct Grass {
    rotates: bool,
    goo: i32,
    deviation: f32,
    mean: f32,
}
impl Grass {
    /// Draws from `various` per cell.
    fn draws(self) -> usize {
        2 + usize::from(self.rotates)
    }
    fn time(self, sample: f64) -> Duration {
        Growth {
            random_factor: crate::numeric::growth_factor(sample, self.deviation),
            ..Growth::default()
        }
        .duration(self.mean, 1.0)
    }
}

impl World {
    /// The field that a cell's entity stands for.
    #[inline(always)]
    fn field(&self, id: EntityId) -> Option<&Field> {
        if id.slot() < FIELDS {
            return None;
        }
        self.fields.all.get(id.slot() - FIELDS)
    }
    #[inline(always)]
    pub(crate) fn is_field(id: EntityId) -> bool {
        id.slot() >= FIELDS
    }
    #[inline]
    pub(super) fn is_maze(&self, id: EntityId) -> bool {
        self.field(id)
            .is_some_and(|field| field.state == State::Maze)
    }
    /// The definition of whatever grows or stands at a cell.
    #[inline]
    pub(crate) fn entity_type(&self, position: Position) -> Option<u16> {
        let id = self.at(position).entity?;
        Some(match self.field(id) {
            None => self.entity(id)?.def_id,
            Some(field) if field.state == State::Grass => self.ids.grass,
            Some(field) if field.treasure == position => self.ids.treasure,
            Some(_) => self.ids.hedge,
        })
    }
    /// The walls around a cell of a field.
    #[inline]
    pub(super) fn field_walls(&self, id: EntityId, position: Position) -> [bool; 4] {
        match self.field(id) {
            Some(field) if field.state == State::Maze => field.walls_at(position),
            _ => [false; 4],
        }
    }
    /// The answer of `measure` at a cell of a field.
    pub(super) fn measure_field(&self, id: EntityId) -> Value {
        match self.field(id) {
            Some(field) if field.state == State::Maze => Value::Position(field.treasure),
            _ => Value::None,
        }
    }
    pub(super) fn field_companion(
        &self,
        id: EntityId,
        position: Position,
    ) -> Option<(u16, Position)> {
        let field = self.field(id)?;
        if field.state != State::Grass {
            return None;
        }
        let cell = (position.x - field.corner.x) * field.size + position.y - field.corner.y;
        Some(self.companion(position, field.companions()[cell as usize]))
    }
    /// Takes the grass at a cell out of its field.
    pub(super) fn leave_field(&mut self, id: EntityId, position: Position) {
        let index = self.size.index(position);
        self.cells[index].entity = None;
        let field = &mut self.fields.all[id.slot() - FIELDS];
        debug_assert_eq!(field.state, State::Grass);
        field.left.push(index);
    }
    fn claim_field(&mut self) -> Option<usize> {
        self.obstructed = true;
        if let Some(index) = self
            .fields
            .all
            .iter()
            .position(|field| field.state == State::Free)
        {
            return Some(index);
        }
        if self.fields.all.len() == MAXIMUM {
            return None;
        }
        self.fields.all.push(Field::default());
        Some(self.fields.all.len() - 1)
    }

    /// Whether the farm is one fields can be on.
    fn dry_grassland(&self) -> bool {
        self.fields.enabled
            && self.unbounded_goal
            && self.non_zero_depth_cells == 0
            && self.wet_cells == 0
            && !self.underground.generation.enabled
            && self.underground.chunk(0).is_some()
            && self.size.width >= 4
            && self.size.height >= 4
    }
    fn plain_grass(&self) -> Option<Grass> {
        let ids = &self.ids;
        let definition = &self.catalogue.entity_defs[ids.grass as usize];
        let grass = Grass {
            rotates: definition.random_rotation,
            goo: i32::try_from(definition.goo_mesh_count)
                .ok()?
                .wrapping_sub(1),
            deviation: definition.grow_time_deviation,
            mean: definition.grow_time_mean,
        };
        (definition.class == EntityClass::Growable
            && definition.can_have_companion
            && ![ids.bush, ids.carrot, ids.tree].contains(&ids.grass)
            && grass.goo >= 0
            && (0.0..=1.0).contains(&grass.deviation)
            && grass.mean > 0.0
            && grass.time(0.0).0 > 0)
            .then_some(grass)
    }

    /// Harvests a cell of a maze field.
    pub(super) fn harvest_field(&mut self, id: EntityId, position: Position) -> Result<()> {
        let index = id.slot() - FIELDS;
        let field = &self.fields.all[index];
        let size = field.size;
        let treasure = field.treasure == position;
        #[cfg(feature = "ordinary-farm")]
        if treasure && size == self.size.width {
            self.controller_events.achievement("TREASURE_HUNTER");
        }
        let entity = treasure.then(|| field.entity(id, position, self.ids));
        self.raze_field(index)?;
        if let Some(entity) = entity {
            let definition = self.def(entity.def_id);
            if let Some(drop) = definition.drop_item {
                let amount = definition.drop_amount
                    * size as f64
                    * size as f64
                    * self.snapshot_yield_factor(&entity)?;
                self.collect_single(drop, amount)?;
            }
        }
        Ok(())
    }
    /// Replaces a maze field with grass.
    fn raze_field(&mut self, index: usize) -> Result<()> {
        let grass = self.plain_grass();
        let (
            Some(grass),
            true,
            WorldRandoms {
                various: RandomStream::Crypto(various),
                poly: RandomStream::Crypto(poly),
                ..
            },
        ) = (grass, self.wet_cells == 0, &mut self.random)
        else {
            let field = &self.fields.all[index];
            let (corner, size) = (field.corner, field.size);
            self.settle_fields()?;
            return self.remove_maze(corner, size);
        };
        let field = &mut self.fields.all[index];
        field.state = State::Grass;
        field.planted = self.clock.now;
        field.left.clear();
        field.draws.clear();
        field.kinds.clear();
        field.companions.take();
        let cells = (field.size * field.size) as usize;
        let draws = grass.draws();
        field.draws.reserve(cells * draws * 4);
        let kinds = &mut field.kinds;
        let mut choose = |poly: &mut BufferedCrypto, count| {
            self.companions.choose_many(poly, GRASS, count, kinds)
        };
        let mut done = 0;
        while done < cells {
            // Whole cells whose draws from `various` are buffered. Until
            // those run out only `poly` can refill.
            let run = (various.buffered().len() / (4 * draws)).min(cells - done);
            if run > 0 {
                let bytes = run * draws * 4;
                field.draws.extend_from_slice(&various.buffered()[..bytes]);
                various.consume(bytes);
                choose(poly, run)?;
                done += run;
            } else {
                for _ in 1..draws {
                    let word = various.next_word().map_err(stream_error)?;
                    field.draws.extend_from_slice(&word.to_le_bytes());
                }
                choose(poly, 1)?;
                let word = various.next_word().map_err(stream_error)?;
                field.draws.extend_from_slice(&word.to_le_bytes());
                done += 1;
            }
        }
        // Less random growth takes less time, so the least draw ends first.
        let least = field
            .draws
            .chunks_exact(4 * draws)
            .map(|cell| word_at(cell, draws - 1) & 0x7fff_ffff)
            .min()
            .unwrap_or(0);
        let time = grass.time(BufferedCrypto::double_of(least));
        self.clock.hold(index as u32, time);
        Ok(())
    }

    /// Makes the carved maze a field, if its square is all plain grass.
    pub(super) fn field_maze(
        &mut self,
        corner: Position,
        size: i32,
        walls: &[u8],
        treasure: usize,
    ) -> Result<bool> {
        if !self.dry_grassland() || self.plain_grass().is_none() {
            return Ok(false);
        }
        let (hedge, chest) = (self.def(self.ids.hedge), self.def(self.ids.treasure));
        if hedge.class != EntityClass::Hedge
            || hedge.random_rotation
            || chest.class != EntityClass::Treasure
            || chest.random_rotation
            || self.ids.hedge == self.ids.treasure
        {
            return Ok(false);
        }
        let square = Rectangle {
            minimum: corner,
            size: size - 1,
        };
        // The grass of the last maze here is one field, except where cells
        // have left it.
        let known = self.fields.all.iter().position(|field| {
            field.state == State::Grass && field.corner == corner && field.size == size
        });
        let index = if let Some(index) = known {
            for position in 0..self.fields.all[index].left.len() {
                let cell = self.fields.all[index].left[position];
                if !self.plain_cell(cell) {
                    return Ok(false);
                }
            }
            for position in 0..self.fields.all[index].left.len() {
                let cell = self.fields.all[index].left[position];
                self.empty_cell(cell);
                self.cells[cell].entity = Some(field_id(index));
            }
            self.clock.release(index as u32);
            index
        } else {
            if square
                .positions()
                .any(|position| !self.plain_cell(self.size.index(position)))
            {
                return Ok(false);
            }
            let Some(index) = self.claim_field() else {
                return Ok(false);
            };
            self.fields.live += 1;
            for position in square.positions() {
                let cell = self.size.index(position);
                self.empty_cell(cell);
                self.cells[cell].entity = Some(field_id(index));
            }
            index
        };
        let treasure = Position::new(
            treasure as i32 % size + corner.x,
            treasure as i32 / size + corner.y,
        );
        let next = self.choose_treasure_position(treasure, corner, size)?;
        let field = &mut self.fields.all[index];
        field.state = State::Maze;
        field.corner = corner;
        field.size = size;
        field.left.clear();
        field.walls.clear();
        field.walls.extend_from_slice(walls);
        field.treasure = treasure;
        field.next = next;
        Ok(true)
    }
    /// Whether a cell outside every field may become part of a maze field.
    fn plain_cell(&self, index: usize) -> bool {
        let cell = &self.cells[index];
        cell.depth == 0
            && cell.ground == Name::GRASSLAND
            && self
                .grassland
                .as_ref()
                .is_some_and(|ground| ground.max_hardness == cell.hardness)
            && cell.entity.is_none_or(|id| {
                !Self::is_field(id)
                    && self
                        .entity(id)
                        .is_some_and(|entity| matches!(entity.kind, Kind::Generic))
            })
    }
    fn empty_cell(&mut self, index: usize) {
        if let Some(id) = self.cells[index].entity.take()
            && let Some(mut entity) = self.entities[id.slot()].value.take()
        {
            if let Some(growth) = entity.growth.as_mut() {
                growth.stop(&mut self.clock);
            }
            self.free_entities.push(id.slot());
        }
    }

    /// Turns every field into ordinary entities.
    #[inline]
    pub fn settle_fields(&mut self) -> Result<()> {
        if self.fields.live == 0 {
            return Ok(());
        }
        self.settle_all()
    }
    #[cold]
    fn settle_all(&mut self) -> Result<()> {
        // Timers join the clock in the order they were made in.
        while let Some(index) = self.clock.last_held() {
            self.settle_grass(index as usize)?;
        }
        for index in 0..self.fields.all.len() {
            if self.fields.all[index].state == State::Maze {
                self.settle_maze(index);
            }
        }
        debug_assert_eq!(self.fields.live, 0);
        Ok(())
    }
    fn take_field(&mut self, index: usize) -> Field {
        self.fields.live -= 1;
        std::mem::take(&mut self.fields.all[index])
    }
    fn settle_grass(&mut self, index: usize) -> Result<()> {
        let field = self.take_field(index);
        let grass = self
            .plain_grass()
            .ok_or_else(|| Error("grass changed".into()))?;
        let draws = grass.draws();
        let mut timers = vec![];
        let square = Rectangle {
            minimum: field.corner,
            size: field.size - 1,
        };
        for (cell, position) in square.positions().enumerate() {
            let place = self.size.index(position);
            if self.cells[place].entity != Some(field_id(index)) {
                continue;
            }
            let words = &field.draws[cell * draws * 4..][..draws * 4];
            let double = |word: usize| BufferedCrypto::double_of(word_at(words, word));
            let orientation = if grass.rotates {
                Direction::ALL[crate::numeric::mono_i32(double(0) * 4.0) as usize]
            } else {
                Direction::South
            };
            let mut growth = Growth {
                goo_index: crate::numeric::mono_i32(double(draws - 2) * grass.goo as f64),
                grow_start: field.planted,
                random_factor: crate::numeric::growth_factor(double(draws - 1), grass.deviation),
                ..Growth::default()
            };
            growth.grow_time = growth.duration(grass.mean, 1.0);
            let time = field.planted + growth.grow_time;
            let companion = self.companion(position, field.companions()[cell]);
            let id = self.allocate_entity(position, self.ids.grass, 0, Kind::Generic, true);
            let entity = self.allocated_mut(id);
            entity.orientation = orientation;
            entity.companion = Some(companion);
            entity.pending_timers = 1;
            entity.growth = Some(growth);
            timers.push((time, Event::Grow(id)));
        }
        let ids: Vec<_> = timers.iter().map(|(_, event)| event.clone()).collect();
        let timers = self.clock.settle(index as u32, timers);
        for (event, timer) in ids.into_iter().zip(timers) {
            if let Event::Grow(id) = event
                && let Some(growth) = self.allocated_mut(id).growth.as_mut()
            {
                growth.timer = Some(timer);
            }
        }
        self.recycle_field(index, field);
        Ok(())
    }
    fn settle_maze(&mut self, index: usize) {
        let field = self.take_field(index);
        let square = Rectangle {
            minimum: field.corner,
            size: field.size - 1,
        };
        for position in square.positions() {
            let entity = field.entity(field_id(index), position, self.ids);
            self.allocate_entity(position, entity.def_id, 0, entity.kind, false);
        }
        self.saw_treasure(field.corner, field.treasure);
        self.recycle_field(index, field);
    }
    /// Keeps the allocations of a field for the next one.
    fn recycle_field(&mut self, index: usize, mut field: Field) {
        field.state = State::Free;
        self.fields.all[index] = field;
    }
}

fn field_id(index: usize) -> EntityId {
    EntityId::new(FIELDS + index, 0)
}
#[inline(always)]
fn word_at(bytes: &[u8], index: usize) -> u32 {
    let word: &[u8; 4] = bytes[4 * index..][..4].try_into().unwrap();
    u32::from_le_bytes(*word)
}

impl Field {
    /// The companions of all cells.
    fn companions(&self) -> &[u8] {
        let codes = || companion::codes(&self.kinds, GRASS).collect();
        self.companions.get_or_init(codes)
    }
    fn walls_at(&self, position: Position) -> [bool; 4] {
        let cell = (position.x - self.corner.x) + (position.y - self.corner.y) * self.size;
        let bits = self.walls[cell as usize];
        [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0]
    }
    /// The hedge or treasure at a cell of this maze.
    fn entity(&self, id: EntityId, position: Position, ids: CachedIds) -> Entity {
        let (corner, size) = (self.corner, self.size);
        let walls = self.walls_at(position);
        let treasure = position == self.treasure;
        Entity {
            id,
            def_id: if treasure { ids.treasure } else { ids.hedge },
            position,
            depth: 0,
            orientation: Direction::South,
            growth: None,
            companion: None,
            kind: if treasure {
                Kind::Treasure {
                    walls,
                    corner,
                    size,
                    factor: 1,
                    next: self.next,
                    repositioning: false,
                }
            } else {
                Kind::Hedge {
                    walls,
                    corner,
                    size,
                }
            },
            removed: false,
            pending_timers: 0,
        }
    }
}
