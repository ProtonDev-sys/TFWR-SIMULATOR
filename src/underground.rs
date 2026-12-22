//! Layered terrain storage. Presence is independent of the retained ground data:
//! clearing a block deliberately does not erase its material or puzzle metadata.
use crate::{
    assets::{Catalogue, GroundDef},
    farm::{Error, Result},
    name::Name,
    random::MonoRandom,
    world::{Position, Size},
};
use std::collections::{BTreeMap, VecDeque};

pub const CHUNK_DEPTH: i32 = 16;
#[cfg(test)]
mod identity_tests {
    use super::Ground;
    #[test]
    fn petrified_cached_faces_are_distinct_and_interiors_reuse_the_asset() {
        let mut ground = Ground::default();
        ground.set_petrified_identity(3, 0, 0, 0);
        let small = ground.managed_variant;
        ground.set_petrified_identity(5, 0, 0, 0);
        let large = ground.managed_variant;
        assert_ne!(small, large);
        assert_ne!(small, 0);
        assert_ne!(large, 0);
        ground.set_petrified_identity(3, 0, 0, 1);
        assert_ne!(small, ground.managed_variant);
        ground.set_petrified_identity(3, 1, 1, 1);
        assert_eq!(ground.managed_variant, 0);
        ground.set_petrified_identity(5, 2, 2, 2);
        assert_eq!(ground.managed_variant, 0);
    }
}
pub mod features;
pub mod generate;
pub mod verify;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}
impl Point {
    pub const fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }
    pub const fn column(self) -> Position {
        Position::new(self.x, self.y)
    }
    pub fn offset(self, p: Self) -> Self {
        Self::new(
            self.x.wrapping_add(p.x),
            self.y.wrapping_add(p.y),
            self.z.wrapping_add(p.z),
        )
    }
    pub fn minus(self, p: Self) -> Self {
        Self::new(
            self.x.wrapping_sub(p.x),
            self.y.wrapping_sub(p.y),
            self.z.wrapping_sub(p.z),
        )
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub min: Point,
    pub max: Point,
}
impl Bounds {
    pub fn new(min: Point, max: Point) -> Self {
        Self { min, max }
    }
    pub fn from_size(min: Point, size: Point) -> Self {
        Self::new(min, min.offset(size))
    }
    pub fn point(p: Point) -> Self {
        Self::from_size(p, Point::new(1, 1, 1))
    }
    pub fn reverse() -> Self {
        Self::new(
            Point::new(i32::MAX, i32::MAX, i32::MAX),
            Point::new(i32::MIN, i32::MIN, i32::MIN),
        )
    }
    pub fn size(self) -> Point {
        self.max.minus(self.min)
    }
    pub fn contains(self, p: Point) -> bool {
        self.min.x <= p.x
            && p.x < self.max.x
            && self.min.y <= p.y
            && p.y < self.max.y
            && self.min.z <= p.z
            && p.z < self.max.z
    }
    pub fn overlaps(self, b: Self) -> bool {
        self.min.x < b.max.x
            && self.max.x > b.min.x
            && self.min.y < b.max.y
            && self.max.y > b.min.y
            && self.min.z < b.max.z
            && self.max.z > b.min.z
    }
    pub fn encapsulate(&mut self, p: Point) {
        self.min = Point::new(
            self.min.x.min(p.x),
            self.min.y.min(p.y),
            self.min.z.min(p.z),
        );
        self.max = Point::new(
            self.max.x.max(p.x.wrapping_add(1)),
            self.max.y.max(p.y.wrapping_add(1)),
            self.max.z.max(p.z.wrapping_add(1)),
        );
    }
    pub fn shift(&mut self, p: Point) {
        self.min = self.min.offset(p);
        self.max = self.max.offset(p);
    }
}

