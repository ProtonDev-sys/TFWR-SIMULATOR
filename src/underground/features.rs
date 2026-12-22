//! Deterministic feature generation; all random draws belong to engine streams.
use super::*;
use crate::{
    assets::{FeatureDef, Record},
    farm::{Math, Unlocks},
    mining::{Controllers, Pyramid, pyramid_height},
    numeric::round_even,
};
use std::collections::BTreeSet;

pub trait Noise {
    fn evaluate2(&self, seed: i32, x: f64, y: f64) -> Result<f64>;
    fn evaluate3(&self, seed: i32, x: f64, y: f64, z: f64) -> Result<f64>;
    /// `evaluate3` at the depths of a chunk's column.
    fn column(&self, seed: i32, x: f64, y: f64, z: [f64; 16]) -> Result<[f64; 16]> {
        let mut column = z;
        for value in &mut column {
            *value = self.evaluate3(seed, x, y, *value)?;
        }
        Ok(column)
    }
}
pub struct UnavailableNoise;
impl Noise for UnavailableNoise {
    fn evaluate2(&self, _: i32, _: f64, _: f64) -> Result<f64> {
        Err(Error("exact_noise_unavailable".into()))
    }
    fn evaluate3(&self, _: i32, _: f64, _: f64, _: f64) -> Result<f64> {
        Err(Error("exact_noise_unavailable".into()))
    }
}
#[derive(Default)]
pub struct CachedNoise(std::cell::RefCell<BTreeMap<i32, crate::opensimplex::OpenSimplexNoise>>);
impl Noise for CachedNoise {
    fn evaluate2(&self, seed: i32, x: f64, y: f64) -> Result<f64> {
        self.0
            .borrow_mut()
            .entry(seed)
            .or_insert_with(|| crate::opensimplex::OpenSimplexNoise::new(seed as i64))
            .evaluate2(x, y)
            .map_err(|_| Error("IndexOutOfRangeException".into()))
    }
    fn evaluate3(&self, seed: i32, x: f64, y: f64, z: f64) -> Result<f64> {
        self.0
            .borrow_mut()
            .entry(seed)
            .or_insert_with(|| crate::opensimplex::OpenSimplexNoise::new(seed as i64))
            .evaluate3(x, y, z)
            .map_err(|_| Error("IndexOutOfRangeException".into()))
    }
    fn column(&self, seed: i32, x: f64, y: f64, mut z: [f64; 16]) -> Result<[f64; 16]> {
        let mut noises = self.0.borrow_mut();
        let noise = noises
            .entry(seed)
            .or_insert_with(|| crate::opensimplex::OpenSimplexNoise::new(seed as i64));
        for part in z.as_chunks_mut::<8>().0 {
            *part = noise
                .evaluate3_column(x, y, part)
                .map_err(|_| Error("IndexOutOfRangeException".into()))?;
        }
        Ok(z)
    }
}
pub struct Context<'a> {
    pub catalogue: &'a Catalogue,
    pub unlocks: &'a Unlocks,
    pub math: &'a dyn Math,
    pub noise: &'a dyn Noise,
    pub size: Size,
    pub chunk: &'a mut Chunk,
    pub controllers: &'a mut Controllers,
    pub random: MonoRandom,
    pub loop_start_depth: i32,
    pub pretend_depth: Option<i32>,
}
fn asset<T>(r: std::result::Result<T, crate::assets::AssetError>) -> Result<T> {
    r.map_err(|e| Error(e.to_string()))
}
impl Context<'_> {
    fn material(&self, name: Name) -> Result<Ground> {
        Ground::named(self.catalogue, name)
    }
    pub(super) fn int(&self, r: &Record, k: &str) -> Result<i32> {
        asset(r.integer(k))
    }
    fn single(&self, r: &Record, k: &str) -> Result<f64> {
        Ok(asset(r.single(k))? as f64)
    }
    fn point(&self, r: &Record, k: &str) -> Result<Point> {
        let r = asset(r.object(k))?;
        Ok(Point::new(
            self.int(&r, "x")?,
            self.int(&r, "y")?,
            self.int(&r, "z")?,
        ))
    }
    fn ground(&self, r: &Record, k: &str) -> Result<Ground> {
        let id = asset(r.reference(k))?.ok_or_else(|| Error("NullReferenceException".into()))?;
        let def = self
            .catalogue
            .grounds
            .values()
            .find(|g| g.record.id() == id)
            .ok_or_else(|| Error(format!("unknown_ground_asset:{id}")))?;
        Ok(Ground::new(def))
    }
    fn draw(&mut self, min: i32, max: i32) -> Result<i32> {
        self.random
            .between(min, max)
            .map_err(|_| Error("ArgumentOutOfRangeException".into()))
    }
    fn fill(&mut self, bounds: Bounds, ground: &Ground) -> Result<()> {
        for x in bounds.min.x..bounds.max.x {
            for y in bounds.min.y..bounds.max.y {
                for z in bounds.min.z..bounds.max.z {
                    self.put(Point::new(x, y, z), *ground)?;
                }
            }
        }
        Ok(())
    }
    fn put(&mut self, p: Point, g: Ground) -> Result<()> {
        let index = self.chunk.index(p, self.size);
        let target = self
            .chunk
            .tiles
            .get_mut(index)
            .ok_or_else(|| Error("IndexOutOfRangeException".into()))?;
        *target = g;
        Ok(())
    }
    fn place(
        &mut self,
        size: Point,
        attempts: i32,
        filter: impl Fn(&GeneratedFeature) -> bool,
    ) -> Result<Option<Bounds>> {
        place_randomly(
            &mut self.random,
            &self.chunk.features,
            size,
            Bounds::new(
                Point::new(0, 0, self.chunk.starting_depth),
                Point::new(
                    self.size.width,
                    self.size.height,
                    self.chunk.starting_depth + 16,
                ),
            ),
            attempts,
            filter,
        )
    }
    pub fn generate(&mut self, feature: &FeatureDef) -> Result<Option<Vec<Bounds>>> {
        let r = &feature.record;
        let start = self.chunk.starting_depth;
        match feature.kind.rsplit('.').next().unwrap_or(&feature.kind) {
            "BlockFeature" => {
                let low = self.point(r, "sizeMin")?;
                let high = self.point(r, "sizeMax")?;
                let size = Point::new(
                    self.draw(low.x, high.x + 1)?,
                    self.draw(low.y, high.y + 1)?,
                    self.draw(low.z, high.z + 1)?,
                );
                let origin = Point::new(
                    self.draw(0, self.size.width - size.x)?,
                    self.draw(0, self.size.height - size.y)?,
                    self.draw(start, start + 16 - size.z)?,
                );
                let bounds = Bounds::from_size(origin, size);
                if overlaps(&self.chunk.features, bounds, |_| true) {
                    return Ok(None);
                }
                self.fill(bounds, &self.ground(r, "ground")?)?;
                Ok(Some(vec![bounds]))
            }
            "FullSizeFeature" => {
                let size = Point::new(
                    self.size.width,
                    self.size.height,
                    self.draw(self.int(r, "heightMin")?, self.int(r, "heightMax")? + 1)?,
                );
                let bounds = Bounds::from_size(Point::new(0, 0, start), size);
                if overlaps(&self.chunk.features, bounds, |_| true) {
                    return Ok(None);
                }
                self.fill(bounds, &self.ground(r, "ground")?)?;
                Ok(Some(vec![bounds]))
            }
            "SweeperStratumFeature" => {
                let Some(bounds) = self.place(
                    Point::new(self.size.width, self.size.height, 2),
                    100,
                    reserve_stratum,
                )?
                else {
                    return Ok(None);
                };
                self.fill(
                    Bounds::new(
                        bounds.min,
                        Point::new(bounds.max.x, bounds.max.y, bounds.min.z + 1),
                    ),
                    &self.ground(r, "topGround")?,
                )?;
                self.fill(
                    Bounds::new(
                        Point::new(bounds.min.x, bounds.min.y, bounds.max.z - 1),
                        bounds.max,
                    ),
                    &self.ground(r, "bottomGround")?,
                )?;
                Ok(Some(vec![bounds]))
            }
            "MushroomFeature" => {
                let height = self.draw(self.int(r, "heightMin")?, self.int(r, "heightMax")? + 1)?;
                let Some(bounds) = self.place(
                    Point::new(self.size.width, self.size.height, height),
                    100,
                    reserve_stratum,
                )?
                else {
                    return Ok(None);
                };
                let count = self.int(r, "typesMax")?.clamp(2, 6);
                let stratum = self
                    .controllers
                    .mushrooms
                    .register(bounds.min.z, bounds.max.z);
                let mut previous = vec![-1; self.size.width as usize * self.size.height as usize];
                let ground = self.material(Name::MUSHROOM)?;
                for z in bounds.min.z..bounds.max.z {
                    for x in bounds.min.x..bounds.max.x {
                        for y in bounds.min.y..bounds.max.y {
                            let index = self.size.index(Position::new(x, y));
                            let kind = loop {
                                let kind = self.draw(0, count)?;
                                if kind != previous[index] {
                                    break kind;
                                }
                            };
                            previous[index] = kind;
                            let mut tile = ground;
                            tile.set_variant(Variant::Mushroom {
                                stratum,
                                kind: kind as u8,
                            });
                            self.put(Point::new(x, y, z), tile)?;
                        }
                    }
                }
                Ok(Some(vec![bounds]))
            }
            "PyramidFeature" => self.pyramid(r),
            "TreasureMapFeature" => {
                let depth = self.controllers.maps.current_path_depth.min(16);
                let Some(bounds) = self.place(
                    Point::new(self.size.width, self.size.height, 2 + depth),
                    100,
                    |f| !matches!(kind(f), "HardPatchesFeature" | "PetrifiedPumpkinsFeature"),
                )?
                else {
                    return Ok(None);
                };
                self.fill(
                    Bounds::new(
                        bounds.min,
                        Point::new(bounds.max.x, bounds.max.y, bounds.min.z + 1),
                    ),
                    &self.ground(r, "strataGround")?,
                )?;
                let margin = Position::new(2.min(self.size.width / 4), 2.min(self.size.height / 4));
                let p = Point::new(
                    self.draw(margin.x, self.size.width - margin.x)?,
                    self.draw(margin.y, self.size.height - margin.y)?,
                    bounds.min.z + 1,
                );
                self.put(p, self.ground(r, "mapGround")?)?;
                Ok(Some(vec![bounds, Bounds::point(p)]))
            }
            "QuartzVeinFeature" => self.quartz(r),
            "OreVeinFeature" => self.iron(r),
            "SpecialSoilsFeature" => {
                let seed = self.random.next_i32();
                let base = self.int(r, "startOffset")?
                    + self.draw(
                        self.int(r, "randomStartOffsetMin")?,
                        self.int(r, "randomStartOffsetMax")?,
                    )?
                    + start;
                let scale = self.single(r, "noiseSamplingScale")?;
                let range = self.single(r, "hillRange")?;
                let mut bounds = Bounds::reverse();
                if overlaps(&self.chunk.features, bounds, |_| true) {
                    return Ok(None);
                }
                let ground = self.ground(r, "ground")?;
                for x in 0..self.size.width {
                    for y in 0..self.size.height {
                        let z = base
                            + ((self
                                .noise
                                .evaluate2(seed, x as f64 * scale, y as f64 * scale)?
                                + 1.0)
                                * 0.5
                                * range) as i32;
                        self.put(Point::new(x, y, z), ground)?;
                        self.put(Point::new(x, y, z + 1), ground)?;
                        bounds.encapsulate(Point::new(x, y, z));
                        bounds.encapsulate(Point::new(x, y, z + 1));
                    }
                }
                Ok(Some(vec![bounds]))
            }
            "LayeredGroundGenFeature" => self.layered(r),
            "HardPatchesFeature" => self.hard_patches(r),
            "PetrifiedPumpkinsFeature" => self.petrified(r),
            "CoalFeature" => self.coal(r),
            "ClayFeature" => self.clay(r),
            "AdditiveStabilityNoiseFeature" => {
                let seed = self.random.next_i32();
                let maximum = asset(self.catalogue.design.object("balancingDesignConstants"))?
                    .integer("maxStability")
                    .map_err(|e| Error(e.to_string()))?;
                let depths = std::array::from_fn(|layer| (start + layer as i32) as f64 / 3.0);
                for x in 0..self.size.width {
                    for y in 0..self.size.height {
                        let (east, north) = (x as f64 / 3.0, y as f64 / 3.0);
                        let noise = self.noise.column(seed, east, north, depths)?;
                        for (z, noise) in (start..).zip(noise) {
                            let increment = (3.0 * noise.abs()) as i32 - 1;
                            let ground = self.chunk.at_mut(Point::new(x, y, z), self.size);
                            if ground.name != Name::NONE {
                                ground.stability = (ground.stability + increment).clamp(1, maximum);
                            }
                        }
                    }
                }
                Ok(Some(vec![]))
            }
            other => Err(Error(format!("ground_feature_not_implemented:{other}"))),
        }
    }
    fn pyramid(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let mut maximum = if self.size.width % 2 == 1 {
            self.size.width
        } else {
            self.size.width - 1
        };
        while maximum >= 5 {
            let width = 5 + self.draw(0, ((maximum - 5) / 2).max(0) + 1)? * 2;
            let height = width / 2 + 1;
            let bounds = if height + 1 > 16 {
                None
            } else {
                self.place(Point::new(width, width, height + 1), 20, |f| {
                    matches!(
                        kind(f),
                        "TreasureMapFeature" | "SweeperStratumFeature" | "MushroomFeature"
                    )
                })?
            };
            let Some(bounds) = bounds else {
                maximum = maximum / 2 + 1;
                continue;
            };
            let foundation = bounds.max.z - 1;
            let bottom = foundation - 1;
            self.controllers.pyramids.push(Pyramid::new(
                width,
                Point::new(bounds.min.x, bounds.min.y, bottom),
            ));
            let mut erosion = BTreeSet::new();
            let count = self.draw(3, 7)?;
            for _ in 0..count {
                loop {
                    let p = Position::new(self.draw(0, width)?, self.draw(0, width)?);
                    if erosion.insert(p) {
                        break;
                    }
                }
            }
            let sand = self.ground(r, "ground")?;
            let base = self.ground(r, "pyramidFoundationGround")?;
            let mut dirt = self.material(Name::DIRT)?;
            dirt.hardness = 1;
            dirt.stability = 1;
            for x in 0..width {
                for y in 0..width {
                    self.put(
                        Point::new(bounds.min.x + x, bounds.min.y + y, foundation),
                        base,
                    )?;
                    let column_height = pyramid_height(x, y, width);
                    let mut z = bottom;
                    if !erosion.contains(&Position::new(x, y)) {
                        while z > bottom - column_height {
                            self.put(Point::new(bounds.min.x + x, bounds.min.y + y, z), sand)?;
                            z -= 1;
                        }
                    }
                    let cover = self.draw(1, 3)?;
                    while z > bottom - column_height - cover && z >= self.chunk.starting_depth {
                        self.put(Point::new(bounds.min.x + x, bounds.min.y + y, z), dirt)?;
                        z -= 1;
                    }
                }
            }
            return Ok(Some(vec![Bounds::new(
                Point::new(bounds.min.x, bounds.min.y, foundation - height),
                bounds.max,
            )]));
        }
        Ok(Some(vec![]))
    }
    fn quartz(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        self.chunk.ore_cache.insert("quartz".into(), vec![]);
        let rolls = (self.single(r, "veinRollsPer4x4WorldSize")?
            * self.size.width as f64
            * self.size.height as f64) as f32;
        let mut count = rolls as i32;
        if self.random.next_double() < (rolls as f64 - count as f64) {
            count += 1;
        }
        let mut bounds = vec![];
        let ground = self.ground(r, "oreGround")?;
        for _ in 0..count {
            if self.random.next_double() > self.single(r, "veinChance")? {
                continue;
            }
            let mut bound = Bounds::reverse();
            let length = self.int(r, "veinSize")?
                * 1_i32
                    .wrapping_shl(self.unlocks.num("ore_boost", self.catalogue) as u32)
                    .max(1)
                + self.draw(
                    self.int(r, "randomAdditionalVeinSizeMin")?,
                    self.int(r, "randomAdditionalVeinSizeMax")?,
                )?;
            let turn = if self.random.next_double() < self.single(r, "changeNeedleXYChance")? {
                self.draw(2, length)?
            } else {
                i32::MAX
            };
            let mut x = self.draw(0, self.size.width)?;
            let mut y = self.draw(0, self.size.height)?;
            let start = self.draw(
                self.chunk.starting_depth,
                self.chunk.starting_depth + 16 - length,
            )?;
            for i in 0..length {
                if i == turn {
                    x = (x + self.draw(-1, 2)?).clamp(0, self.size.width - 1);
                    y = (y + self.draw(-1, 2)?).clamp(0, self.size.height - 1);
                }
                let p = Point::new(x, y, start + i);
                if !self.chunk.features.iter().any(|f| {
                    !matches!(
                        kind(f),
                        "PetrifiedPumpkinsFeature" | "OreVeinFeature" | "HardPatchesFeature"
                    ) && f.contains(p)
                }) {
                    self.put(p, ground)?;
                    self.chunk.ore_cache.get_mut("quartz").unwrap().push(p);
                    bound.encapsulate(p);
                }
            }
            bounds.push(bound);
        }
        Ok(Some(bounds))
    }
    fn iron(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let vein = self.int(r, "veinSize")?;
        let pitch = (self
            .math
            .pow_single((vein * 2) as f32, (1.0_f64 / 3.0) as f32)? as f64
            * 1.5)
            .ceil() as i32
            + 1;
        let volume = pitch * pitch * pitch;
        let ground = self.ground(r, "oreGround")?;
        let cave = asset(self.catalogue.design.object("caveIn"))?;
        let wrap = asset(cave.boolean("allowWrappingDigAndMeasure"))?;
        let mut result = vec![];
        self.chunk.ore_cache.insert("iron".into(), vec![]);
        let mut first = true;
        for x in (0..self.size.width).step_by(pitch as usize) {
            for y in (0..self.size.height).step_by(pitch as usize) {
                for z in (self.chunk.starting_depth..self.chunk.starting_depth + 16)
                    .step_by(pitch as usize)
                {
                    if self.random.next_double() >= self.single(r, "veinProbability")? {
                        continue;
                    }
                    let end = Point::new(
                        (x + pitch).min(self.size.width),
                        (y + pitch).min(self.size.height),
                        (z + pitch).min(self.chunk.starting_depth + 16),
                    );
                    let origin = Point::new(
                        self.draw(x, end.x)?,
                        self.draw(y, end.y)?,
                        self.draw(z, end.z)?,
                    );
                    let fraction =
                        (((end.x - x) * (end.y - y) * (end.z - z)) as f64 / volume as f64) as f32;
                    if !first && self.random.next_double() >= fraction as f64 {
                        continue;
                    }
                    let length = vein
                        * 1_i32
                            .wrapping_shl(self.unlocks.num("ore_boost", self.catalogue) as u32)
                            .max(1)
                        + self.draw(
                            self.int(r, "randomAdditionalVeinSizeMin")?,
                            self.int(r, "randomAdditionalVeinSizeMax")?,
                        )?;
                    let mut bounds = Bounds::reverse();
                    let mut queue = VecDeque::from([origin]);
                    let mut visited = BTreeSet::new();
                    let mut count = 0;
                    while count < length {
                        let Some(p) = queue.pop_front() else {
                            break;
                        };
                        if p.z < self.chunk.starting_depth
                            || p.z >= self.chunk.starting_depth + 16
                            || (!wrap && !self.size.contains(p.column()))
                        {
                            continue;
                        }
                        let xy = self.size.wrap(p.column());
                        let point = Point::new(xy.x, xy.y, p.z);
                        if !visited.insert(point)
                            || self.chunk.features.iter().any(|f| f.contains(point))
                        {
                            continue;
                        }
                        count += 1;
                        self.put(point, ground)?;
                        self.chunk.ore_cache.get_mut("iron").unwrap().push(point);
                        bounds.encapsulate(point);
                        let mut neighbors = crate::mining::NEIGHBORS4
                            .into_iter()
                            .chain([Point::new(0, 0, 1), Point::new(0, 0, -1)])
                            .map(|d| (self.random.next_i32(), p.offset(d)))
                            .collect::<Vec<_>>();
                        neighbors.sort_by_key(|(key, _)| *key);
                        queue.extend(neighbors.into_iter().map(|(_, point)| point));
                    }
                    if count > 0 {
                        result.push(bounds);
                        first = false;
                    }
                }
            }
        }
        Ok(Some(result))
    }
}
impl Context<'_> {
    fn clay(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        match self.int(r, "algorithm")? {
            2 => {
                let seed = self.random.next_i32();
                let start = self.int(r, "startOffset")?
                    + self.draw(
                        self.int(r, "randomStartOffsetMin")?,
                        self.int(r, "randomStartOffsetMax")?,
                    )?
                    + self.chunk.starting_depth;
                let range = (16 - start + self.chunk.starting_depth - 1) as f32;
                let bounds = Bounds::new(
                    Point::new(0, 0, start),
                    Point::new(self.size.width, self.size.height, 16),
                );
                if overlaps(&self.chunk.features, bounds, |_| true) {
                    return Ok(None);
                }
                let clay = self.ground(r, "ground")?;
                let mut dirt = self.material(Name::DIRT)?;
                dirt.hardness = 1;
                dirt.stability = 1;
                let rock = self.material(Name::ROCK)?;
                for x in 0..self.size.width {
                    for y in 0..self.size.height {
                        let noise = self.noise.evaluate2(
                            seed,
                            x as f64 * self.single(r, "noiseSamplingScale")?,
                            y as f64 * self.single(r, "noiseSamplingScale")?,
                        )?;
                        let depth = start
                            + ((noise + 1.0)
                                * 0.5
                                * range as f64
                                * self.single(r, "noiseHeightMultiplier")?)
                                as i32;
                        for z in (self.chunk.starting_depth..depth).rev() {
                            self.put(Point::new(x, y, z), dirt)?;
                        }
                        self.put(Point::new(x, y, depth), clay)?;
                        self.put(Point::new(x, y, depth + 1), clay)?;
                        for z in depth + 2..self.chunk.starting_depth + 16 {
                            self.put(Point::new(x, y, z), rock)?;
                        }
                    }
                }
                Ok(Some(vec![bounds]))
            }
            1 => {
                let start = self.int(r, "startOffset")?
                    + self.draw(
                        self.int(r, "randomStartOffsetMin")?,
                        self.int(r, "randomStartOffsetMax")?,
                    )?
                    + self.chunk.starting_depth;
                let step = (self.size.width as f64 / (16 - start) as f64).max(1.0) as f32;
                let width = self.size.width;
                let height = self.size.height;
                let directions = [
                    (
                        Position::new(0, 0),
                        Position::new(1, 0),
                        Position::new(0, 1),
                    ),
                    (
                        Position::new(0, 0),
                        Position::new(0, 1),
                        Position::new(1, 0),
                    ),
                    (
                        Position::new(width - 1, 0),
                        Position::new(-1, 0),
                        Position::new(0, 1),
                    ),
                    (
                        Position::new(0, height - 1),
                        Position::new(0, -1),
                        Position::new(1, 0),
                    ),
                ];
                let (origin, a, b) = directions[self.draw(0, 4)? as usize];
                let mut depth = start;
                let mut remaining = step;
                let ground = self.ground(r, "ground")?;
                for i in 0..width {
                    remaining = (remaining as f64 - 1.0) as f32;
                    if remaining < 0.0 {
                        remaining = step;
                        if asset(r.boolean("randomizeTerraceWidths"))? {
                            remaining = (remaining as f64
                                + (self.random.next_double() as f32 as f64 * 2.0 - 1.0))
                                as f32;
                        }
                        depth = (depth + 1).min(14);
                    }
                    for j in 0..width {
                        let p = Position::new(
                            origin.x + a.x * i + b.x * j,
                            origin.y + a.y * i + b.y * j,
                        );
                        if depth >= 16 {
                            break;
                        }
                        self.put(Point::new(p.x, p.y, depth), ground)?;
                        if depth + 1 >= 16 {
                            break;
                        }
                        self.put(Point::new(p.x, p.y, depth + 1), ground)?;
                    }
                }
                Ok(Some(vec![Bounds::new(
                    Point::new(0, 0, start),
                    Point::new(width, height, depth),
                )]))
            }
            0 => self.clay_hill(r),
            _ => Err(Error("ArgumentOutOfRangeException".into())),
        }
    }
    fn clay_hill(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let start = self.int(r, "startOffset")?
            + self.draw(
                self.int(r, "randomStartOffsetMin")?,
                self.int(r, "randomStartOffsetMax")?,
            )?
            + self.chunk.starting_depth;
        let mut width = self.draw(
            self.int(r, "seedPieceLongSideMin")?,
            self.int(r, "seedPieceLongSideMax")?,
        )?;
        let mut height = self.int(r, "seedPieceShortSide")?;
        if self.random.next_double() > 0.5 {
            std::mem::swap(&mut width, &mut height);
        }
        let origin = Position::new(
            self.draw(0, self.size.width - width)?,
            self.draw(0, self.size.height - height)?,
        );
        let center = (
            origin.x as f64 + width as f64 / 2.0,
            origin.y as f64 + height as f64 / 2.0,
        );
        let ground = self.ground(r, "ground")?;
        let mut visited = BTreeSet::new();
        let mut candidates = vec![];
        let mut depth = start;
        let mut x = origin.x;
        while x < origin.x + width + self.draw(-1, 1)? {
            let mut y = origin.y;
            while y < origin.y + height + self.draw(-1, 1)? {
                self.put(Point::new(x, y, depth), ground)?;
                self.put(Point::new(x, y, depth + 1), ground)?;
                visited.insert(Position::new(x, y));
                candidates.extend(
                    crate::mining::neighbors8(Position::new(x, y))
                        .filter(|p| self.size.contains(*p)),
                );
                y += 1;
            }
            x += 1;
        }
        let mut until_extra = self.draw(
            self.int(r, "addTerracePieceCounterMin")?,
            self.int(r, "addTerracePieceCounterMax")?,
        )?;
        while !candidates.is_empty() {
            depth = (depth + 1).min(14);
            let mut next = vec![];
            for i in 0..candidates.len() {
                let p = candidates[i];
                if visited.contains(&p) {
                    continue;
                }
                until_extra -= 1;
                if until_extra <= 0 {
                    until_extra = self.draw(
                        self.int(r, "addTerracePieceCounterMin")?,
                        self.int(r, "addTerracePieceCounterMax")?,
                    )?;
                    let length = self.draw(
                        self.int(r, "randomlyAddedTerracePieceMinLength")?,
                        self.int(r, "randomlyAddedTerracePieceMaxLength")?,
                    )?;
                    let delta = (p.x as f64 - center.0, p.y as f64 - center.1);
                    let direction = if delta.0.abs() > delta.1.abs() {
                        Position::new(if delta.0 > 0.0 { 1 } else { -1 }, 0)
                    } else {
                        Position::new(0, if delta.1 > 0.0 { 1 } else { -1 })
                    };
                    let mut extras = vec![Position::new(p.x + direction.x, p.y + direction.y)];
                    for j in 0..length.max(0) as usize {
                        if i + j + 1 >= candidates.len() {
                            break;
                        }
                        let last = *extras.last().unwrap();
                        extras.push(Position::new(
                            last.x + candidates[i + j + 1].x - candidates[i + j].x,
                            last.y + candidates[i + j + 1].y - candidates[i + j].y,
                        ));
                    }
                    for extra in extras {
                        if !self.size.contains(extra) {
                            continue;
                        }
                        self.put(Point::new(extra.x, extra.y, depth), ground)?;
                        self.put(Point::new(extra.x, extra.y, depth + 1), ground)?;
                        visited.insert(extra);
                        next.extend(
                            crate::mining::neighbors8(extra).filter(|p| self.size.contains(*p)),
                        );
                    }
                }
                self.put(Point::new(p.x, p.y, depth), ground)?;
                self.put(Point::new(p.x, p.y, depth + 1), ground)?;
                visited.insert(p);
                next.extend(crate::mining::neighbors8(p).filter(|p| self.size.contains(*p)));
            }
            candidates = next;
        }
        Ok(Some(vec![Bounds::new(
            Point::new(0, 0, start),
            Point::new(self.size.width, self.size.height, depth),
        )]))
    }
    fn hard_patches(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let horizontal = self.int(r, "periodHorizontal")?;
        let vertical = self.int(r, "periodVertical")?;
        if horizontal <= 0 || vertical <= 0 {
            return Err(Error("nonterminating_native_feature".into()));
        }
        let maximum = asset(
            asset(self.catalogue.design.object("balancingDesignConstants"))?
                .integer("maxStability"),
        )?;
        let skip_all = self.single(r, "skipAllChance")?;
        let skip_tile = self.single(r, "skipTileChance")?;
        let base = self.int(r, "baseHardness")? as f64;
        let increase = self.single(r, "hardnessIncreaseFrequency")?;
        let mut bounds = vec![];
        let rock = self.material(Name::ROCK)?;
        for x in (0..self.size.width).step_by(horizontal as usize) {
            let rx = horizontal.min(self.size.width - x) - 2;
            if rx < 0 {
                continue;
            }
            for y in (0..self.size.height).step_by(horizontal as usize) {
                let ry = horizontal.min(self.size.height - y) - 2;
                if ry < 0 {
                    continue;
                }
                for z in (self.chunk.starting_depth..self.chunk.starting_depth + 16)
                    .step_by(vertical as usize)
                {
                    let rz = vertical.min(self.chunk.starting_depth + 16 - z) - 2;
                    if rz < 0 || self.random.next_double() < skip_all {
                        continue;
                    }
                    let origin = Point::new(
                        x + self.draw(0, rx + 1)?,
                        y + self.draw(0, ry + 1)?,
                        z + self.draw(0, rz + 1)?,
                    );
                    for dx in 0..2 {
                        for dy in 0..2 {
                            for dz in 0..2 {
                                if self.random.next_i32() as f64 >= skip_tile {
                                    let depth = origin.z + dz - self.loop_start_depth;
                                    let hardness = (base + increase * depth as f64) as i32;
                                    let mut tile = rock;
                                    tile.hardness = hardness;
                                    tile.stability = hardness.min(maximum);
                                    self.put(origin.offset(Point::new(dx, dy, dz)), tile)?;
                                }
                            }
                        }
                    }
                    bounds.push(Bounds::from_size(origin, Point::new(2, 2, 2)));
                }
            }
        }
        Ok(Some(bounds))
    }
    fn petrified(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let large = self.size.width > 5;
        let horizontal = self.int(
            r,
            if large {
                "periodHorizontalSmall"
            } else {
                "periodHorizontalLarge"
            },
        )?;
        let vertical = self.int(r, "periodVertical")?;
        if horizontal <= 0 || vertical <= 0 {
            return Err(Error("nonterminating_native_feature".into()));
        }
        let mut bounds = vec![];
        let ground = self.material(Name::PETRIFIED_PUMPKIN)?;
        let mut dirt = self.material(Name::DIRT)?;
        dirt.hardness = 1;
        dirt.stability = 0;
        for x in (0..self.size.width).step_by(horizontal as usize) {
            let width =
                if large && self.random.next_double() < self.single(r, "largePumpkinChance")? {
                    5
                } else {
                    3
                };
            let rx = horizontal.min(self.size.width - x) - width;
            if rx < 0 {
                continue;
            }
            for y in (0..self.size.height).step_by(horizontal as usize) {
                let ry = horizontal.min(self.size.height - y) - width;
                if ry < 0 {
                    continue;
                }
                for z in (self.chunk.starting_depth + 1..self.chunk.starting_depth + 16)
                    .step_by(vertical as usize)
                {
                    let rz = vertical.min(self.chunk.starting_depth + 16 - z) - width;
                    if rz < 0 || self.random.next_double() < self.single(r, "skipSpawnChance")? {
                        continue;
                    }
                    let origin = Point::new(
                        x + self.draw(0, rx + 1)?,
                        y + self.draw(0, ry + 1)?,
                        z + self.draw(0, rz + 1)?,
                    );
                    for dx in 0..width {
                        for dy in 0..width {
                            let above = origin.offset(Point::new(dx, dy, -1));
                            if !self.chunk.features.iter().any(|f| f.contains(above)) {
                                self.put(above, dirt)?;
                            }
                            for dz in 0..width {
                                let mut tile = ground;
                                tile.set_petrified_identity(width, dx, dy, dz);
                                self.put(origin.offset(Point::new(dx, dy, dz)), tile)?;
                            }
                        }
                    }
                    bounds.push(Bounds::from_size(origin, Point::new(width, width, width)));
                }
            }
        }
        Ok(Some(bounds))
    }
    fn coal(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let counts = asset(r.integers("sheetCountPerUnlock"))?;
        let count = *counts
            .get(self.unlocks.num("coal", self.catalogue) as usize)
            .ok_or_else(|| Error("ArgumentOutOfRangeException".into()))?;
        let min = (self.int(r, "loopRelativeDepthStart")? + self.loop_start_depth)
            .max(self.chunk.starting_depth);
        let max = (self.int(r, "loopRelativeDepthEnd")? + self.loop_start_depth)
            .min(self.chunk.starting_depth + 16);
        if max < min {
            return Err(Error("ArgumentOutOfRangeException".into()));
        }
        let mut depths = (min..max)
            .map(|z| (self.random.next_i32(), z))
            .collect::<Vec<_>>();
        depths.sort_by_key(|(key, _)| *key);
        let limit = ((self.size.width * self.size.width) as f64 * 0.8_f32 as f64) as i32;
        let ground = self.ground(r, "coal")?;
        let skip_corner = self.single(r, "veinCornerSkipChance")?;
        let mut visited = vec![false; self.size.width as usize * self.size.height as usize];
        let mut result = vec![];
        for (_, z) in depths.into_iter().take(count.max(0) as usize) {
            let p = Position::new(
                self.draw(0, self.size.width)?,
                self.draw(0, self.size.height)?,
            );
            let mut bounds = Bounds::point(Point::new(p.x, p.y, z));
            let mut queue = VecDeque::from([p]);
            visited.fill(false);
            let mut count = 0;
            while !queue.is_empty() && count < limit {
                let p = queue.pop_front().unwrap();
                visited[self.size.index(p)] = true;
                self.put(Point::new(p.x, p.y, z), ground)?;
                bounds.encapsulate(Point::new(p.x, p.y, z));
                for neighbor in crate::mining::neighbors4(p) {
                    if self.size.contains(neighbor) && !visited[self.size.index(neighbor)] {
                        queue.push_back(neighbor);
                    }
                }
                for neighbor in crate::mining::diagonals(p) {
                    if self.size.contains(neighbor)
                        && self.random.next_double() > skip_corner
                        && !visited[self.size.index(neighbor)]
                    {
                        queue.push_back(neighbor);
                    }
                }
                count += 1;
            }
            result.push(bounds);
        }
        Ok(Some(result))
    }
    fn layer_blend(&self, seed: i32, z: i32) -> Result<f32> {
        let t = (self
            .noise
            .evaluate3(seed, -100.0, -100.0, z as f64 / 15.0)? as f32 as f64
            * 0.5
            + 0.5) as f32;
        Ok((t as f64 * 0.66_f32 as f64 + 0.33_f32 as f64).clamp(0.0, 1.0) as f32)
    }
    fn eval_layer(&self, frequency: f64, seed: i32, x: i32, y: i32, z: i32, t: f32) -> Result<i32> {
        let n = self.noise.evaluate3(
            seed,
            x as f64 / 25.0 + 100.0,
            y as f64 / 25.0 + 100.0,
            z as f64 / 10.0,
        )?;
        let a = self.noise.evaluate3(seed, x as f64, y as f64, z as f64)?;
        Ok(Self::layer_value(frequency, z, [n, a], t))
    }
    /// The layers at depth `z` with coarse and fine noise.
    fn layer_value(frequency: f64, z: i32, [n, a]: [f64; 2], t: f32) -> i32 {
        let mut b = ((z as f64 + n as f32 as f64 * 15.0) * frequency) as f32;
        let a = (a as f32 as f64 + 1.0) as f32;
        b = (a as f64 + (b as f64 - a as f64) * t as f64) as f32;
        let rounded = round_even(b as f64 / 1.2_f32 as f64) as i32;
        (rounded as f64 * 1.2_f32 as f64) as i32
    }
    /// The coarse and fine noise of a column's layers from depth `first`.
    fn layer_noises(&self, seed: i32, x: i32, y: i32, first: i32) -> Result<[[f64; 16]; 2]> {
        let depths = std::array::from_fn(|layer| (first + layer as i32) as f64);
        let (east, north) = (x as f64, y as f64);
        let coarse = self.noise.column(
            seed,
            east / 25.0 + 100.0,
            north / 25.0 + 100.0,
            depths.map(|depth| depth / 10.0),
        )?;
        Ok([coarse, self.noise.column(seed, east, north, depths)?])
    }
    fn layered(&mut self, r: &Record) -> Result<Option<Vec<Bounds>>> {
        let seed = self.random.next_i32();
        let bands = asset(r.records("bands"))?;
        struct Band {
            start: i32,
            end: i32,
            ground: Ground,
            transition: i32,
        }
        let mut parsed = vec![];
        for band in bands {
            let band = band.ok_or_else(|| Error("invalid_band".into()))?;
            parsed.push(Band {
                start: self.int(&band, "start")?,
                end: self.int(&band, "end")?,
                ground: if asset(band.reference("groundSoOrNull"))?.is_some() {
                    self.ground(&band, "groundSoOrNull")?
                } else {
                    self.material(Name::DIRT)?
                },
                transition: self.int(&band, "hardnessAfterTransition")?,
            });
        }
        let balancing = asset(self.catalogue.design.object("balancingDesignConstants"))?;
        let max_hardness = self.int(&balancing, "maxHardness")?;
        let max_stability = self.int(&balancing, "maxStability")?;
        let frequency = self.single(r, "hardnessIncreaseFrequency")?;
        let dirt = self.material(Name::DIRT)?;
        let rock = self.material(Name::ROCK)?;
        // Noise is pure, so what depends only on the depth is kept for all
        // columns, and the offsets below bands for one.
        #[derive(Clone, Copy)]
        enum Layer {
            Filled(Ground),
            /// Below this band and above the next.
            Below(usize),
        }
        let first = self.chunk.starting_depth;
        let first_relative = self.pretend_depth.unwrap_or(first - self.loop_start_depth);
        let mut layers = [None; 16];
        let mut blends = [None; 16];
        let mut last_blends = vec![None; parsed.len()];
        let mut offsets = vec![None; parsed.len()];
        for x in 0..self.size.width {
            for y in 0..self.size.height {
                offsets.fill(None);
                let mut noises = None;
                let column = self.chunk.index(Point::new(x, y, first), self.size);
                for layer in 0..16 {
                    let block = column + layer;
                    if self.chunk.tiles[block].name != Name::NONE {
                        continue;
                    }
                    let relative = first_relative + layer as i32;
                    let known = match layers[layer] {
                        Some(known) => known,
                        None => {
                            let index = parsed.iter().position(|band| relative < band.end);
                            let index = index.unwrap_or(parsed.len());
                            let known = match parsed.get(index) {
                                _ if first + layer as i32 >= 200000000 => {
                                    Layer::Filled(self.material(Name::BEDROCK)?)
                                }
                                Some(band) if relative >= band.start => Layer::Filled(band.ground),
                                _ if index > 0 => Layer::Below(index - 1),
                                _ => return Err(Error("ArgumentOutOfRangeException".into())),
                            };
                            *layers[layer].insert(known)
                        }
                    };
                    let above = match known {
                        Layer::Filled(ground) => {
                            self.chunk.tiles[block] = ground;
                            continue;
                        }
                        Layer::Below(above) => above,
                    };
                    let offset = match offsets[above] {
                        Some(offset) => offset,
                        None => {
                            let previous: &Band = &parsed[above];
                            let offset = match previous.transition {
                                0 | 1 => {
                                    let t = match last_blends[above] {
                                        Some(t) => t,
                                        None => *last_blends[above]
                                            .insert(self.layer_blend(seed, previous.end)?),
                                    };
                                    -self.eval_layer(frequency, seed, x, y, previous.end, t)?
                                        + previous.ground.hardness
                                        + previous.transition
                                }
                                2 => 0,
                                _ => return Err(Error("ArgumentOutOfRangeException".into())),
                            };
                            *offsets[above].insert(offset)
                        }
                    };
                    let t = match blends[layer] {
                        Some(t) => t,
                        None => *blends[layer].insert(self.layer_blend(seed, relative)?),
                    };
                    let noises = match &noises {
                        Some(noises) => noises,
                        None => noises.insert(self.layer_noises(seed, x, y, first_relative)?),
                    };
                    let noise = noises.map(|noise| noise[layer]);
                    let value = Self::layer_value(frequency, relative, noise, t) + offset;
                    let hardness = value.clamp(1, max_hardness);
                    let mut tile = if relative >= 16 && (hardness == 2 || hardness == 3) {
                        rock
                    } else {
                        dirt
                    };
                    tile.hardness = hardness;
                    tile.stability = value.clamp(1, max_stability);
                    self.chunk.tiles[block] = tile;
                }
            }
        }
        Ok(Some(vec![]))
    }
}
fn kind(feature: &GeneratedFeature) -> &str {
    feature.kind.rsplit('.').next().unwrap_or(&feature.kind)
}
fn reserve_stratum(feature: &GeneratedFeature) -> bool {
    !matches!(
        kind(feature),
        "OreVeinFeature" | "HardPatchesFeature" | "QuartzVeinFeature" | "PetrifiedPumpkinsFeature"
    )
}
