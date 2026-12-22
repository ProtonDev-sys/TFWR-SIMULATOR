use super::{
    features::{Context, Noise},
    *,
};
use crate::{
    farm::{Math, Unlocks},
    mining::Controllers,
};
#[derive(Clone, Default)]
pub struct Generation {
    pub enabled: bool,
    pub forced_features: Vec<String>,
    pub leaderboard_features: Vec<String>,
    pub pretended_chunks: Vec<i32>,
    pub pretended_depths: Vec<i32>,
}
impl Generation {
    pub fn normal() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}
pub fn loop_size(catalogue: &Catalogue, unlocks: &Unlocks) -> i32 {
    let mut size = 1;
    for f in &catalogue.features {
        if !f.loop_unlock.is_empty() && unlocks.is_unlocked(&f.loop_unlock, catalogue) {
            let candidate = if f.only_first_loop_chunk {
                f.chunk_whitelist.first().copied()
            } else {
                f.chunk_whitelist.iter().max().copied()
            };
            size = size.max(candidate.map_or(0, |n| n + 1));
        }
    }
    size
}
pub struct Generator<'a> {
    pub catalogue: &'a Catalogue,
    pub unlocks: &'a Unlocks,
    pub math: &'a dyn Math,
    pub noise: &'a dyn Noise,
    pub settings: &'a Generation,
    pub ground_seed: i32,
}
impl Generator<'_> {
    pub fn chunk(
        &self,
        terrain: &mut Terrain,
        controllers: &mut Controllers,
        index: i32,
    ) -> Result<Chunk> {
        let mut chunk = Chunk::new(index, terrain.size);
        let dirt = Ground::named(self.catalogue, Name::DIRT)?;
        if self.unlocks.installed_dlcs() & 1 == 0 {
            chunk.tiles.fill(dirt);
            chunk.initialize_presence(true);
            return Ok(chunk);
        }
        let board = !self.settings.leaderboard_features.is_empty();
        let size = if board {
            self.settings.leaderboard_features.len() as i32
        } else {
            loop_size(self.catalogue, self.unlocks)
        };
        while index >= size + terrain.loop_start {
            terrain.loop_start += size;
        }
        let looped = index - terrain.loop_start;
        let seed = self.ground_seed.wrapping_add(index).wrapping_add(100);
        chunk.random = Some(MonoRandom::new(seed));
        if self.settings.enabled {
            // DummyGrasslandFeature is inserted before the catalogue feature list.
            let probability: f64 = if chunk.starting_depth == 0 { 1.0 } else { 0.0 };
            if probability.partial_cmp(&chunk.random.as_mut().unwrap().next_double())
                != Some(std::cmp::Ordering::Less)
            {
                chunk.features.push(GeneratedFeature {
                    name: "DummyGrasslandFeature".into(),
                    kind: "DummyGrasslandFeature".into(),
                    bounds: vec![Bounds::from_size(
                        Point::default(),
                        Point::new(terrain.size.width, terrain.size.height, 1),
                    )],
                });
            }
            let selected = if board {
                Some(
                    self.settings
                        .leaderboard_features
                        .get(looped as usize)
                        .ok_or_else(|| Error("ArgumentOutOfRangeException".into()))?
                        .as_str(),
                )
            } else {
                None
            };
            let pyramid_jump = self.settings.forced_features.iter().any(|name| {
                self.catalogue.features.iter().any(|f| {
                    (&f.name == name || f.record.id() == name) && f.kind.ends_with("PyramidFeature")
                })
            });
            let mut pretend_depth = None;
            for (position, feature) in self.catalogue.features.iter().enumerate() {
                let chosen =
                    selected.is_some_and(|s| s == feature.name || s == feature.record.id());
                if !feature.enabled
                    || (!feature.loop_unlock.is_empty()
                        && if board {
                            !chosen
                        } else {
                            !self
                                .unlocks
                                .is_unlocked(&feature.loop_unlock, self.catalogue)
                        })
                {
                    continue;
                }
                let test_index = if board {
                    *self
                        .settings
                        .pretended_chunks
                        .get(looped as usize)
                        .ok_or_else(|| Error("ArgumentOutOfRangeException".into()))?
                } else {
                    looped
                };
                if !chosen
                    && ((!feature.chunk_whitelist.is_empty()
                        && !feature.chunk_whitelist.contains(&test_index))
                        || feature.chunk_blacklist.contains(&test_index))
                {
                    continue;
                }
                let kind = feature.kind.rsplit('.').next().unwrap_or(&feature.kind);
                if !board
                    && pyramid_jump
                    && matches!(kind, "MushroomFeature" | "TreasureMapFeature")
                {
                    continue;
                }
                if chosen && !self.settings.pretended_depths.is_empty() {
                    pretend_depth = Some(
                        *self
                            .settings
                            .pretended_depths
                            .get(looped as usize)
                            .ok_or_else(|| Error("ArgumentOutOfRangeException".into()))?,
                    );
                }
                let probability = match kind {
                    "SweeperStratumFeature" | "TreasureMapFeature" | "PetrifiedPumpkinsFeature"
                        if terrain.size.width <= 3 && terrain.size.height <= 3 =>
                    {
                        0.0
                    }
                    "PyramidFeature" if terrain.size.width <= 5 && terrain.size.height <= 5 => 0.0,
                    "QuartzVeinFeature" => {
                        if self.unlocks.is_unlocked("quartz", self.catalogue) {
                            1.0
                        } else {
                            0.0
                        }
                    }
                    "BlockFeature"
                    | "FullSizeFeature"
                    | "SweeperStratumFeature"
                    | "TreasureMapFeature"
                    | "MushroomFeature"
                    | "PyramidFeature"
                    | "SpecialSoilsFeature"
                    | "PetrifiedPumpkinsFeature" => feature
                        .record
                        .single("probability")
                        .map_err(|e| Error(e.to_string()))?
                        as f64,
                    _ => 1.0,
                };
                let forced = chosen
                    || self
                        .settings
                        .forced_features
                        .iter()
                        .any(|n| n == &feature.name || n == feature.record.id());
                if !forced && probability < chunk.random.as_mut().unwrap().next_double() {
                    continue;
                }
                let random =
                    MonoRandom::new(seed.wrapping_add((position as i32 + 2).wrapping_mul(1000)));
                let mut ctx = Context {
                    catalogue: self.catalogue,
                    unlocks: self.unlocks,
                    math: self.math,
                    noise: self.noise,
                    size: terrain.size,
                    chunk: &mut chunk,
                    controllers,
                    random,
                    loop_start_depth: terrain.loop_start.wrapping_mul(16),
                    pretend_depth,
                };
                match ctx.generate(feature) {
                    Ok(Some(bounds)) => chunk.features.push(GeneratedFeature {
                        name: feature.name.clone(),
                        kind: feature.kind.clone(),
                        bounds,
                    }),
                    Ok(None) => (),
                    // The native generator catches feature exceptions after partial
                    // writes; missing implementation dependencies remain fatal.
                    Err(error)
                        if matches!(
                            error.0.as_str(),
                            "ArgumentOutOfRangeException"
                                | "IndexOutOfRangeException"
                                | "NullReferenceException"
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        for tile in &mut chunk.tiles {
            if tile.name == Name::NONE {
                *tile = dirt;
            }
        }
        chunk.initialize_presence(true);
        Ok(chunk)
    }
}