/// Cloned GroundSOs compare by their catalogue name in the scripting language;
/// controller behavior still distinguishes these native runtime variants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Variant {
    #[default]
    Original,
    Mushroom {
        stratum: u8,
        kind: u8,
    },
    DynamiteDud,
    Soot(u8),
    TreasureCleared,
    TreasureBroken,
}
pub const GROUND_FLAG_AUTODESTROY: u8 = 1;
pub const GROUND_FLAG_PUSHABLE: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ground {
    pub name: Name,
    pub hardness: i32,
    pub stability: i32,
    pub variant: Variant,
    /// Identity of a controller's cached managed GroundSO clone. This remains
    /// separate from behavior: the original MushroomGroundSO also has 0/0 fields.
    pub managed_variant: u32,
    pub flags: u8,
}
impl Ground {
    pub fn new(def: &GroundDef) -> Self {
        let mut flags = 0u8;
        if def.autodestroy_when_dug_beside {
            flags |= GROUND_FLAG_AUTODESTROY;
        }
        if def.is_pushable {
            flags |= GROUND_FLAG_PUSHABLE;
        }
        Self {
            name: def.key,
            hardness: def.max_hardness,
            stability: def.stability,
            variant: if def.is_mushroom {
                Variant::Mushroom {
                    stratum: 0,
                    kind: 0,
                }
            } else {
                Variant::Original
            },
            managed_variant: 0,
            flags,
        }
    }
    #[inline]
    pub fn autodestroy(&self) -> bool {
        self.flags & GROUND_FLAG_AUTODESTROY != 0
    }
    #[inline]
    pub fn pushable(&self) -> bool {
        self.flags & GROUND_FLAG_PUSHABLE != 0
    }
    pub fn named(catalogue: &Catalogue, name: Name) -> Result<Self> {
        catalogue
            .ground(name)
            .map(Self::new)
            .ok_or_else(|| Error(format!("unknown_ground:{name}")))
    }
    #[inline]
    pub fn is(&self, name: Name) -> bool {
        self.name == name
    }
    pub fn set_variant(&mut self, variant: Variant) {
        self.managed_variant = match variant {
            Variant::Original => 0,
            Variant::Mushroom { stratum, kind } => 1 + u32::from(stratum) * 6 + u32::from(kind),
            Variant::DynamiteDud => 61,
            Variant::Soot(count) => 62 + u32::from(count),
            Variant::TreasureCleared => 72,
            Variant::TreasureBroken => 73,
        };
        self.variant = variant;
    }
    /// The game's feature caches decorated 3/5-cube grounds by size and local
    /// coordinates. Interior cells reuse the original asset; all faces clone it.
    pub fn set_petrified_identity(&mut self, size: i32, x: i32, y: i32, z: i32) {
        self.managed_variant =
            if x == 0 || y == 0 || z == 0 || x == size - 1 || y == size - 1 || z == size - 1 {
                0x10000 | ((size as u32) << 9) | ((x as u32) << 6) | ((y as u32) << 3) | z as u32
            } else {
                0
            };
    }
}
#[derive(Clone, Debug)]
pub struct GeneratedFeature {
    pub name: String,
    pub kind: String,
    pub bounds: Vec<Bounds>,
}
impl GeneratedFeature {
    pub fn contains(&self, p: Point) -> bool {
        self.bounds.iter().any(|b| b.contains(p))
    }
    pub fn overlaps(&self, b: Bounds) -> bool {
        self.bounds.iter().any(|a| a.overlaps(b))
    }
}
#[derive(Clone)]
pub struct Chunk {
    pub starting_depth: i32,
    pub random: Option<MonoRandom>,
    pub tiles: Vec<Ground>,
    pub presence: Option<Vec<u64>>,
    pub features: Vec<GeneratedFeature>,
    pub ore_cache: BTreeMap<String, Vec<Point>>,
}
impl Chunk {
    pub fn new(index: i32, size: Size) -> Self {
        Self {
            starting_depth: index.wrapping_mul(16),
            random: None,
            tiles: vec![Ground::default(); size.width as usize * size.height as usize * 16],
            presence: None,
            features: vec![],
            ore_cache: BTreeMap::new(),
        }
    }
    pub fn empty(index: i32, size: Size, ground: Name) -> Self {
        let mut chunk = Self::new(index, size);
        for tile in &mut chunk.tiles {
            tile.name = ground;
        }
        chunk.initialize_presence(false);
        chunk
    }
    /// Where a block is in `tiles`, which has the blocks of a column in a row.
    #[inline]
    pub fn index(&self, p: Point, size: Size) -> usize {
        let columns = size.width * size.height;
        let column = p.x + size.width * p.y;
        let layer = p.z - self.starting_depth;
        if (0..columns).contains(&column) && (0..CHUNK_DEPTH).contains(&layer) {
            (column * CHUNK_DEPTH + layer) as usize
        } else {
            Self::numbered(column + columns * layer, size)
        }
    }
    /// Where the block with this number is. The game numbers blocks layer by
    /// layer, so that points beside the farm have the numbers of others.
    #[cold]
    pub fn numbered(number: i32, size: Size) -> usize {
        let columns = size.width * size.height;
        if (0..columns * CHUNK_DEPTH).contains(&number) {
            (number % columns * CHUNK_DEPTH + number / columns) as usize
        } else {
            number as usize
        }
    }
    /// The blocks of a column, from the top.
    #[inline]
    pub fn column(&self, p: Position, size: Size) -> &[Ground] {
        let start = size.index(p) * CHUNK_DEPTH as usize;
        &self.tiles[start..start + CHUNK_DEPTH as usize]
    }
    pub fn at(&self, p: Point, size: Size) -> &Ground {
        &self.tiles[self.index(p, size)]
    }
    pub fn at_mut(&mut self, p: Point, size: Size) -> &mut Ground {
        let index = self.index(p, size);
        &mut self.tiles[index]
    }
    pub fn initialize_presence(&mut self, present: bool) {
        let mut bits = vec![if present { u64::MAX } else { 0 }; self.tiles.len().div_ceil(64)];
        if present && !self.tiles.len().is_multiple_of(64) {
            let last = bits.len() - 1;
            bits[last] = (1_u64 << (self.tiles.len() % 64)) - 1;
        }
        self.presence = Some(bits);
    }
    pub fn present_index(&self, index: usize) -> bool {
        self.presence
            .as_ref()
            .map_or(self.tiles[index].name != Name::NONE, |bits| {
                bits[index / 64] & (1 << (index % 64)) != 0
            })
    }
    pub fn present(&self, p: Point, size: Size) -> bool {
        self.present_index(self.index(p, size))
    }
    pub fn set_present_index(&mut self, index: usize, present: bool) {
        if self.presence.is_none() {
            let mut bits = vec![0; self.tiles.len().div_ceil(64)];
            for (i, tile) in self.tiles.iter().enumerate() {
                if tile.name != Name::NONE {
                    bits[i / 64] |= 1 << (i % 64);
                }
            }
            self.presence = Some(bits);
        }
        let bits = self.presence.as_mut().unwrap();
        if present {
            bits[index / 64] |= 1 << (index % 64);
        } else {
            bits[index / 64] &= !(1 << (index % 64));
        }
    }
    pub fn set_present(&mut self, p: Point, size: Size, present: bool) {
        let index = self.index(p, size);
        self.set_present_index(index, present);
    }
    pub fn is_empty(&self) -> bool {
        self.presence
            .as_ref()
            .is_none_or(|bits| bits.iter().all(|&n| n == 0))
    }
    /// Native GroundData's copy constructor deliberately omits RNG and ore cache.
    pub fn copy_native(&self) -> Self {
        let mut copy = self.clone();
        copy.random = None;
        copy.ore_cache.clear();
        copy
    }
    /// Native CopyTo retains destination RNG and merges source ore keys.
    pub fn copy_to_native(&self, other: &mut Self) {
        other.starting_depth = self.starting_depth;
        other.tiles.clone_from(&self.tiles);
        other.presence.clone_from(&self.presence);
        other.features.clone_from(&self.features);
        for (name, ores) in &self.ore_cache {
            other.ore_cache.insert(name.clone(), ores.clone());
        }
    }
}

