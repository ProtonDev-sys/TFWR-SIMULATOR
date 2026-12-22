use super::*;
use crate::{streams, surface::World, underground::generate::loop_size};
impl World {
    pub fn jump_mining(&mut self, names: &[String]) -> Result<()> {
        let features = self
            .catalogue
            .features
            .iter()
            .filter(|f| {
                names
                    .iter()
                    .any(|n| n == &f.name || n == f.record.id() || n == &f.jump_unlock)
            })
            .cloned()
            .collect::<Vec<_>>();
        if features.is_empty() {
            return Err(Error("error_non_jumpable_unlock".into()));
        }
        let size = loop_size(&self.catalogue, &self.unlocks);
        let first = (self.underground.maximum_uncovered_depth.div_euclid(16) + 1).max(0);
        let mut target = i32::MAX;
        for feature in &features {
            let mut candidate = first;
            let mut found = false;
            for _ in 0..size {
                let relative = candidate % size;
                if (feature.chunk_whitelist.is_empty()
                    || feature.chunk_whitelist.contains(&relative))
                    && !feature.chunk_blacklist.contains(&relative)
                {
                    found = true;
                    break;
                }
                candidate += 1;
            }
            if !found {
                return Err(Error("InvalidOperationException".into()));
            }
            target = target.min(candidate);
        }
        let selected = features.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        let mut top = i32::MAX;
        for _ in 0..6 {
            self.clear_mining_to_chunk(target, &selected)?;
            let mut depth = self.underground.start_chunk * 16;
            top = i32::MAX;
            for _ in 0..3 {
                self.ensure_mining_chunk(depth)?;
                let feature = self
                    .underground
                    .chunk(depth)
                    .unwrap()
                    .features
                    .iter()
                    .find(|f| selected.contains(&f.name));
                let Some(feature) = feature else {
                    depth += 16;
                    continue;
                };
                if feature.bounds.is_empty() {
                    depth += 16;
                    continue;
                }
                for bounds in &feature.bounds {
                    top = top.min(bounds.min.z);
                }
                break;
            }
            if top != i32::MAX {
                break;
            }
        }
        self.underground.generation.forced_features.clear();
        if top == i32::MAX {
            return Ok(());
        }
        let depth = (top - 3).max(self.underground.start_chunk * 16);
        for x in 0..self.size.width {
            for y in 0..self.size.height {
                self.clear_mining_ground(Position::new(x, y), depth)?;
            }
        }
        Ok(())
    }
    fn clear_mining_to_chunk(&mut self, chunk: i32, forced: &[String]) -> Result<()> {
        let start = self.starting_chunk.max(chunk);
        self.mining.clear(self.num_unlocked("treasure_map"));
        self.ground_seed =
            streams::sha_seed(&mut self.random.worldgen).map_err(|e| Error(e.to_string()))?;
        self.hardness_seed = self
            .random
            .worldgen
            .next_i32()
            .map_err(|e| Error(e.to_string()))?;
        self.bamboo_seed = self
            .random
            .bamboo
            .next_i32()
            .map_err(|e| Error(e.to_string()))?;
        self.underground.generation.forced_features = forced.to_vec();
        self.begin_mining_terrain_reset();
        for i in 0..self.cells.len() {
            let p = self.cells[i].position;
            self.initialize_mining_column(p, start)?;
            if start == 0
                && self
                    .underground
                    .generation
                    .pretended_depths
                    .first()
                    .is_none_or(|&d| d == 0)
            {
                self.set_entity(p, "grass")?;
            } else {
                self.remove_entity(p, false)?;
            }
        }
        self.underground.maximum_uncovered_depth = start.wrapping_mul(16);
        Ok(())
    }
}
