use super::*;
use crate::{
    numeric::Duration,
    surface::{Event as WorldEvent, Value, World},
};
#[derive(Clone, Copy)]
enum Generator {
    Down,
    Target,
    TargetDown,
    BackRepeat(i32),
    LoopRepeat(i32),
}
impl World {
    fn map_draw(&mut self, min: i32, max: i32) -> Result<i32> {
        self.random
            .worldgen
            .between(min, max)
            .map_err(|e| Error(e.to_string()))
    }
    fn map_target(
        &mut self,
        start: Point,
        target: Point,
        axis: Option<i32>,
        steps: &mut Vec<Point>,
    ) -> Result<()> {
        let mut current = steps.last().copied().unwrap_or(start);
        let first = match axis {
            Some(axis) => axis,
            None => self.map_draw(0, 2)?,
        };
        let delta = target.minus(current);
        for axis in [first, 1 - first] {
            if axis == 0 {
                while current.x != target.x {
                    current.x += delta.x.signum();
                    steps.push(current);
                }
            } else {
                while current.y != target.y {
                    current.y += delta.y.signum();
                    steps.push(current);
                }
            }
        }
        Ok(())
    }
    fn generate_map_steps(&mut self, start: Point, kind: Generator) -> Result<Vec<Point>> {
        let mut steps = vec![];
        match kind {
            Generator::Down => steps.push(start.offset(Point::new(0, 0, 1))),
            Generator::Target | Generator::TargetDown => {
                let target = Point::new(
                    self.map_draw(0, self.size.width)?,
                    self.map_draw(0, self.size.height)?,
                    start.z,
                );
                self.map_target(start, target, None, &mut steps)?;
                if matches!(kind, Generator::TargetDown) {
                    steps.push(
                        steps
                            .last()
                            .copied()
                            .unwrap_or(start)
                            .offset(Point::new(0, 0, 1)),
                    );
                }
            }
            Generator::BackRepeat(maximum) | Generator::LoopRepeat(maximum) => {
                let repeats = self.map_draw(1, maximum + 1)?;
                if repeats > 0 {
                    match kind {
                        Generator::BackRepeat(_) => {
                            let axis = self.map_draw(0, 2)?;
                            let size = if axis == 0 {
                                self.size.width
                            } else {
                                self.size.height
                            };
                            let length = self.map_draw(1, size / 2 + 1)?;
                            let at = if axis == 0 { start.x } else { start.y };
                            let sign = if at < length {
                                1
                            } else if at + length < size {
                                if self.map_draw(0, 2)? != 0 { 1 } else { -1 }
                            } else {
                                -1
                            };
                            let direction = if axis == 0 {
                                Point::new(sign, 0, 0)
                            } else {
                                Point::new(0, sign, 0)
                            };
                            let mut p = start;
                            for _ in 0..length {
                                p = p.offset(direction);
                                steps.push(p);
                            }
                            for _ in 0..length {
                                p = p.minus(direction);
                                steps.push(p);
                            }
                        }
                        _ => {
                            let x = self.map_draw(2, self.size.width / 2)?
                                * if self.map_draw(0, 2)? != 0 { 1 } else { -1 };
                            let y = self.map_draw(2, self.size.height / 2)?
                                * if self.map_draw(0, 2)? != 0 { 1 } else { -1 };
                            let p = self.size.wrap(Position::new(start.x + x, start.y + y));
                            let axis = self.map_draw(0, 2)?;
                            self.map_target(
                                start,
                                Point::new(p.x, p.y, start.z),
                                Some(axis),
                                &mut steps,
                            )?;
                            self.map_target(start, start, Some(axis), &mut steps)?;
                        }
                    }
                    let original = steps.clone();
                    for _ in 1..repeats {
                        steps.extend_from_slice(&original);
                    }
                }
            }
        }
        Ok(steps)
    }
    fn try_map_steps(&mut self, path: &mut Vec<Point>, generator: Generator) -> Result<bool> {
        let steps = self.generate_map_steps(*path.last().unwrap(), generator)?;
        for &p in &steps {
            let ground = self.mining_ground(p)?;
            let present = self.underground.chunk(p.z).unwrap().present(p, self.size);
            let controller = self
                .catalogue
                .ground(ground.name)
                .map(|d| d.controller.as_str());
            if !present
                || controller.is_none()
                || controller != Some("")
                || ground.is(Name::TREASURE_PATH)
                || ground.is(Name::TREASURE_GOAL)
            {
                return Ok(false);
            }
        }
        path.extend(steps);
        Ok(true)
    }
    pub fn generate_mining_map(&mut self, start: Point, depth: i32) -> Result<Option<Vec<Point>>> {
        let t = ((self.size.width as f64 - 4.0) / 28.0).clamp(0.0, 1.0) as f32;
        let maximum = (5.0 + 20.0 * t as f64).ceil() as i32;
        let repeat = (10.0 - 5.0 * t as f64).ceil() as i32;
        let mut path = vec![start];
        for _ in 1..depth {
            if !self.try_map_steps(&mut path, Generator::Down)? {
                let mut added = false;
                for _ in 0..10 {
                    if self.try_map_steps(&mut path, Generator::TargetDown)? {
                        added = true;
                        break;
                    }
                }
                if !added {
                    return Ok(None);
                }
            }
            let count = self.map_draw(1, maximum + 1)?;
            for _ in 0..count {
                let mut added = false;
                for _ in 0..10 {
                    let choice = self
                        .random
                        .worldgen
                        .next_double()
                        .map_err(|e| Error(e.to_string()))?;
                    let generator = if choice < 0.5 {
                        Generator::Target
                    } else if choice < 0.8 {
                        Generator::BackRepeat(repeat / 2)
                    } else {
                        Generator::LoopRepeat(repeat)
                    };
                    if self.try_map_steps(&mut path, generator)? {
                        added = true;
                        break;
                    }
                }
                if !added {
                    return Ok(None);
                }
            }
        }
        self.try_map_steps(&mut path, Generator::Down)?;
        for (i, &p) in path.iter().enumerate().skip(1) {
            self.ensure_mining_chunk(p.z)?;
            let ground = self.underground.at_mut_existing(p);
            ground.name = if i + 1 == path.len() {
                Name::TREASURE_GOAL
            } else {
                Name::TREASURE_PATH
            };
            ground.set_variant(Variant::Original);
            self.underground.mark_changed(p.column());
        }
        Ok(Some(path))
    }
    pub fn measure_mining(&mut self, drone: usize, p: Position) -> Result<Option<Value>> {
        let position = Point::new(p.x, p.y, self.at(p).depth);
        let ground = self.mining_ground(position)?;
        let controller = self
            .catalogue
            .ground(ground.name)
            .map_or("", |d| d.controller.as_str());
        match controller {
            "Mushroom" => Ok(Some(match ground.variant {
                Variant::Mushroom { kind, .. } => Value::Number(kind as f64),
                _ => Value::None,
            })),
            "Sweeper" => Ok(self
                .mining
                .sweeper
                .measure(position, self.size)
                .map(|count| Value::Number(count as f64))),
            "TreasureMap" => self.measure_mining_map(drone, position).map(Some),
            _ => Ok(None),
        }
    }
    fn measure_mining_map(&mut self, _drone: usize, p: Point) -> Result<Value> {
        let ground = self.mining_ground(p)?;
        if ground.is(Name::BASALT) {
            for x in 0..self.size.width {
                for y in 0..self.size.height {
                    if self
                        .mining_ground(Point::new(x, y, p.z + 1))?
                        .is(Name::TREASURE_MAP)
                    {
                        return Ok(Value::Position(Position::new(x, y)));
                    }
                }
            }
            return Ok(Value::None);
        }
        if !ground.is(Name::TREASURE_MAP) {
            return Ok(Value::None);
        }
        let index = if let Some(index) = self
            .mining
            .maps
            .paths
            .iter()
            .position(|path| path.positions.first() == Some(&p))
        {
            index
        } else {
            let Some(positions) =
                self.generate_mining_map(p, self.mining.maps.current_path_depth)?
            else {
                return Err(Error("NullReferenceException".into()));
            };
            let end_depth = positions.last().unwrap().z;
            self.mining.maps.paths.push(TreasurePath {
                positions,
                drone: None,
                furthest: 0,
                minimum: 1,
                visited: BTreeSet::new(),
                visited_multiple: false,
                start_depth: p.z,
                end_depth,
            });
            self.clock.schedule(
                WorldEvent::Mining(Event::CheckMaps),
                Duration::from_seconds(0.02),
            );
            self.mining.maps.paths.len() - 1
        };
        let mut text = String::new();
        for pair in self.mining.maps.paths[index].positions.windows(2) {
            let d = pair[1].minus(pair[0]);
            if d.x.abs() + d.y.abs() + d.z.abs() != 1 {
                return Err(Error("Invalid_treasure_map_step".into()));
            }
            text.push(if d.x < 0 {
                'W'
            } else if d.x > 0 {
                'E'
            } else if d.y < 0 {
                'S'
            } else if d.y > 0 {
                'N'
            } else if d.z > 0 {
                'D'
            } else {
                return Err(Error("Invalid_treasure_map_direction".into()));
            });
        }
        Ok(Value::Text(text))
    }
    fn clear_mining_map_block(&mut self, p: Point, broken: bool) -> Result<()> {
        let ground = self.mining_ground(p)?;
        if ground.is(Name::TREASURE_PATH) || ground.is(Name::TREASURE_GOAL) {
            let ground = self.underground.at_mut_existing(p);
            ground.name = Name::TREASURE_PATH;
            ground.set_variant(if broken {
                Variant::TreasureBroken
            } else {
                Variant::TreasureCleared
            });
            self.underground.varied = true;
            self.underground.mark_changed(p.column());
            if self.at(p.column()).depth == p.z {
                self.sync_mining_column(p.column())?;
            }
        }
        Ok(())
    }
    fn clear_mining_map(&mut self, index: usize, broken: bool) -> Result<TreasurePath> {
        let path = self.mining.maps.paths.remove(index);
        for &p in &path.positions {
            self.clear_mining_map_block(p, broken)?;
        }
        Ok(path)
    }
    pub(crate) fn check_mining_maps(&mut self) -> Result<()> {
        for index in (0..self.mining.maps.paths.len()).rev() {
            let path = self.mining.maps.paths[index].clone();
            let mut minimum = path.minimum;
            let mut valid = true;
            for (i, &p) in path.positions.iter().enumerate().skip(path.minimum) {
                let ground = self.mining_ground(p)?;
                let present = self.underground.chunk(p.z).unwrap().present(p, self.size);
                if !present || (!ground.is(Name::TREASURE_PATH) && !ground.is(Name::TREASURE_GOAL))
                {
                    if i >= path.furthest {
                        valid = false;
                        break;
                    }
                    minimum = i;
                }
            }
            if !valid {
                self.clear_mining_map(index, true)?;
            } else if minimum > path.minimum {
                for &p in &path.positions[path.minimum..minimum] {
                    self.clear_mining_map_block(p, false)?;
                }
                self.mining.maps.paths[index].minimum = minimum;
            }
        }
        if !self.mining.maps.paths.is_empty() {
            self.clock.schedule(
                WorldEvent::Mining(Event::CheckMaps),
                Duration::from_seconds(0.02),
            );
        }
        Ok(())
    }
    pub fn mining_on_move(&mut self, drone: usize, _from: Position, to: Position) -> Result<f64> {
        let p = Point::new(to.x, to.y, self.at(to).depth);
        self.check_mining_map_position(drone, p, false)?;
        Ok(-1.0)
    }
    pub(crate) fn map_after_mining_dig(&mut self, drone: usize, p: Position) -> Result<()> {
        let current = Point::new(p.x, p.y, self.at(p).depth);
        let map = current.offset(Point::new(0, 0, -1));
        if self.mining_ground(map)?.is(Name::TREASURE_MAP) {
            let Some(index) = self
                .mining
                .maps
                .paths
                .iter()
                .position(|p| p.positions.first() == Some(&map))
            else {
                return Ok(());
            };
            if self.mining.maps.paths[index].drone.is_some() {
                return Ok(());
            }
            self.mining.maps.paths[index].drone = Some(drone);
        }
        self.check_mining_map_position(drone, current, true)
    }
    fn check_mining_map_position(&mut self, drone: usize, p: Point, reveal: bool) -> Result<()> {
        let Some(index) = self
            .mining
            .maps
            .paths
            .iter()
            .position(|path| path.drone == Some(drone))
        else {
            return Ok(());
        };
        let path = self.mining.maps.paths[index].clone();
        let Some(step) = path.positions.iter().rposition(|&point| point == p) else {
            self.clear_mining_map(index, true)?;
            return Ok(());
        };
        let ground = self.mining_ground(p)?;
        if !ground.is(Name::TREASURE_PATH) && !ground.is(Name::TREASURE_GOAL) {
            self.clear_mining_map(index, true)?;
            return Ok(());
        }
        if step + 1 == path.positions.len() && ground.is(Name::TREASURE_GOAL) {
            self.clear_mining_map(index, false)?;
            let id = self.set_entity(p.column(), "underground_treasure")?;
            if let crate::surface::Kind::UndergroundTreasure { path_length } =
                &mut self.entity_mut(id).unwrap().kind
            {
                *path_length = path.positions.len();
            }
            #[cfg(feature = "ordinary-farm")]
            if !path.visited_multiple {
                self.controller_events.achievement("TREASURE_OPTIMAL");
            }
            return Ok(());
        }
        self.mining.maps.paths[index].furthest = step;
        if reveal {
            for &point in path.positions.iter().skip(path.minimum) {
                if point.z == p.z
                    && ground.is(Name::TREASURE_PATH)
                    && ground.variant != Variant::TreasureBroken
                {
                    self.mining_ground(point)?;
                    self.clear_mining_with_caveins(point.column(), point.z)?;
                }
            }
            self.mining.maps.paths[index].visited.clear();
        }
        if !self.mining.maps.paths[index].visited.insert(p) {
            self.mining.maps.paths[index].visited_multiple = true;
        }
        Ok(())
    }
    pub fn mining_remove_drone(&mut self, drone: usize) -> Result<()> {
        if let Some(index) = self
            .mining
            .maps
            .paths
            .iter()
            .position(|p| p.drone == Some(drone))
        {
            self.clear_mining_map(index, true)?;
        }
        Ok(())
    }
    pub fn mining_change_drone_id(&mut self, old: usize, new: usize) {
        if self.mining.maps.paths.iter().any(|p| p.drone == Some(new)) {
            return;
        }
        if let Some(path) = self
            .mining
            .maps
            .paths
            .iter_mut()
            .find(|p| p.drone == Some(old))
        {
            path.drone = Some(new);
        }
    }
}