#[derive(Clone)]
pub struct Terrain {
    pub size: Size,
    pub chunks: VecDeque<Option<Chunk>>,
    pub start_chunk: i32,
    pub longest_observed_chunks: usize,
    pub dirty: Vec<bool>,
    /// For columns whose cell has what lies at its depth: whether that is
    /// destroyed when something is dug beside it.
    pub(crate) settled: Vec<Option<bool>>,
    /// Whether any block may be a variant of its ground.
    pub(crate) varied: bool,
    pub loop_start: i32,
    pub maximum_uncovered_depth: i32,
    pub default_ground: Ground,
    pub generation: generate::Generation,
}
impl Terrain {
    pub fn new(size: Size) -> Self {
        Self {
            size,
            chunks: VecDeque::new(),
            start_chunk: 0,
            longest_observed_chunks: 0,
            dirty: vec![false; size.width as usize * size.height as usize],
            settled: vec![None; size.width as usize * size.height as usize],
            varied: false,
            loop_start: 0,
            maximum_uncovered_depth: 0,
            default_ground: Ground::default(),
            generation: generate::Generation::normal(),
        }
    }
    pub fn range(&self) -> (i32, usize) {
        (self.start_chunk, self.chunks.len())
    }
    pub fn chunk(&self, depth: i32) -> Option<&Chunk> {
        self.chunks
            .get((depth.div_euclid(16) - self.start_chunk) as usize)?
            .as_ref()
    }
    pub fn chunk_mut(&mut self, depth: i32) -> Option<&mut Chunk> {
        self.chunks
            .get_mut((depth.div_euclid(16) - self.start_chunk) as usize)?
            .as_mut()
    }
    pub fn at(&self, p: Point) -> &Ground {
        self.chunk(p.z)
            .map_or(&self.default_ground, |c| c.at(p, self.size))
    }
    pub fn at_mut_existing(&mut self, p: Point) -> &mut Ground {
        let size = self.size;
        if self.chunk(p.z).is_some() {
            self.chunk_mut(p.z).unwrap().at_mut(p, size)
        } else {
            &mut self.default_ground
        }
    }
    pub fn existing(&self, p: Point) -> Option<&Ground> {
        if !self.size.contains(p.column()) {
            return None;
        }
        let chunk = self.chunk(p.z)?;
        chunk.present(p, self.size).then(|| chunk.at(p, self.size))
    }
    pub fn mark_changed(&mut self, p: Position) {
        if self.size.contains(p) {
            let index = self.size.index(p);
            self.dirty[index] = true;
            self.settled[index] = None;
        }
    }
    pub fn set_chunk(&mut self, index: i32, chunk: Chunk, trim: bool) {
        if index < self.start_chunk {
            for _ in index..self.start_chunk {
                self.chunks.push_front(None);
            }
            self.start_chunk = index;
        }
        while index >= self.start_chunk + self.chunks.len() as i32 {
            self.chunks.push_back(None);
        }
        self.varied = self.varied || chunk.tiles.iter().any(|tile| tile.managed_variant != 0);
        self.chunks[(index - self.start_chunk) as usize] = Some(chunk);
        if self.chunks.len() > self.longest_observed_chunks {
            if trim {
                self.trim_empty_top();
            }
            self.longest_observed_chunks = self.longest_observed_chunks.max(self.chunks.len());
        }
        self.dirty.fill(true);
        self.settled.fill(None);
    }
    pub fn trim_empty_top(&mut self) {
        while self
            .chunks
            .front()
            .is_some_and(|c| c.as_ref().is_none_or(Chunk::is_empty))
        {
            self.chunks.pop_front();
            self.start_chunk += 1;
        }
    }
    pub fn prepend_empty_to(&mut self, index: i32) {
        for i in (index..self.start_chunk).rev() {
            self.set_chunk(i, Chunk::empty(i, self.size, Name::DIRT), false);
        }
    }
    pub fn copy_native(&self) -> Self {
        Self {
            size: self.size,
            chunks: self
                .chunks
                .iter()
                .map(|c| c.as_ref().map(Chunk::copy_native))
                .collect(),
            start_chunk: self.start_chunk,
            longest_observed_chunks: self.longest_observed_chunks,
            dirty: self.dirty.clone(),
            settled: self.settled.clone(),
            varied: self.varied,
            loop_start: 0,
            maximum_uncovered_depth: self.maximum_uncovered_depth,
            default_ground: self.default_ground,
            generation: self.generation.clone(),
        }
    }
}

