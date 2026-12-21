use super::*;
use crate::{
    surface::{Kind, World},
    underground::{features::CachedNoise, generate::Generator},
    world::Direction,
};
impl World {
    pub fn ensure_mining_chunk(&mut self, depth: i32) -> Result<()> {
        if self.underground.chunk(depth).is_some() {
            return Ok(());
        }
        let previous = self.underground.range();
        let index = depth.div_euclid(16);
        self.underground.prepend_empty_to(index);
        let generated = self.underground.chunk(depth).is_none();
        if generated {
            let settings = self.underground.generation.clone();
            let noise = CachedNoise::default();
            let generator = Generator {
                catalogue: &self.catalogue,
                unlocks: &self.unlocks,
                math: self.math.as_ref(),
                noise: &noise,
                settings: &settings,
                ground_seed: self.ground_seed,
            };
            let chunk = generator.chunk(&mut self.underground, &mut self.mining, index)?;
            self.underground.set_chunk(index, chunk, true);
            let minimum = self.cells.iter().map(|c| c.depth).min().unwrap_or(i32::MAX);
            self.mining.clear_old_pyramids(minimum);
        }
        if previous != self.underground.range() {
            let (start, count) = self.underground.range();
            let start = start * 16;
            let end = start + count as i32 * 16;
            self.mining.sweeper.chunks_changed(start, end);
            self.mining
                .maps
                .paths
                .retain(|p| p.end_depth >= start && p.start_depth <= end);
            self.mining
                .mushrooms
                .chunks_changed(&self.underground, start, end);
        }
        if generated || previous != self.underground.range() {
            for cell in &mut self.cells {
                let ground =
                    self.underground
                        .at(Point::new(cell.position.x, cell.position.y, cell.depth));
                let name = ground.definition.as_deref().unwrap_or("");
                if cell.ground != name {
                    cell.ground.clear();
                    cell.ground.push_str(name);
                }
                cell.hardness = ground.hardness;
            }
        }
        Ok(())
    }
    pub fn ensure_surface_ground(&mut self, p: Position) -> Result<()> {
        self.ensure_mining_chunk(self.at(p).depth)?;
        self.sync_mining_column(p)
    }
    pub fn mining_ground(&mut self, p: Point) -> Result<Ground> {
        self.mining_ground_ref(p).cloned()
    }
    pub fn mining_ground_ref(&mut self, p: Point) -> Result<&Ground> {
        self.ensure_mining_chunk(p.z)?;
        Ok(self.underground.at(p))
    }
    pub fn sync_mining_column(&mut self, p: Position) -> Result<()> {
        let depth = self.at(p).depth;
        let ground = self.underground.at(Point::new(p.x, p.y, depth));
        let cell = &mut self.cells[self.size.index(p)];
        let name = ground.definition.as_deref().unwrap_or("");
        if cell.ground != name {
            cell.ground.clear();
            cell.ground.push_str(name);
        }
        cell.hardness = ground.hardness;
        Ok(())
    }
    /// Replace GroundData after controller clearing and the three clear seeds.
    /// Cell headers and materials must be initialized one at a time, interleaved
    /// with freeing/restarting entities: their callbacks can inspect neighbors.
    pub fn begin_mining_terrain_reset(&mut self) {
        let generation = self.underground.generation.clone();
        let maximum = self.underground.maximum_uncovered_depth;
        self.underground = Terrain::new(self.size);
        self.underground.generation = generation;
        self.underground.maximum_uncovered_depth = maximum;
    }
    pub fn initialize_mining_column(&mut self, p: Position, starting_chunk: i32) -> Result<()> {
        let depth = starting_chunk.wrapping_mul(16);
        self.set_cell_depth(p, depth);
        self.ensure_mining_chunk(depth)?;
        if depth == 0
            && self
                .underground
                .generation
                .pretended_depths
                .first()
                .is_none_or(|&d| d == 0)
            && !self
                .underground
                .at(Point::new(p.x, p.y, depth))
                .is("grassland")
        {
            self.set_mining_ground(Point::new(p.x, p.y, depth), "grassland", None)?;
        }
        self.sync_mining_column(p)
    }
    /// Terrain-only helper for fixture construction. Gameplay clear/jump instead
    /// interleave initialize_mining_column with live entity callbacks.
    pub fn reset_mining_terrain(&mut self, starting_chunk: i32) -> Result<()> {
        self.mining.clear(self.num_unlocked("treasure_map"));
        self.begin_mining_terrain_reset();
        for index in 0..self.cells.len() {
            let p = self.cells[index].position;
            self.initialize_mining_column(p, starting_chunk)?;
        }
        self.underground.maximum_uncovered_depth = starting_chunk.wrapping_mul(16);
        Ok(())
    }
    pub fn set_mining_ground(&mut self, p: Point, name: &str, hardness: Option<i32>) -> Result<()> {
        self.ensure_mining_chunk(p.z)?;
        let size = self.size;
        let chunk = self.underground.chunk_mut(p.z).unwrap();
        let was_absent = !chunk.present(p, size);
        if !was_absent && hardness.is_none() {
            let existing = chunk.at(p, size);
            if existing.is(name)
                && existing.managed_variant == 0
                && existing.variant == crate::underground::Variant::Original
            {
                let def = match &self.grassland {
                    Some(def) if name == "grassland" => def,
                    _ => self
                        .catalogue
                        .grounds
                        .get(name)
                        .ok_or_else(|| Error(format!("unknown_ground:{name}")))?,
                };
                if existing.hardness == def.max_hardness
                    && existing.stability == def.stability
                    && def.record.kind != "MushroomGroundSO"
                {
                    let col = p.column();
                    self.underground.mark_changed(col);
                    let cell = &self.cells[size.index(col)];
                    if cell.depth == p.z && cell.ground == name && cell.hardness == def.max_hardness
                    {
                        return Ok(());
                    }
                    return self.sync_mining_column(col);
                }
            }
        }
        let mut ground = match &self.grassland {
            Some(def) if name == "grassland" => Ground::new(def),
            _ => Ground::named(&self.catalogue, name)?,
        };
        if let Some(hardness) = hardness {
            ground.hardness = hardness;
        }
        *chunk.at_mut(p, size) = ground;
        chunk.set_present(p, size, true);
        if was_absent {
            let col = p.column();
            let depth = self.at(col).depth - 1;
            self.set_cell_depth(col, depth);
        }
        self.underground.mark_changed(p.column());
        self.sync_mining_column(p.column())
    }
    pub fn clear_mining_ground(&mut self, p: Position, depth: i32) -> Result<()> {
        let old_depth = self.at(p).depth;
        if old_depth >= depth {
            return Ok(());
        }
        for z in old_depth..depth {
            self.ensure_mining_chunk(z)?;
            let size = self.size;
            self.underground.chunk_mut(z).unwrap().set_present(
                Point::new(p.x, p.y, z),
                size,
                false,
            );
        }
        self.set_cell_depth(p, depth);
        self.underground.maximum_uncovered_depth =
            self.underground.maximum_uncovered_depth.max(depth);
        self.sync_mining_column(p)?;
        self.remove_entity(p, true)?;
        self.underground.mark_changed(p);
        Ok(())
    }
    pub fn clear_mining_with_caveins(&mut self, around: Position, depth: i32) -> Result<()> {
        self.clear_mining_ground(around, depth)?;
        let mut ensured = i32::MIN;
        let mut auto_positions = [Position::default(); 4];
        let mut non_auto = [Position::default(); 4];
        let mut non_auto_len = 0usize;
        let mut auto_len = 0usize;
        for p in neighbors4(around) {
            if self.size.contains(p) {
                let p_depth = self.at(p).depth;
                let cidx = p_depth.div_euclid(16);
                if cidx != ensured {
                    self.ensure_mining_chunk(p_depth)?;
                    ensured = cidx;
                }
                let ground = self.underground.at(Point::new(p.x, p.y, p_depth));
                if ground.definition.is_none() {
                    return Err(Error("NullReferenceException".into()));
                }
                if ground.autodestroy() {
                    auto_positions[auto_len] = p;
                    auto_len += 1;
                } else {
                    non_auto[non_auto_len] = p;
                    non_auto_len += 1;
                }
            }
        }
        for &p in &auto_positions[..auto_len] {
            self.clear_mining_ground(p, depth - 1)?;
            ensured = i32::MIN;
        }
        let mut queue = PosQueue::new();
        for &p in &non_auto[..non_auto_len] {
            queue.push(p);
        }
        for p in diagonals(around) {
            if self.size.contains(p) {
                queue.push(p);
            }
        }
        let dirs = [
            Position::new(1, 0),
            Position::new(0, 1),
            Position::new(-1, 0),
            Position::new(0, -1),
        ];
        for d in 0..4 {
            for i in 0..4 {
                let p = Position::new(
                    around.x - 2 * dirs[d].x - 2 * dirs[(d + 1) % 4].x + i * dirs[d].x,
                    around.y - 2 * dirs[d].y - 2 * dirs[(d + 1) % 4].y + i * dirs[d].y,
                );
                if self.size.contains(p) && p.x - around.x != p.y - around.y {
                    queue.push(p);
                }
            }
        }
        let eight = match self.ids.cave_in_eight {
            Some(value) => value,
            None => {
                let cave = self
                    .catalogue
                    .design
                    .object("caveIn")
                    .map_err(|e| Error(e.to_string()))?;
                cave.integer("neighborsInStabilityPropagation")
                    .map_err(|e| Error(e.to_string()))?
                    == 1
            }
        };
        let w = self.size.width;
        let h = self.size.height;
        while let Some(p) = queue.pop() {
            let p_depth = self.cells[(p.y * w + p.x) as usize].depth;
            let maximum = if p.x > 0 && p.x + 1 < w && p.y > 0 && p.y + 1 < h {
                let r0 = ((p.y - 1) * w) as usize;
                let r1 = (p.y * w) as usize;
                let r2 = ((p.y + 1) * w) as usize;
                let x = p.x as usize;
                let m4 = self.cells[r0 + x]
                    .depth
                    .max(self.cells[r2 + x].depth)
                    .max(self.cells[r1 + x - 1].depth)
                    .max(self.cells[r1 + x + 1].depth)
                    .max(0);
                if eight {
                    m4.max(self.cells[r0 + x - 1].depth)
                        .max(self.cells[r0 + x + 1].depth)
                        .max(self.cells[r2 + x - 1].depth)
                        .max(self.cells[r2 + x + 1].depth)
                } else {
                    m4
                }
            } else {
                let mut m = 0;
                let mut positions = [Position::default(); 8];
                let count = if eight {
                    for (slot, neighbor) in positions.iter_mut().zip(neighbors8(p)) {
                        *slot = neighbor;
                    }
                    8
                } else {
                    for (slot, neighbor) in positions.iter_mut().zip(neighbors4(p)) {
                        *slot = neighbor;
                    }
                    4
                };
                for &n in &positions[..count] {
                    if self.size.contains(n) {
                        m = m.max(self.cells[(n.y * w + n.x) as usize].depth);
                    }
                }
                m
            };
            if p_depth >= maximum {
                continue;
            }
            for z in (p_depth..maximum).rev() {
                let cidx = z.div_euclid(16);
                if cidx != ensured {
                    self.ensure_mining_chunk(z)?;
                    ensured = cidx;
                }
                if self.underground.at(Point::new(p.x, p.y, z)).stability < maximum - z {
                    self.clear_mining_ground(p, z + 1)?;
                    ensured = i32::MIN;
                    if eight {
                        for n in neighbors8(p) {
                            if self.size.contains(n)
                                && self.cells[(n.y * w + n.x) as usize].depth < z + 1
                            {
                                queue.push(n);
                            }
                        }
                    } else {
                        for n in neighbors4(p) {
                            if self.size.contains(n)
                                && self.cells[(n.y * w + n.x) as usize].depth < z + 1
                            {
                                queue.push(n);
                            }
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    }
    pub fn remove_mining_topsoil(&mut self, p: Position, amount: i32) -> Result<()> {
        let depth = self.at(p).depth;
        let ground = self.mining_ground(Point::new(p.x, p.y, depth))?;
        self.ensure_mining_chunk(depth + amount)?;
        let size = self.size;
        let target = Point::new(p.x, p.y, depth + amount);
        let chunk = self.underground.chunk_mut(target.z).unwrap();
        *chunk.at_mut(target, size) = ground;
        chunk.set_present(target, size, true);
        for z in depth..depth + amount {
            self.ensure_mining_chunk(z)?;
            self.underground.chunk_mut(z).unwrap().set_present(
                Point::new(p.x, p.y, z),
                size,
                false,
            );
        }
        self.set_cell_depth(p, depth + amount);
        if let Some(id) = self.at(p).entity
            && let Some(entity) = self.entity_mut(id)
        {
            entity.depth = target.z;
        }
        self.sync_mining_column(p)
    }
    pub fn can_push_mining(&mut self, drone: usize, direction: Direction) -> Result<bool> {
        let p = self
            .drones
            .get(drone)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error("invalid_drone".into()))?
            .position;
        let depth = self.at(p).depth;
        self.ensure_mining_chunk(depth)?;
        let pushable = {
            let ground = self.underground.at(Point::new(p.x, p.y, depth));
            if ground.definition.is_none() {
                return Err(Error("NullReferenceException".into()));
            }
            ground.pushable()
        };
        let target = self.size.wrap(p.offset(direction));
        Ok(pushable && self.at(target).depth.wrapping_sub(1) >= depth)
    }
    pub fn push_mining(&mut self, drone: usize, direction: Direction) -> Result<bool> {
        let p = self
            .drones
            .get(drone)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error("invalid_drone".into()))?
            .position;
        let depth = self.at(p).depth;
        let from = Point::new(p.x, p.y, depth);
        self.ensure_mining_chunk(depth)?;
        let target = self.size.wrap(p.offset(direction));
        let target_depth = self.at(target).depth;
        let pushable = {
            let ground = self.underground.at(from);
            if ground.definition.is_none() {
                return Err(Error("NullReferenceException".into()));
            }
            ground.pushable()
        };
        if !(pushable && target_depth.wrapping_sub(1) >= depth) {
            #[cfg(feature = "ordinary-farm")]
            if self.controller_events.attached()
                && target_depth.wrapping_sub(1) < depth
                && self
                    .underground
                    .existing(from)
                    .is_some_and(|g| g.is("mushroom"))
            {
                self.controller_events.achievement("PUSH_MUSHROOM_BLOCKED");
            }
            return Ok(false);
        }
        let to = Point::new(target.x, target.y, target_depth - 1);
        let ground = self.underground.at(from).clone();
        self.ensure_mining_chunk(to.z)?;
        let size = self.size;
        *self.underground.chunk_mut(to.z).unwrap().at_mut(to, size) = ground.clone();
        self.underground
            .chunk_mut(from.z)
            .unwrap()
            .set_present(from, size, false);
        self.underground
            .chunk_mut(to.z)
            .unwrap()
            .set_present(to, size, true);
        self.set_cell_depth(p, self.at(p).depth + 1);
        self.set_cell_depth(target, self.at(target).depth - 1);
        self.sync_mining_column(p)?;
        self.sync_mining_column(target)?;
        self.remove_entity(p, false)?;
        self.underground.mark_changed(p);
        self.underground.mark_changed(target);
        if ground.is("mushroom") {
            let lower = self.mining_ground(to.offset(Point::new(0, 0, 1)))?;
            if self.mining.mushrooms.matching(&ground, &lower) {
                self.clear_mining_ground(target, to.z + 2)?;
                let amount = 1_i32
                    .wrapping_shl(self.num_unlocked("mushrooms").wrapping_sub(1) as u32)
                    .max(1) as f64;
                self.collect_mining_item("mushroom", amount)?;
                #[cfg(feature = "ordinary-farm")]
                if let (
                    Variant::Mushroom { stratum: a, .. },
                    Variant::Mushroom { stratum: b, .. },
                ) = (ground.variant, lower.variant)
                {
                    if a != b {
                        self.controller_events.achievement("MUSHROOM_STARTUM_SKIP");
                    } else if self
                        .mining
                        .mushrooms
                        .strata
                        .get(&a)
                        .is_some_and(|s| 100.0_f32 * s.matched as f32 / s.total as f32 > 95.0)
                    {
                        self.controller_events
                            .achievement("MUSHROOM_STRATUM_OPTIMAL");
                    }
                }
            }
        }
        self.reset_mining_flight_height(drone, true)?;
        Ok(true)
    }
    pub fn place_mining_block(&mut self, drone: usize, name: &str) -> Result<()> {
        let p = self
            .drones
            .get(drone)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error("invalid_drone".into()))?
            .position;
        let old_depth = self.at(p).depth;
        let position = Point::new(p.x, p.y, old_depth - 1);
        self.remove_entity(p, false)?;
        self.set_mining_ground(position, name, None)?;
        if name == "sand" && !self.mining_sand_supported(position) {
            self.clear_mining_ground(p, old_depth)?;
        } else if matches!(name, "sand" | "block_red" | "block_green" | "block_blue") {
            self.complete_mining_pyramid(position)?;
        }
        let depth = self.at(self.drones[drone].as_ref().unwrap().position).depth;
        self.drones[drone].as_mut().unwrap().depth = depth;
        self.reset_mining_flight_height(drone, false)?;
        #[cfg(feature = "ordinary-farm")]
        {
            self.controller_events.stat("total_placed_blocks", 1);
            if matches!(name, "block_red" | "block_green" | "block_blue") {
                self.controller_events.stat("total_placed_color_blocks", 1);
            }
            if position.z <= -150 {
                self.controller_events.achievement("REACH_HEIGHT");
            }
        }
        Ok(())
    }
    fn mining_sand_supported(&self, p: Point) -> bool {
        let below = p.offset(Point::new(0, 0, 1));
        match self
            .underground
            .existing(below)
            .and_then(|g| g.definition.as_deref())
        {
            Some("limestone") => true,
            Some("sand") => neighbors8(p.column()).all(|n| {
                self.underground
                    .existing(Point::new(n.x, n.y, below.z))
                    .is_some_and(|g| g.is("sand") || g.is("limestone"))
            }),
            _ => false,
        }
    }
    pub(crate) fn collect_mining_item(&mut self, name: &str, amount: f64) -> Result<()> {
        let id = self
            .catalogue
            .item_id(name)
            .map_err(|e| Error(e.to_string()))?;
        self.collect_single(id, amount)
    }
    pub fn complete_mining_pyramid(&mut self, p: Point) -> Result<bool> {
        let Some(index) = self
            .mining
            .pyramids
            .iter()
            .position(|pyramid| pyramid.contains(p))
        else {
            return Ok(false);
        };
        let pyramid = self.mining.pyramids[index].clone();
        let mut kind = None;
        for y in 0..pyramid.base_width {
            for x in 0..pyramid.base_width {
                let top = pyramid.corner.z - pyramid_height(x, y, pyramid.base_width);
                for z in (top + 1..=pyramid.corner.z).rev() {
                    self.ensure_mining_chunk(z)?;
                    let point = Point::new(pyramid.corner.x + x, pyramid.corner.y + y, z);
                    let Some(ground) = self.underground.existing(point) else {
                        return Ok(false);
                    };
                    let current = match ground.definition.as_deref() {
                        Some("sand") => PyramidType::Sand,
                        Some("block_red" | "block_green" | "block_blue") => PyramidType::Color,
                        _ => return Ok(false),
                    };
                    if kind.is_some_and(|value| value != current) {
                        return Ok(false);
                    }
                    kind = Some(current);
                }
                self.ensure_mining_chunk(top)?;
                let above = Point::new(pyramid.corner.x + x, pyramid.corner.y + y, top);
                if self
                    .underground
                    .chunk(top)
                    .unwrap()
                    .present(above, self.size)
                {
                    return Ok(false);
                }
            }
        }
        self.mining.pyramids.remove(index);
        for x in pyramid.corner.x..pyramid.corner.x + pyramid.base_width {
            for y in pyramid.corner.y..pyramid.corner.y + pyramid.base_width {
                self.clear_mining_ground(Position::new(x, y), pyramid.corner.z + 1)?;
            }
        }
        let center = Position::new(
            pyramid.corner.x + pyramid.base_width / 2,
            pyramid.corner.y + pyramid.base_width / 2,
        );
        let amount = pyramid.base_width as f64
            * pyramid.base_width as f64
            * 1_i32
                .wrapping_shl(self.num_unlocked("pyramid").wrapping_sub(1) as u32)
                .max(1) as f64
            * 0.25;
        let id = self.set_entity(center, "sunflower")?;
        if let Kind::Sunflower {
            pyramid_yield,
            pyramid_size,
            ..
        } = &mut self.entity_mut(id).unwrap().kind
        {
            *pyramid_yield = Some(amount);
            *pyramid_size = pyramid.height - 1;
        }
        let mut growth = self.entity_mut(id).unwrap().growth.take().unwrap();
        let grown = growth.instagrow(&mut self.clock);
        self.entity_mut(id).unwrap().growth = Some(growth);
        if grown {
            self.fully_grown(id)?;
        }
        #[cfg(feature = "ordinary-farm")]
        {
            if pyramid.base_width >= 29 {
                self.controller_events.achievement("RESTORE_MAX_PYRAMID");
            }
            if kind == Some(PyramidType::Color) {
                self.controller_events.achievement("RESTORE_COLOR_PYRAMID");
            }
        }
        Ok(true)
    }
}
