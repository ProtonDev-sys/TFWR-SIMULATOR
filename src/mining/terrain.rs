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
            for (index, cell) in self.cells.iter_mut().enumerate() {
                let Position { x, y } = self.size.position(index);
                let ground = self.underground.at(Point::new(x, y, cell.depth));
                cell.ground = ground.name;
                cell.hardness = ground.hardness;
            }
        }
        Ok(())
    }
    pub fn ensure_surface_ground(&mut self, p: Position) -> Result<()> {
        if self.settled(p).is_none() {
            self.ensure_mining_chunk(self.at(p).depth)?;
            self.sync_mining_column(p)?;
        }
        Ok(())
    }
    /// Whether what lies at a cell's depth is destroyed when something is dug
    /// beside it, if the cell is known to have it.
    #[inline]
    fn settled(&self, p: Position) -> Option<bool> {
        let index = self.size.index(p);
        let falls = self.underground.settled[index]?;
        debug_assert!({
            let cell = &self.cells[index];
            let ground = self.underground.at(Point::new(p.x, p.y, cell.depth));
            self.underground.chunk(cell.depth).is_some()
                && ground.name != Name::NONE
                && (cell.ground, cell.hardness) == (ground.name, ground.hardness)
                && falls == ground.autodestroy()
        });
        Some(falls)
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
        let known = self.underground.chunk(depth).is_some() && ground.name != Name::NONE;
        let falls = known.then_some(ground.autodestroy());
        let index = self.size.index(p);
        let cell = &mut self.cells[index];
        cell.ground = ground.name;
        cell.hardness = ground.hardness;
        self.underground.settled[index] = falls;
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
        self.relief.disturb_all();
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
                .is(Name::GRASSLAND)
        {
            self.set_mining_ground(Point::new(p.x, p.y, depth), Name::GRASSLAND, None)?;
        }
        self.sync_mining_column(p)
    }
    /// Terrain-only helper for fixture construction. Gameplay clear/jump instead
    /// interleave initialize_mining_column with live entity callbacks.
    pub fn reset_mining_terrain(&mut self, starting_chunk: i32) -> Result<()> {
        self.mining.clear(self.num_unlocked("treasure_map"));
        self.begin_mining_terrain_reset();
        for index in 0..self.cells.len() {
            let p = self.size.position(index);
            self.initialize_mining_column(p, starting_chunk)?;
        }
        self.underground.maximum_uncovered_depth = starting_chunk.wrapping_mul(16);
        Ok(())
    }
    pub fn set_mining_ground(&mut self, p: Point, name: Name, hardness: Option<i32>) -> Result<()> {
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
                let def = self
                    .catalogue
                    .ground(name)
                    .ok_or_else(|| Error(format!("unknown_ground:{name}")))?;
                if existing.hardness == def.max_hardness
                    && existing.stability == def.stability
                    && !def.is_mushroom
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
        let mut ground = Ground::named(&self.catalogue, name)?;
        if let Some(hardness) = hardness {
            ground.hardness = hardness;
        }
        *chunk.at_mut(p, size) = ground;
        chunk.set_present(p, size, true);
        self.relief.disturb(p.column());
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
        self.underground.mark_changed(p);
        self.sync_mining_column(p)?;
        self.remove_entity(p, true)
    }
    pub fn clear_mining_with_caveins(&mut self, around: Position, depth: i32) -> Result<()> {
        self.clear_mining_ground(around, depth)?;
        let mut auto_positions = [Position::default(); 4];
        let mut non_auto = [Position::default(); 4];
        let mut non_auto_len = 0usize;
        let mut auto_len = 0usize;
        for p in neighbors4(around) {
            if self.size.contains(p) {
                let falls = match self.settled(p) {
                    Some(falls) => falls,
                    None => {
                        self.ensure_surface_ground(p)?;
                        let depth = self.at(p).depth;
                        let ground = self.underground.at(Point::new(p.x, p.y, depth));
                        if ground.name == Name::NONE {
                            return Err(Error("NullReferenceException".into()));
                        }
                        ground.autodestroy()
                    }
                };
                if falls {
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
        }
        /// Where cave-ins may start besides the four neighbors and then the
        /// other columns around.
        const FAR: [(i32, i32); 14] = [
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
        // In the order of `neighbors4` and `neighbors8`.
        let row = self.relief.row;
        let four = [row, 1, -row, -1];
        let all = [row, row + 1, 1, 1 - row, -row, -row - 1, -1, row - 1];
        let beside: &[i32] = if eight { &all } else { &four };
        // Where cave-ins may start: not at columns that stand.
        let center = self.relief.index(around);
        let mut start = [0; 22];
        let mut starts = 0;
        if auto_len == 0 && self.relief.stands_around(center, eight) {
            debug_assert!(
                all.iter()
                    .all(|offset| self.stands(center + offset, beside))
            );
            self.relief.settle_around(center);
        } else {
            for &p in &non_auto[..non_auto_len] {
                start[starts] = self.relief.index(p);
                starts += 1;
            }
            for offset in [row + 1, 1 - row, -row - 1, row - 1] {
                start[starts] = center + offset;
                starts += 1;
            }
        }
        if self.relief.loose_around(center) {
            for (x, y) in FAR {
                start[starts] = center + y * row + x;
                starts += 1;
            }
        }
        let mut start = start[..starts].iter();
        let mut queue = Queue::new();
        let mut ensured = i32::MIN;
        while let Some(index) = start.next().copied().or_else(|| queue.pop()) {
            let column = index as usize;
            if self.relief.loose[column] == 0 {
                debug_assert!(self.stands(index, beside));
                continue;
            }
            let depth = self.relief.at(index);
            if depth == Relief::OUTSIDE {
                self.relief.loose[column] = 0;
                continue;
            }
            let maximum = self.relief.deepest_beside(index, eight);
            if depth >= maximum || maximum <= self.relief.firm[column] {
                self.relief.loose[column] = 0;
                debug_assert!(self.stands(index, beside));
                continue;
            }
            let p = self.relief.position(index);
            let unstable = self.unstable_depth(p, depth, maximum, &mut ensured)?;
            // What is left of it stands.
            self.relief.firm[column] = maximum;
            let Some(z) = unstable else {
                self.relief.loose[column] = 0;
                continue;
            };
            self.clear_mining_ground(p, z + 1)?;
            ensured = i32::MIN;
            for offset in beside {
                let index = index + offset;
                let depth = self.relief.at(index);
                if depth != Relief::OUTSIDE && depth < z + 1 {
                    queue.push(index);
                }
            }
        }
        Ok(())
    }
    /// Whether a column stands, worked out anew.
    fn stands(&self, index: i32, beside: &[i32]) -> bool {
        if self.relief.at(index) == Relief::OUTSIDE {
            return true;
        }
        let deepest = beside.iter().map(|offset| self.relief.at(index + offset));
        let maximum = deepest.max().unwrap_or(0);
        let Position { x, y } = self.relief.position(index);
        (self.relief.at(index)..maximum)
            .all(|z| self.underground.at(Point::new(x, y, z)).stability >= maximum - z)
    }
    /// The lowest block of a column above `maximum` that cannot carry what is
    /// left of the column's side.
    #[inline]
    fn unstable_depth(
        &mut self,
        p: Position,
        depth: i32,
        maximum: i32,
        ensured: &mut i32,
    ) -> Result<Option<i32>> {
        let mut end = maximum;
        while end > depth {
            let index = (end - 1).div_euclid(16);
            if index != *ensured {
                self.ensure_mining_chunk(end - 1)?;
                *ensured = index;
            }
            let top = index * 16;
            let start = depth.max(top);
            let chunk = self.underground.chunk(top).expect("generated chunk");
            let blocks = &chunk.column(p, self.size)[(start - top) as usize..(end - top) as usize];
            if let Some(found) = (start..end)
                .zip(blocks)
                .rev()
                .find(|(z, block)| block.stability < maximum - z)
            {
                return Ok(Some(found.0));
            }
            end = start;
        }
        Ok(None)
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
        self.relief.disturb(p);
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
            if ground.name == Name::NONE {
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
            if ground.name == Name::NONE {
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
                    .is_some_and(|g| g.is(Name::MUSHROOM))
            {
                self.controller_events.achievement("PUSH_MUSHROOM_BLOCKED");
            }
            return Ok(false);
        }
        let to = Point::new(target.x, target.y, target_depth - 1);
        let ground = *self.underground.at(from);
        self.ensure_mining_chunk(to.z)?;
        let size = self.size;
        *self.underground.chunk_mut(to.z).unwrap().at_mut(to, size) = ground;
        self.relief.disturb(target);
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
        if ground.is(Name::MUSHROOM) {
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
    pub fn place_mining_block(&mut self, drone: usize, name: Name) -> Result<()> {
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
        if name == Name::SAND && !self.mining_sand_supported(position) {
            self.clear_mining_ground(p, old_depth)?;
        } else if matches!(
            name,
            Name::SAND | Name::BLOCK_RED | Name::BLOCK_GREEN | Name::BLOCK_BLUE
        ) {
            self.complete_mining_pyramid(position)?;
        }
        let depth = self.at(self.drones[drone].as_ref().unwrap().position).depth;
        self.drones[drone].as_mut().unwrap().depth = depth;
        self.reset_mining_flight_height(drone, false)?;
        #[cfg(feature = "ordinary-farm")]
        {
            self.controller_events.stat("total_placed_blocks", 1);
            if matches!(name, Name::BLOCK_RED | Name::BLOCK_GREEN | Name::BLOCK_BLUE) {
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
        match self.underground.existing(below).map(|ground| ground.name) {
            Some(Name::LIMESTONE) => true,
            Some(Name::SAND) => neighbors8(p.column()).all(|n| {
                self.underground
                    .existing(Point::new(n.x, n.y, below.z))
                    .is_some_and(|g| g.is(Name::SAND) || g.is(Name::LIMESTONE))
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
                    let current = match ground.name {
                        Name::SAND => PyramidType::Sand,
                        Name::BLOCK_RED | Name::BLOCK_GREEN | Name::BLOCK_BLUE => {
                            PyramidType::Color
                        }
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
