use super::*;
use crate::{
    numeric::Duration,
    stock::Stock,
    surface::{Event as WorldEvent, World},
};

/// The blocks that an explosion reaches, in the order in which it does.
#[derive(Clone, Debug, Default)]
pub(crate) struct Blast {
    /// Each block with the energy that arrived at it so far.
    reached: Vec<(Point, f32)>,
    /// One more than a block's number in `reached` by depth and column, or 0.
    /// Zero between explosions.
    numbers: Vec<Vec<u32>>,
}
impl Blast {
    fn begin(&mut self, p: Point, energy: f32, size: Size) {
        self.reached.push((p, energy));
        if p.z >= 0 && size.contains(p.column()) {
            *self.number(p, size) = 1;
        }
    }
    #[inline(always)]
    fn number(&mut self, p: Point, size: Size) -> &mut u32 {
        let depth = p.z as usize;
        if self.numbers.len() <= depth {
            self.numbers.resize_with(depth + 1, Vec::new);
        }
        let layer = &mut self.numbers[depth];
        let columns = (size.width * size.height) as usize;
        if layer.len() < columns {
            layer.resize(columns, 0);
        }
        &mut layer[size.index(p.column())]
    }
    /// Energy arrives at a block of the farm. One that the explosion has been
    /// at takes no more.
    #[inline]
    fn heat(&mut self, p: Point, size: Size, energy: f32) {
        let count = self.reached.len() as u32;
        let number = self.number(p, size);
        if *number == 0 {
            *number = count + 1;
            self.reached.push((p, energy));
        } else {
            let index = *number as usize - 1;
            let amount = &mut self.reached[index].1;
            if !amount.is_nan() {
                *amount = (*amount as f64 + energy as f64) as f32;
            }
        }
    }
    fn end(&mut self, size: Size) {
        let mut reached = std::mem::take(&mut self.reached);
        for (p, _) in reached.drain(..) {
            if p.z >= 0 && size.contains(p.column()) {
                *self.number(p, size) = 0;
            }
        }
        self.reached = reached;
    }
}
impl World {
    pub fn mining_explosion_energy(&self) -> Result<f32> {
        let factor = self.math.pow_single(
            1.3_f32,
            self.num_unlocked("dynamite").wrapping_sub(1).max(0) as f32,
        )?;
        Ok((1000.0 * factor as f64) as f32)
    }
    pub fn explode_mining(
        &mut self,
        p: Point,
        energy: f32,
        spread: f32,
        collect: bool,
    ) -> Result<()> {
        let mut blast = std::mem::take(&mut self.mining.blast);
        let result = self.explode_blocks(p, energy, spread, collect, &mut blast);
        blast.end(self.size);
        self.mining.blast = blast;
        result
    }
    fn explode_blocks(
        &mut self,
        p: Point,
        energy: f32,
        spread: f32,
        collect: bool,
        blast: &mut Blast,
    ) -> Result<()> {
        let drops = collect.then(|| Stock::empty(self.stock.items.len()));
        let mut clear = vec![];
        blast.begin(p, energy, self.size);
        let mut ensured_chunk = i32::MIN;
        let mut next = 0;
        while let Some((point, amount)) = blast.reached.get_mut(next) {
            next += 1;
            let point = *point;
            let value = std::mem::replace(amount, f32::NAN);
            let cidx = point.z.div_euclid(16);
            if cidx != ensured_chunk {
                self.ensure_mining_chunk(point.z)?;
                ensured_chunk = cidx;
            }
            let chunk = self.underground.chunk(point.z).unwrap();
            let (hardness, is_mine_here, is_soot_here, present) = {
                let ground = chunk.at(point, self.size);
                (
                    ground.hardness,
                    is_mine(ground),
                    ground.is(Name::SOOT),
                    chunk.present(point, self.size),
                )
            };
            let mut remaining = (value as f64 - hardness as f64) as f32;
            if remaining >= 0.0 && present {
                if point != p {
                    let dynamite = self
                        .at(point.column())
                        .entity
                        .and_then(|id| self.entity(id))
                        .is_some_and(|e| self.entity_def(e).name == "dynamite")
                        && self.at(point.column()).depth == point.z;
                    if dynamite || is_mine_here || is_soot_here {
                        remaining = energy;
                    }
                }
                if collect {
                    clear.push((point.column(), point.z));
                } else {
                    self.clear_mining_with_caveins(point.column(), point.z)?;
                    ensured_chunk = i32::MIN;
                }
            }
            let shared = (remaining as f64 * spread as f64) as f32;
            if shared <= 0.0 {
                continue;
            }
            for d in NEIGHBORS4
                .into_iter()
                .chain([Point::new(0, 0, 1), Point::new(0, 0, -1)])
            {
                let neighbor = point.offset(d);
                if self.size.contains(neighbor.column()) && neighbor.z >= 0 {
                    blast.heat(neighbor, self.size, shared);
                }
            }
        }
        if let Some(mut drops) = drops {
            for &(position, depth) in &clear {
                for z in self.at(position).depth..depth {
                    let point = Point::new(position.x, position.y, z);
                    if point != p {
                        self.ensure_mining_chunk(point.z)?;
                        let ground = self.underground.at(point);
                        if let Some((item, amount)) = self.mining_ground_drop(ground)? {
                            drops.items[item] += amount;
                        }
                    }
                }
                self.clear_mining_ground(position, depth)?;
            }
            for (position, depth) in clear {
                self.clear_mining_with_caveins(position, depth)?;
            }
            self.collect(drops)?;
        }
        Ok(())
    }
    fn mining_ground_drop(&self, ground: &Ground) -> Result<Option<(usize, f64)>> {
        let definition = self
            .catalogue
            .ground(ground.name)
            .ok_or_else(|| Error("NullReferenceException".into()))?;
        let Some(id) = (if matches!(
            ground.variant,
            Variant::TreasureCleared | Variant::TreasureBroken
        ) {
            Some(0)
        } else {
            definition.drop_item
        }) else {
            return Ok(None);
        };
        let level = self.num_unlocked(&definition.yield_upgrade);
        let factor = if definition.yield_upgrade.is_empty() {
            1
        } else {
            1_i32
                .wrapping_shl(if definition.yield_upgrade == "ore_boost" {
                    level
                } else {
                    level.wrapping_sub(1)
                } as u32)
                .max(1)
        };
        Ok(Some((id, definition.drop_amount * factor as f64)))
    }
    pub(crate) fn sweeper_on_dig(&mut self, _drone: usize, p: Position) -> Result<()> {
        let point = Point::new(p.x, p.y, self.at(p).depth);
        self.ensure_mining_chunk(point.z)?;
        let (is_soot, is_dynamite) = {
            let ground = self.underground.at(point);
            (ground.is(Name::SOOT), ground.is(Name::DYNAMITE))
        };
        if is_soot {
            if self.mining.sweeper.strata.contains_key(&(point.z - 1)) {
                self.score_mining_sweeper(point.offset(Point::new(0, 0, -1)), true)?;
            }
            return Ok(());
        }
        if !is_dynamite {
            return Ok(());
        }
        if !self.mining.sweeper.strata.contains_key(&point.z) {
            self.mining.sweeper.generate(
                &mut self.underground,
                &mut self.random.worldgen,
                point,
                self.leaderboard_type == crate::assets::LeaderboardType::FarmResources,
            )?;
            if self.mining.sweeper.strata.len() == 1 {
                self.clock.schedule(
                    WorldEvent::Mining(Event::CheckMines),
                    Duration::from_seconds(0.1),
                );
            }
        }
        if is_mine(self.underground.at(point)) {
            return Ok(());
        }
        let size = self.size;
        self.underground
            .chunk_mut(point.z)
            .unwrap()
            .set_present(point, size, false);
        let count = self.apply_mining_counter(point)?;
        if count == 0 {
            let total = (size.width * size.height) as usize;
            let use_bits = total <= 1024;
            let mut visited_bits = [0u64; 16];
            let mut visited_set = (!use_bits).then(crate::fxhash::FxHashSet::default);
            let start_idx = size.index(p);
            if use_bits {
                visited_bits[start_idx / 64] |= 1 << (start_idx % 64);
            } else {
                visited_set.as_mut().unwrap().insert(point);
            }
            let mut queue = Queue::new();
            for neighbor in neighbors8(p) {
                if size.contains(neighbor) {
                    queue.push(neighbor);
                }
            }
            while let Some(candidate_col) = queue.pop() {
                let candidate = Point::new(candidate_col.x, candidate_col.y, point.z);
                let cidx = size.index(candidate_col);
                if use_bits {
                    let word = &mut visited_bits[cidx / 64];
                    let mask = 1u64 << (cidx % 64);
                    if *word & mask != 0 {
                        continue;
                    }
                    *word |= mask;
                } else if !visited_set.as_mut().unwrap().insert(candidate) {
                    continue;
                }
                let Some(ground) = self.underground.existing(candidate) else {
                    continue;
                };
                if !ground.is(Name::DYNAMITE) {
                    continue;
                }
                let mined = is_mine(ground);
                self.clear_mining_with_caveins(candidate_col, candidate.z)?;
                let cell_count = self.mining.sweeper.strata[&point.z].neighbors[cidx];
                if mined || cell_count > 0 {
                    continue;
                }
                for neighbor in neighbors8(candidate_col) {
                    if !size.contains(neighbor) {
                        continue;
                    }
                    let nidx = size.index(neighbor);
                    let seen = if use_bits {
                        visited_bits[nidx / 64] & (1u64 << (nidx % 64)) != 0
                    } else {
                        visited_set.as_ref().unwrap().contains(&Point::new(
                            neighbor.x,
                            neighbor.y,
                            candidate.z,
                        ))
                    };
                    if !seen {
                        queue.push(neighbor);
                    }
                }
            }
        }
        let stratum = self.mining.sweeper.strata.get_mut(&point.z).unwrap();
        stratum.revealed_duds += 1;
        let complete = stratum.revealed_duds >= size.width * size.height - stratum.mine_count;
        let factor = 1_i32
            .wrapping_shl(self.num_unlocked("dynamite").wrapping_sub(1) as u32)
            .max(1) as f64;
        if let Some(id) = self.ids.dynamite_item {
            self.collect_single(id, factor.ceil())?;
        } else {
            self.collect_mining_item("dynamite", factor.ceil())?;
        }
        if complete {
            self.score_mining_sweeper(point, false)?;
        }
        Ok(())
    }
    fn apply_mining_counter(&mut self, p: Point) -> Result<i32> {
        let below = p.offset(Point::new(0, 0, 1));
        self.ensure_mining_chunk(p.z)?;
        self.ensure_mining_chunk(below.z)?;
        let size = self.size;
        let mut unrevealed = false;
        let count;
        {
            let strata_map = &self.mining.sweeper.strata[&p.z].neighbors;
            let start_chunk = self.underground.start_chunk;
            let cz = (p.z.div_euclid(16) - start_chunk) as usize;
            let cb = (below.z.div_euclid(16) - start_chunk) as usize;
            if !self.underground.chunks[cb]
                .as_ref()
                .unwrap()
                .at(below, size)
                .is(Name::SOOT)
            {
                return Ok(0);
            }
            for neighbor in neighbors8(p.column()).filter(|n| size.contains(*n)) {
                let above = Point::new(neighbor.x, neighbor.y, p.z);
                let chunk_z = self.underground.chunks[cz].as_ref().unwrap();
                let is_dyn = chunk_z.at(above, size).is(Name::DYNAMITE);
                let present = chunk_z.present(above, size);
                let hidden = is_dyn && present;
                unrevealed |= hidden;
                if hidden || strata_map[size.index(neighbor)] != 0 {
                    continue;
                }
                let target = above.offset(Point::new(0, 0, 1));
                if !self.underground.chunks[cb]
                    .as_ref()
                    .unwrap()
                    .at(target, size)
                    .is(Name::SOOT)
                {
                    continue;
                }
                let any_hidden = {
                    let chunk_z = self.underground.chunks[cz].as_ref().unwrap();
                    neighbors8(neighbor).filter(|n| size.contains(*n)).any(|n| {
                        let pt = Point::new(n.x, n.y, above.z);
                        chunk_z.present(pt, size) && chunk_z.at(pt, size).is(Name::DYNAMITE)
                    })
                };
                let variant = Variant::Soot(if any_hidden { 1 } else { 0 });
                let ground = self.underground.chunks[cb]
                    .as_mut()
                    .unwrap()
                    .at_mut(target, size);
                if ground.variant != variant {
                    ground.set_variant(variant);
                    self.underground.dirty[size.index(neighbor)] = true;
                }
            }
            count = strata_map[size.index(p.column())];
            self.underground.varied = true;
            let chunk_below = self.underground.chunks[cb].as_mut().unwrap();
            chunk_below
                .at_mut(below, size)
                .set_variant(Variant::Soot(if count <= 0 {
                    u8::from(unrevealed)
                } else {
                    (count + 1) as u8
                }));
            if count > 0 {
                self.underground.dirty[size.index(p.column())] = true;
            }
        }
        Ok(count)
    }
    pub fn score_mining_sweeper(&mut self, p: Point, explode: bool) -> Result<()> {
        if !self.mining.sweeper.strata.contains_key(&p.z) {
            return Ok(());
        }
        let mut count = 0;
        for x in 0..self.size.width {
            for y in 0..self.size.height {
                let point = Point::new(x, y, p.z);
                if !self.underground.existing(point).is_some_and(is_mine) {
                    continue;
                }
                let exposed = !neighbors8(point.column()).any(|n| {
                    n != p.column()
                        && self
                            .underground
                            .existing(Point::new(n.x, n.y, p.z))
                            .is_some_and(|g| !is_mine(g))
                });
                if exposed {
                    count += 1;
                }
            }
        }
        let factor = 1_i32
            .wrapping_shl(self.num_unlocked("dynamite").wrapping_sub(1) as u32)
            .max(1) as f64;
        self.collect_mining_item("dynamite", (count as f64 * count as f64 * factor).ceil())?;
        if explode {
            self.explode_mining(p, 1000.0, 0.2_f32, false)?;
        } else {
            for x in 0..self.size.width {
                for y in 0..self.size.height {
                    self.clear_mining_with_caveins(Position::new(x, y), p.z + 1)?;
                    let below = Point::new(x, y, p.z + 1);
                    if self.mining_ground(below)?.is(Name::SOOT) {
                        self.underground
                            .at_mut_existing(below)
                            .set_variant(Variant::Soot(0));
                        self.underground.varied = true;
                        self.underground.mark_changed(below.column());
                    }
                }
            }
        }
        #[cfg(feature = "ordinary-farm")]
        if !explode {
            self.controller_events.achievement("DYNAMITE_OPTIMAL");
            if self.size.width == 32 && self.size.height == 32 && p.z >= 600 {
                self.controller_events.achievement("DYNAMITE_MAX_OPTIMAL");
            }
        }
        self.mining.sweeper.remove(p.z);
        Ok(())
    }
    pub(crate) fn check_mining_mines(&mut self) -> Result<()> {
        let depths = self.mining.sweeper.keys().collect::<Vec<_>>();
        for depth in depths {
            let map = self.mining.sweeper.strata[&depth].neighbors.clone();
            for (i, &count) in map.iter().enumerate() {
                if count >= 0 {
                    continue;
                }
                let point = Point::new(
                    i as i32 % self.size.width,
                    i as i32 / self.size.width,
                    depth,
                );
                if !self
                    .underground
                    .existing(point)
                    .is_some_and(|g| g.is(Name::DYNAMITE) && g.variant == Variant::Original)
                {
                    self.score_mining_sweeper(point, true)?;
                    break;
                }
            }
        }
        if !self.mining.sweeper.strata.is_empty() {
            self.clock.schedule(
                WorldEvent::Mining(Event::CheckMines),
                Duration::from_seconds(0.1),
            );
        }
        Ok(())
    }
}
