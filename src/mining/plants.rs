use super::*;
use crate::{
    stock::Stock,
    surface::{EntityId, Event as WorldEvent, Kind, World},
};
impl World {
    pub fn reset_mining_flight_height(&mut self, drone: usize, update_depth: bool) -> Result<()> {
        let (position, flight_height) = {
            let old = self
                .drones
                .get(drone)
                .and_then(Option::as_ref)
                .ok_or_else(|| Error("invalid_drone".into()))?;
            (old.position, old.flight_height)
        };
        let target = self
            .at(position)
            .entity
            .and_then(|id| self.entity(id))
            .map_or(1, |entity| match entity.kind {
                Kind::Bamboo { height, .. } => height.min(flight_height),
                _ => 1,
            });
        if target != flight_height {
            let depth = self.at(position).depth;
            let data = self.drones[drone].as_mut().unwrap();
            data.flight_height = target;
            if update_depth {
                data.depth = depth;
            }
        }
        Ok(())
    }
    pub fn mining_entity_restarted(&mut self, id: EntityId) -> Result<()> {
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        if !matches!(entity.kind, Kind::Bamboo { .. }) {
            return Ok(());
        }
        let position = entity.position;
        let noise = crate::opensimplex::OpenSimplexNoise::new(self.bamboo_seed as i64);
        let bias = (noise
            .evaluate2(
                position.x as f64 / 2.0 + 97.0,
                position.y as f64 / 2.0 + 97.0,
            )
            .map_err(|_| Error("IndexOutOfRangeException".into()))?
            / 2.0
            + 0.5)
            .round_ties_even() as i32;
        let mut flowers = [0; 3];
        let mut height = 1;
        for (i, flower) in flowers.iter_mut().enumerate() {
            let step = self
                .random
                .bamboo
                .between(2, 5)
                .map_err(|e| Error(e.to_string()))?
                + bias;
            height += if i == 0 { step } else { step.max(3) };
            *flower = height;
        }
        self.obstructed = true;
        if let Some(entity) = self.entity_mut(id) {
            entity.kind = Kind::Bamboo {
                flowers,
                next: 0,
                height: 1,
            };
        }
        Ok(())
    }
    pub fn mining_entity_planted(&mut self, id: EntityId) -> Result<()> {
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        if matches!(entity.kind, Kind::Rice) && self.at(entity.position).ground == Name::CLAY {
            let (position, depth) = (entity.position, entity.depth);
            self.set_mining_ground(
                Point::new(position.x, position.y, depth),
                Name::RICE_TERRACE,
                None,
            )?;
        }
        Ok(())
    }
    pub fn mining_entity_fully_grown(&mut self, id: EntityId) -> Result<()> {
        let Some(entity) = self.entity(id) else {
            return Ok(());
        };
        let (kind, position) = (entity.kind, entity.position);
        match kind {
            Kind::Rice => self.set_mining_ground(
                Point::new(position.x, position.y, self.at(position).depth),
                Name::DRY_RICE_TERRACE,
                None,
            )?,
            Kind::Bamboo { .. } => self.grow_mining_bamboo(id, None)?,
            Kind::Dynamite => {
                let depth = self.at(position).depth;
                let ground = self.mining_ground(Point::new(position.x, position.y, depth))?;
                if ground.is(Name::SOOT) {
                    self.score_mining_sweeper(Point::new(position.x, position.y, depth - 1), true)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    pub fn grow_mining_bamboo(&mut self, id: EntityId, ignore: Option<usize>) -> Result<()> {
        let Some(entity) = self.entity(id).cloned() else {
            return Ok(());
        };
        let Kind::Bamboo {
            flowers,
            next,
            height,
        } = entity.kind
        else {
            return Ok(());
        };
        if self.drones.iter().flatten().any(|d| {
            Some(d.id) != ignore && d.position == entity.position && d.flight_height <= height
        }) {
            return Ok(());
        }
        if height >= flowers[2] || height == flowers[next] {
            return Ok(());
        }
        if let Kind::Bamboo { height, .. } = &mut self.entity_mut(id).unwrap().kind {
            *height += 1;
        }
        let def = self.def(entity.def_id);
        let (deviation, mean) = (def.grow_time_deviation, def.grow_time_mean);
        let sample = self
            .random
            .various
            .next_double()
            .map_err(|e| Error(e.to_string()))?;
        let factor = self.factor(id)?;
        let mut growth = self.entity_mut(id).unwrap().growth.take().unwrap();
        let immediate = growth.restart(
            sample,
            deviation,
            mean,
            factor,
            &mut self.clock,
            WorldEvent::Grow(id),
        );
        self.entity_mut(id).unwrap().growth = Some(growth);
        if immediate {
            self.fully_grown(id)?;
        } else {
            self.growth_changed(id);
            self.record_entity_timer_scheduled(id);
        }
        Ok(())
    }
    pub fn mining_bamboo_enter(&mut self, p: Position, height: i32) -> Result<()> {
        if let Some(id) = self.at(p).entity
            && !Self::is_field(id)
            && matches!(self.entity(id).map(|e| &e.kind), Some(Kind::Bamboo { .. }))
        {
            self.cut_mining_bamboo(id, height, true)?;
        }
        Ok(())
    }
    pub fn mining_bamboo_leave(&mut self, drone: usize, p: Position) -> Result<()> {
        if let Some(id) = self.at(p).entity
            && !Self::is_field(id)
            && let Some(entity) = self.entity(id)
            && matches!(entity.kind, Kind::Bamboo { .. })
            && entity
                .growth
                .as_ref()
                .is_some_and(|g| g.percent(self.clock.now) == 1.0)
        {
            self.grow_mining_bamboo(id, Some(drone))?;
        }
        Ok(())
    }
    pub fn mining_hover_allowed(&self, p: Position, height: i32) -> bool {
        self.at(p)
            .entity
            .and_then(|id| self.entity(id))
            .is_none_or(|e| match e.kind {
                Kind::Bamboo {
                    height: current, ..
                } => height >= current,
                _ => true,
            })
    }
    pub fn cut_mining_bamboo(
        &mut self,
        id: EntityId,
        new_height: i32,
        collect: bool,
    ) -> Result<()> {
        let Some(entity) = self.entity(id).cloned() else {
            return Ok(());
        };
        let Kind::Bamboo {
            flowers,
            mut next,
            height,
        } = entity.kind
        else {
            return Ok(());
        };
        if new_height >= height {
            return Ok(());
        }
        if collect {
            let drops = self.mining_bamboo_drops(id, height - new_height)?;
            self.collect(drops)?;
        }
        if new_height == 0 {
            self.remove_entity(entity.position, true)?;
            return Ok(());
        }
        if new_height >= flowers[next] - 1 {
            next = (next + 1).min(2);
        } else {
            next = 0;
            while next < 2 && new_height >= flowers[next] {
                next += 1;
            }
        }
        self.entity_mut(id).unwrap().kind = Kind::Bamboo {
            flowers,
            next,
            height: new_height,
        };
        let mut growth = self.entity_mut(id).unwrap().growth.take().unwrap();
        let immediate = growth.instagrow(&mut self.clock);
        self.entity_mut(id).unwrap().growth = Some(growth);
        if immediate {
            self.fully_grown(id)?;
        }
        Ok(())
    }
    pub fn mining_bamboo_drops(&self, id: EntityId, cut: i32) -> Result<Stock> {
        let entity = self
            .entity(id)
            .ok_or_else(|| Error("stale_entity".into()))?;
        let definition = self.entity_def(entity);
        let mut drops = Stock::empty(self.stock.items.len());
        if let Some(item) = definition.drop_item {
            drops.items[item] = definition.drop_amount
                * self.entity_yield_factor(id)?
                * self.math.pow_single(cut as f32, 2.0)? as f64;
        }
        Ok(drops)
    }
    pub fn mining_harvest_bamboo(&mut self, id: EntityId) -> Result<Stock> {
        let entity = self
            .entity(id)
            .cloned()
            .ok_or_else(|| Error("stale_entity".into()))?;
        let Kind::Bamboo { height, .. } = entity.kind else {
            return Err(Error("not_bamboo".into()));
        };
        let drops = if entity.growth.as_ref().is_some_and(|g| g.grown) {
            self.mining_bamboo_drops(id, height)?
        } else {
            Stock::empty(self.stock.items.len())
        };
        self.cut_mining_bamboo(id, 0, false)?;
        Ok(drops)
    }
}