pub fn overlaps(
    features: &[GeneratedFeature],
    bounds: Bounds,
    filter: impl Fn(&GeneratedFeature) -> bool,
) -> bool {
    features.iter().any(|f| filter(f) && f.overlaps(bounds))
}
/// The exact-size early return and at-least-one attempt preserve native quirks.
pub fn place_randomly(
    random: &mut MonoRandom,
    features: &[GeneratedFeature],
    size: Point,
    space: Bounds,
    attempts: i32,
    filter: impl Fn(&GeneratedFeature) -> bool,
) -> Result<Option<Bounds>> {
    let room = space.size();
    if room.x < size.x || room.y < size.y || room.z < size.z {
        return Ok(None);
    }
    if room == size {
        return Ok(overlaps(features, Bounds::default(), &filter).then_some(Bounds::default()));
    }
    let remaining = room.minus(size);
    for _ in 0..attempts.max(1) {
        let offset = Point::new(
            random
                .between(0, remaining.x + 1)
                .map_err(|_| Error("ArgumentOutOfRangeException".into()))?,
            random
                .between(0, remaining.y + 1)
                .map_err(|_| Error("ArgumentOutOfRangeException".into()))?,
            random
                .between(0, remaining.z + 1)
                .map_err(|_| Error("ArgumentOutOfRangeException".into()))?,
        );
        let bounds = Bounds::from_size(space.min.offset(offset), size);
        if !overlaps(features, bounds, &filter) {
            return Ok(Some(bounds));
        }
    }
    Ok(None)
}
