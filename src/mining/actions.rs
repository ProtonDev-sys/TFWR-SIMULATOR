use super::*;
use crate::{
    surface::{Outcome, Value, World},
    world::Direction,
};
#[derive(Clone, Debug)]
pub enum Action {
    Dig,
    DigDirection(Direction),
    Hardness(Option<Direction>),
    Stability(Option<Direction>),
    ProspectIron,
    ProspectQuartz,
    Push(Direction),
    CanPush(Direction),
    Place(String),
    Jump(Vec<String>),
}
impl World {
    pub fn mining_action(&mut self, drone: usize, action: Action) -> Result<Outcome> {
        self.settle_fields()?;
        let position = self
            .drones
            .get(drone)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error("invalid_drone".into()))?
            .position;
        let mut operations = self.operation_ops;
        let mut charges_power = true;
        let value = match action {
            Action::Hardness(direction) | Action::Stability(direction) => {
                let hardness = matches!(action, Action::Hardness(_));
                let target = self.mining_sense(position, direction)?;
                if !self.size.contains(target) {
                    Value::None
                } else {
                    let ground = self.mining_ground_ref(Point::new(
                        target.x,
                        target.y,
                        self.at(target).depth,
                    ))?;
                    Value::Number(if hardness {
                        ground.hardness
                    } else {
                        ground.stability
                    } as f64)
                }
            }
            Action::CanPush(direction) => Value::Bool(self.can_push_mining(drone, direction)?),
            Action::Push(direction) => {
                let success = self.push_mining(drone, direction)?;
                if success {
                    operations = self.action_ops;
                }
                Value::Bool(success)
            }
            Action::Place(name) => {
                let definition = self
                    .catalogue
                    .grounds
                    .get(&name)
                    .ok_or_else(|| Error("unknown_ground".into()))?;
                let block = self
                    .ids
                    .block_item
                    .ok_or_else(|| Error("unknown_item:block".into()))?;
                if !definition.allowed_to_place_manually || !self.stock.contains_item(block, 1.0) {
                    Value::Bool(false)
                } else {
                    if self.drones[drone].as_ref().unwrap().depth
                        <= self.mining_place_min_depth()?
                    {
                        return Err(Error("error_place_too_high".into()));
                    }
                    self.place_mining_block(drone, &name)?;
                    self.stock.remove_item(block, 1.0);
                    operations = self.action_ops;
                    Value::Bool(true)
                }
            }
            Action::ProspectIron => self.prospect_mining(position, false)?,
            Action::ProspectQuartz => self.prospect_mining(position, true)?,
            Action::Dig | Action::DigDirection(_) => {
                if self.leaderboard_type != crate::assets::LeaderboardType::None
                    && !self.underground.generation.enabled
                {
                    return Err(Error("error_dig_not_allowed".into()));
                }
                charges_power = false;
                let direction = if let Action::DigDirection(direction) = action {
                    Some(direction)
                } else {
                    None
                };
                let target = self.mining_sense(position, direction)?;
                let depth = self.at(position).depth + if direction.is_none() { 1 } else { 0 };
                if !self.size.contains(target) || self.at(target).depth >= depth {
                    Value::Bool(false)
                } else {
                    let point = Point::new(target.x, target.y, self.at(target).depth);
                    let ground = self.mining_ground(point)?;
                    operations =
                        (ground.hardness as f64 / self.op_duration.seconds() / self.digging_speed)
                            .ceil();
                    if ground.hardness < 10000000 {
                        #[cfg(feature = "ordinary-farm")]
                        let maximum_before = self.underground.maximum_uncovered_depth;
                        self.begin_mining_dig(drone, target, &ground, &mut operations)?;
                        let do_caveins = match self.ids.do_caveins {
                            Some(value) => value,
                            None => self
                                .catalogue
                                .design
                                .object("caveIn")
                                .map_err(|e| Error(e.to_string()))?
                                .boolean("doCaveins")
                                .map_err(|e| Error(e.to_string()))?,
                        };
                        if do_caveins {
                            self.clear_mining_with_caveins(target, depth)?;
                        } else {
                            self.clear_mining_ground(target, depth)?;
                        }
                        self.after_mining_dig(drone, target, &ground)?;
                        #[cfg(feature = "ordinary-farm")]
                        {
                            let maximum = self.underground.maximum_uncovered_depth;
                            if maximum > maximum_before {
                                self.controller_events
                                    .stat("total_depth", maximum - maximum_before);
                            }
                            if maximum >= 10000 {
                                self.controller_events.achievement("REACH_DEPTH");
                            }
                        }
                        let next = Point::new(target.x, target.y, depth);
                        let is_pyramid_block = matches!(
                            self.mining_ground_ref(next)?.definition.as_deref(),
                            Some("sand" | "block_red" | "block_green" | "block_blue")
                        );
                        if is_pyramid_block {
                            self.complete_mining_pyramid(next)?;
                        }
                    }
                    Value::Bool(true)
                }
            }
            Action::Jump(features) => {
                if !matches!(
                    self.leaderboard_type,
                    crate::assets::LeaderboardType::None
                        | crate::assets::LeaderboardType::Simulation
                ) {
                    return Err(Error("error_jump_not_allowed".into()));
                }
                self.jump_mining(&features)?;
                operations = self.action_ops;
                Value::None
            }
        };
        Ok(Outcome {
            value,
            operations,
            clear_spawned: false,
            charges_power,
        })
    }
    fn mining_sense(&self, p: Position, direction: Option<Direction>) -> Result<Position> {
        let Some(direction) = direction else {
            return Ok(p);
        };
        let target = p.offset(direction);
        let wrap = match self.ids.allow_wrapping_dig {
            Some(value) => value,
            None => self
                .catalogue
                .design
                .object("caveIn")
                .map_err(|e| Error(e.to_string()))?
                .boolean("allowWrappingDigAndMeasure")
                .map_err(|e| Error(e.to_string()))?,
        };
        Ok(if wrap { self.size.wrap(target) } else { target })
    }
    pub fn mining_place_min_depth(&self) -> Result<i32> {
        let fields = self
            .catalogue
            .design
            .object("farmRenderer")
            .map_err(|e| Error(e.to_string()))?;
        let single = |key: &str| {
            fields
                .single(key)
                .map(|v| v as f64)
                .map_err(|e| Error(e.to_string()))
        };
        let n = (self.size.width.max(self.size.height) - 1).max(0) as f64;
        let height = (single("fogHeight")? - n * single("fogHeightPerGridCell")?) as f32;
        let fade = (single("fogFadeDistance")? + n * single("fogFadePerGridCell")?) as f32;
        let extra = match (self.size.width, self.size.height) {
            (1, 1) => 0.0,
            (1, 3) => 1.0,
            (3, 3) => 2.0,
            (4, 4) => 3.0,
            _ => 4.0,
        };
        let maximum = self.cells.iter().map(|c| c.depth).max().unwrap_or(0) as f32;
        let sum = self.cells.iter().map(|c| c.depth as i64).sum::<i64>();
        let average = (sum as f32 as f64 / self.cells.len() as f32 as f64) as f32;
        let candidate = (maximum as f64 + height as f64 - 0.5 * fade as f64 + extra) as f32;
        let offset = average.max(candidate);
        let balancing = self
            .catalogue
            .design
            .object("balancingDesignConstants")
            .map_err(|e| Error(e.to_string()))?;
        Ok((offset as f64).round_ties_even() as i32
            + balancing
                .integer("placeMinDepthBelowOffset")
                .map_err(|e| Error(e.to_string()))?)
    }
    pub(crate) fn begin_mining_dig(
        &mut self,
        drone: usize,
        p: Position,
        ground: &Ground,
        ops: &mut f64,
    ) -> Result<()> {
        let (drop_pair, controller_kind) = {
            let definition = ground
                .definition
                .as_deref()
                .and_then(|n| self.catalogue.grounds.get(n))
                .ok_or_else(|| Error("NullReferenceException".into()))?;
            let pair = if let Some(item) = if matches!(
                ground.variant,
                Variant::TreasureCleared | Variant::TreasureBroken
            ) {
                Some(0)
            } else {
                definition.drop_item
            } {
                let level = self.num_unlocked(&definition.yield_upgrade);
                let multiplier = if definition.yield_upgrade.is_empty() {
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
                Some((item, definition.drop_amount * multiplier as f64))
            } else {
                None
            };
            let kind = match definition.controller.as_str() {
                "Sweeper" => 1u8,
                "TreasureMap" | "Mushroom" | "Pyramid" | "" | "Pumpkin" => 0u8,
                other => return Err(Error(format!("unknown_ground_controller:{other}"))),
            };
            (pair, kind)
        };
        let mut drop_pair = drop_pair;
        if self
            .at(p)
            .entity
            .and_then(|id| self.entity(id))
            .is_some_and(|e| self.entity_def(e).name == "dynamite")
        {
            *ops = self.action_ops.min(*ops);
            drop_pair = None;
            let energy = self.mining_explosion_energy()?;
            self.explode_mining(
                Point::new(p.x, p.y, self.at(p).depth),
                energy,
                0.2_f32,
                false,
            )?;
        }
        if controller_kind == 1 {
            self.sweeper_on_dig(drone, p)?;
        }
        let depth = self.at(self.drones[drone].as_ref().unwrap().position).depth;
        let end = self.clock.now + self.op_duration * (*ops);
        let drone_data = self.drones[drone].as_mut().unwrap();
        drone_data.depth = depth;
        drone_data.digging_end = end;
        let equip_mining_hat = drone_data.default_hat && drone_data.hat == "straw_hat";
        #[cfg(feature = "ordinary-farm")]
        let unsafe_hat = !drone_data.default_hat && drone_data.hat != "mining_hat";
        self.reset_mining_flight_height(drone, false)?;
        if equip_mining_hat {
            self.change_hat(drone, "mining_hat", true)?;
        }
        #[cfg(feature = "ordinary-farm")]
        if unsafe_hat {
            self.controller_events.achievement("MINING_HELMET_UNSAFE");
        }
        if self.drones[drone].as_ref().unwrap().hat == "explosive_drill" {
            let item = self
                .ids
                .dynamite_item
                .ok_or_else(|| Error("unknown_item:dynamite".into()))?;
            if self.stock.remove_item(item, 1.0) {
                let energy = self.mining_explosion_energy()?;
                self.explode_mining(
                    Point::new(p.x, p.y, self.at(p).depth),
                    energy,
                    0.2_f32,
                    true,
                )?;
                *ops = self.action_ops.min(*ops);
                #[cfg(feature = "ordinary-farm")]
                self.controller_events.achievement("EXPLOSIVE_DRILL");
            }
        }
        #[cfg(feature = "ordinary-farm")]
        let petrified = if ground.is("petrified_pumpkin") {
            self.catalogue.item_id("pumpkin").ok().and_then(|id| {
                drop_pair
                    .filter(|(i, n)| *i == id && *n > 0.0)
                    .map(|(_, n)| n)
            })
        } else {
            None
        };
        if let Some((item, amount)) = drop_pair
            && amount != 0.0
        {
            self.collect_single(item, amount)?;
        }
        #[cfg(feature = "ordinary-farm")]
        if let Some(amount) = petrified {
            self.controller_events
                .stat("total_petrified_pumpkin", crate::numeric::mono_i32(amount));
        }
        Ok(())
    }
    pub(crate) fn after_mining_dig(
        &mut self,
        drone: usize,
        p: Position,
        ground: &Ground,
    ) -> Result<()> {
        let controller = match ground
            .definition
            .as_deref()
            .and_then(|n| self.catalogue.grounds.get(n))
            .map(|d| d.controller.as_str())
        {
            Some("Sweeper") => 1u8,
            Some("TreasureMap") => 2u8,
            _ => 0u8,
        };
        if controller == 1 {
            let above = self.mining_ground_ref(Point::new(p.x, p.y, self.at(p).depth - 1))?;
            if is_mine(above) {
                self.set_entity(p, "dynamite")?;
            }
        } else if controller == 2 {
            self.map_after_mining_dig(drone, p)?;
        }
        Ok(())
    }
    fn prospect_mining(&mut self, p: Position, quartz: bool) -> Result<Value> {
        let cost = self
            .catalogue
            .prospect_cost(quartz)
            .map_err(|e| Error(e.to_string()))?;
        if !self.stock.remove(Some(cost)) {
            return Ok(Value::None);
        }
        #[cfg(feature = "ordinary-farm")]
        self.controller_events.stat("total_prospecting", 1);
        let origin = Point::new(p.x, p.y, self.at(p).depth);
        let mut closest = None;
        let mut distance = f64::INFINITY;
        for chunk_index in (origin.z.div_euclid(16) - 2).max(0)..=origin.z.div_euclid(16) + 2 {
            self.ensure_mining_chunk(chunk_index * 16)?;
            let Some(chunk) = self.underground.chunk(chunk_index * 16) else {
                continue;
            };
            for candidate in chunk
                .ore_cache
                .get(if quartz { "quartz" } else { "iron" })
                .into_iter()
                .flatten()
            {
                if !chunk.present(*candidate, self.size)
                    || !chunk
                        .at(*candidate, self.size)
                        .is(if quartz { "quartz" } else { "iron" })
                {
                    continue;
                }
                let delta = candidate.minus(origin);
                let metric = if quartz {
                    ((delta.x * delta.x + delta.y * delta.y + delta.z * delta.z) as f64).sqrt()
                        as f32 as f64
                } else {
                    ((delta.x.abs() + delta.y.abs()) + candidate.z
                        - self.at(candidate.column()).depth) as f64
                };
                if metric <= 32.0 && metric < distance {
                    distance = metric;
                    closest = Some(*candidate);
                }
            }
        }
        let Some(closest) = closest else {
            return Ok(Value::None);
        };
        if quartz {
            return Ok(Value::Number(distance));
        }
        let mut best = i32::MAX;
        let mut result = Value::None;
        for (distance, direction) in [
            (p.x - closest.x, Direction::West),
            (closest.x - p.x, Direction::East),
            (p.y - closest.y, Direction::South),
            (closest.y - p.y, Direction::North),
        ] {
            if distance > 0 && distance < best {
                best = distance;
                result = Value::Direction(direction as u8);
            }
        }
        Ok(result)
    }
}
