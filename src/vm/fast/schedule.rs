//! Runs windows: the original scheduler's Executes of up to 199 operations.
use super::interp::Exit;
use super::rounds::{GRANTED, REPEAT_BITS, SPAN, drone_of, key, round_at, round_of};
use super::*;
use crate::numeric::{floor, mono_i32};
use crate::surface::Outcome;
use crate::value::DroneHandle;
use crate::world::Direction;

/// What a world request answered. `excluded` operations use no power.
pub(super) struct Reply {
    pub value: Value,
    pub ops: i64,
    pub excluded: i64,
}
impl Reply {
    /// The answer of a request that costs one operation.
    pub fn read(value: Value) -> Self {
        Self {
            value,
            ops: 1,
            excluded: 0,
        }
    }
}
/// An operation count of the world. Fractions, or sums too large to be exact
/// in floating point, are left to the reference.
#[inline(always)]
fn whole(ops: f64) -> Fallible<i64> {
    let count = ops as i64;
    if count as f64 == ops && (0..1 << 40).contains(&count) {
        Ok(count)
    } else {
        abort("unusual operation count")
    }
}

impl Engine {
    /// Runs until the script ends or `goal`, and counts events as the
    /// reference does.
    pub fn run(&mut self, goal: Duration) -> Fallible<(Progress, u64)> {
        let mut events = 0_u64;
        loop {
            events = events.wrapping_add(1);
            match self.world.advance(goal, Some(self.next_time), true)? {
                Advance::Timer => {}
                Advance::Idle => return Ok((Progress::Goal, events)),
                Advance::Paused => return abort("paused"),
                Advance::Execute { budget } => {
                    if self.running == 0 {
                        return abort("deadlocked");
                    }
                    match self.execute(budget) {
                        Err(Abort::Abandoned) => return Ok((Progress::Goal, events)),
                        result => result?,
                    }
                    if self.stopped {
                        return Ok((Progress::Finished, events));
                    }
                    if self.vm.heap.allocations_since_collection() > self.threshold
                        || self.vm.heap.words_since_collection() > self.words
                    {
                        self.collect()?;
                    }
                }
            }
            if events.is_multiple_of(256) && self.impatient() {
                return Ok((Progress::Goal, events));
            }
        }
    }
    fn impatient(&self) -> bool {
        self.patience
            .as_ref()
            .is_some_and(|patience| patience.ends(self.world.clock.now, self.host.output.len()))
    }
    /// Called wherever a loop that takes no time comes by again and again.
    fn stall(&mut self) -> Fallible<()> {
        self.stalls = self.stalls.wrapping_add(1);
        if self.stalls.is_multiple_of(4096) && self.impatient() {
            return Err(Abort::Abandoned);
        }
        Ok(())
    }

    /// The clock at an operation counter of this window.
    #[inline(always)]
    pub(super) fn time(&self, ops: i64) -> Duration {
        let (time, from) = self.anchor;
        Duration(time.0 + self.duration.0 * (ops - from))
    }
    /// The clock stands at counter `ops`, and operations take the world's
    /// current length from there on.
    fn set_anchor(&mut self, ops: i64) {
        self.anchor = (self.world.clock.now, ops);
        self.duration = self.world.op_duration;
    }

    fn execute(&mut self, budget: Duration) -> Fallible<()> {
        let span = (SPAN as f64).min(budget.ratio(self.world.op_duration));
        self.start = self.global_ops;
        self.target = floor(self.global_ops as f64 + span) as i64;
        self.set_anchor(self.start);
        self.power_resets = self.world.power_resets;
        self.furthest = UNKNOWN;
        self.ahead = match self.freedom.lead {
            Lead::None => false,
            Lead::Powered => self.world.power() > 0.0,
            Lead::Full => true,
        };
        self.reads.clear();
        self.printed = self.host.output.len();
        self.refresh_unlocks();
        self.due = 0;
        let target = self.target as f64;
        for (id, ops) in self.ops.iter().enumerate() {
            self.due |= u32::from(*ops <= target) << id;
        }
        self.due &= !self.waiting.drones;
        self.fresh = self.due;
        self.begin_waiting()?;
        let mut held = None;
        while !self.stopped {
            let Some((mut drone, limit)) = (match held.take() {
                None => self.next()?,
                held => held,
            }) else {
                break;
            };
            if !drone.settle(self.target) {
                self.park(drone);
                continue;
            }
            let exit = if drone.ops < self.target {
                self.interpret::<false>(drone, limit)?
            } else {
                self.interpret::<true>(drone, limit)?
            };
            match exit {
                Exit::Idle => {}
                Exit::Settle(drone) => held = Some((drone, UNKNOWN)),
                Exit::Granted(drone) => held = Some((drone, GRANTED)),
                Exit::Request(drone, round) => {
                    held = self.effect(drone, round)?.map(|drone| (drone, UNKNOWN));
                }
                Exit::Finished(mut drone) => {
                    // The next step reports the end.
                    drone.frame.pc = drone.frame.unit.ops.len() as u32 - 1;
                    drone.pending = Pending::default();
                    self.park(drone);
                }
            }
        }
        self.finish_waiting();
        self.rounds.finish(&mut self.world.used_power);
        self.order_output(i32::MAX);
        if self.stopped {
            self.next_time = self.world.clock.now;
            return Ok(());
        }
        let now = self.time(self.target);
        self.world.clock.now = now;
        self.global_ops = if self.running == 0 {
            self.target
        } else {
            self.least_ops()
        };
        self.next_time = now + self.duration * (self.global_ops - self.target) as f64;
        Ok(())
    }
    /// The operation counter of the drone that is furthest behind.
    #[inline(always)]
    fn least_ops(&self) -> i64 {
        let least = |a: f64, b: f64| if b < a { b } else { a };
        let mut lowest = [f64::INFINITY; 8];
        for some in self.ops.as_chunks::<8>().0 {
            for (lowest, ops) in lowest.iter_mut().zip(some) {
                *lowest = least(*lowest, *ops);
            }
        }
        lowest.into_iter().fold(f64::INFINITY, least) as i64
    }
    /// The next drone to run, and the first request of the others that it
    /// must not pass.
    fn next(&mut self) -> Fallible<Option<(Box<Drone>, Key)>> {
        if self.due == 0 && self.again != 0 {
            self.repeat()?;
        }
        if self.due == 0 {
            let next = self.keys.least();
            if next == NONE {
                return Ok(None);
            }
            let id = drone_of(next);
            self.keys.0[id] = NONE;
            let mut drone = self.drones[id].take().expect("requesting drone");
            if self.waiting.drones >> id & 1 != 0 {
                self.resume(&mut drone, next);
            }
            return Ok(Some((drone, GRANTED)));
        }
        Ok(Some((self.take_due(), UNKNOWN)))
    }
    #[inline(always)]
    fn take_due(&mut self) -> Box<Drone> {
        let id = self.due.trailing_zeros() as usize;
        let bit = 1 << id;
        self.due ^= bit;
        let mut drone = self.drones[id].take().expect("running drone");
        drone.yields = 0;
        if self.fresh & bit != 0 {
            self.fresh ^= bit;
            drone.event = START;
        }
        drone
    }
    /// The next due drone that has something to run in this step. Others are
    /// put away again.
    #[inline]
    pub(super) fn upcoming(&mut self) -> Option<Box<Drone>> {
        while self.due != 0 {
            let mut drone = self.take_due();
            if drone.settle(self.target) {
                return Some(drone);
            }
            self.park(drone);
        }
        None
    }
    /// Puts away a drone whose step ended without a request.
    #[inline(always)]
    pub(super) fn park(&mut self, mut drone: Box<Drone>) {
        let id = drone.id;
        self.rounds.step(drone.event, drone.ops - drone.mark);
        drone.mark = drone.ops;
        self.ops[id] = drone.ops as f64;
        if drone.ops <= self.target {
            self.again |= 1 << id;
            self.stop_waiting();
        }
        self.drones[id] = Some(drone);
    }
    /// The first request another drone has, or `UNKNOWN` while some drones
    /// still have to run before that is certain.
    #[inline(always)]
    pub(super) fn limit(&self) -> Key {
        if self.due | self.again != 0 {
            UNKNOWN
        } else {
            self.keys.least()
        }
    }
    /// A drone that ended a step at or below the target without a request
    /// takes its next step after the next round, and if no other drone makes
    /// a round by its counter, there is one for it. Every round before the
    /// next request is known by now.
    #[cold]
    fn repeat(&mut self) -> Fallible<()> {
        self.stall()?;
        let mut first = match self.keys.least() {
            NONE => Round::MAX,
            next => round_of(next),
        };
        let mut chosen = 0;
        let mut again = self.again;
        while again != 0 {
            let id = again.trailing_zeros() as usize;
            again &= again - 1;
            let Some(mut drone) = self.drones[id].take() else {
                return abort("missing drone");
            };
            let ops = drone.ops;
            let own = match round_at(ops - self.start, drone.event) {
                Some(round) => round,
                None => self.renumber(&mut drone, ops)?,
            };
            let round = match self.rounds.after(drone.event) {
                Some(known) => own.min(known),
                None => own,
            };
            self.drones[id] = Some(drone);
            if round < first {
                first = round;
                chosen = 1 << id;
            } else if round == first && chosen != 0 {
                chosen |= 1 << id;
            }
        }
        if chosen == 0 {
            return Ok(());
        }
        self.rounds.request(first, 0);
        self.again &= !chosen;
        self.due |= chosen;
        while chosen != 0 {
            let id = chosen.trailing_zeros() as usize;
            chosen &= chosen - 1;
            if let Some(drone) = &mut self.drones[id] {
                drone.event = first;
            }
        }
        Ok(())
    }
    /// Moves lines printed by drones that ran ahead to where they belong. No
    /// more will come before `until`.
    fn order_output(&mut self, until: i32) {
        if !self.prints.is_sorted() {
            let lines = self.host.output.split_off(self.printed);
            let mut lines: Vec<_> = self.prints.drain(..).zip(lines).collect();
            lines.sort_by_key(|(place, _)| *place);
            for (place, line) in lines {
                self.prints.push(place);
                self.host.output.push(line);
            }
        }
        let done = self.prints.partition_point(|place| *place < until);
        self.prints.drain(..done);
        self.printed += done;
    }

    // Requests.

    /// Applies a plain request to the world, whose clock is up to date.
    pub(super) fn perform(
        &mut self,
        id: usize,
        code: u16,
        arguments: &[Value],
        round: Round,
    ) -> Fallible<Reply> {
        if let Some(answer) = self.look(id, code, arguments)? {
            return Ok(Reply::read(answer));
        }
        let (value, ops, charges_power) = match self.act(id, code, arguments)? {
            Some((value, ops)) => (value, ops, true),
            None => {
                let mut arguments = arguments.to_vec();
                self.vm.validate_request(code, &mut arguments, &self.host)?;
                if code == builtin::TAP {
                    return Ok(Reply {
                        value: Value::None,
                        ops: whole((0.1 / self.world.op_duration.seconds()).floor())?,
                        excluded: 0,
                    });
                }
                let outcome = self.request(id, code, &arguments)?;
                let value = self.world.world_value(&mut self.vm.heap, outcome.value)?;
                (value, outcome.operations, outcome.charges_power)
            }
        };
        let ops = whole(ops)?;
        if self.world.clock.paused {
            return abort("paused");
        }
        self.stirred(key(round, id))?;
        if self.world.power_resets != self.power_resets {
            self.power_reset(id, round)?;
        }
        Ok(Reply {
            value,
            ops,
            excluded: if charges_power { 0 } else { ops },
        })
    }
    /// The answers of common requests that change nothing, if their arguments
    /// are what they should be.
    #[inline]
    pub(super) fn look(
        &mut self,
        id: usize,
        code: u16,
        arguments: &[Value],
    ) -> Fallible<Option<Value>> {
        let world = &mut self.world;
        if code == builtin::NUM_ITEMS {
            return Ok(match arguments {
                [item] if let Is::Resource { category: 0, index } = item.kind() => world
                    .stock
                    .items
                    .get(index as usize)
                    .map(|&amount| Value::Number(amount)),
                _ => None,
            });
        }
        if matches!(
            code,
            builtin::NUM_DRONES | builtin::MAX_DRONES | builtin::HAS_FINISHED
        ) {
            return Ok(match arguments {
                [] if code == builtin::NUM_DRONES => {
                    let count = world.drones.iter().flatten().count();
                    Some(Value::Number(count as f64))
                }
                [] if code == builtin::MAX_DRONES => Some(Value::Number(world.max_drones() as f64)),
                [handle] if let Some(Object::Drone(handle)) = self.vm.heap.get(*handle) => {
                    Some(Value::Bool(handle.return_value.is_some()))
                }
                _ => return abort("error_wrong_args"),
            });
        }
        let Some(Some(drone)) = world.drones.get(id) else {
            return Ok(None);
        };
        let here = drone.position;
        let there = match *arguments {
            [] => here,
            [way] => match way.kind() {
                Is::Direction(way) => world.size.wrap(here.offset(Direction::ALL[way as usize])),
                Is::None
                    if matches!(
                        code,
                        builtin::GET_ENTITY_TYPE | builtin::GET_GROUND_TYPE | builtin::MEASURE
                    ) =>
                {
                    here
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(match (code, arguments.len()) {
            (builtin::GET_POS_X, 0) => Value::Number(f64::from(here.x)),
            (builtin::GET_POS_Y, 0) => Value::Number(f64::from(here.y)),
            (builtin::GET_WORLD_SIZE, 0) => Value::Number(f64::from(world.size.height)),
            (builtin::GET_WATER, 0) => Value::Number(world.at(here).water),
            (builtin::CAN_HARVEST, 0) => Value::Bool(world.ripe(here)),
            (builtin::GET_ENTITY_TYPE, _) => match world.entity_type(there) {
                Some(definition) => Value::Resource(1, u32::from(definition)),
                None => Value::None,
            },
            (builtin::GET_GROUND_TYPE, _) => {
                world.ensure_surface_ground(there)?;
                let ground = world.ground_value(there);
                world.world_value(&mut self.vm.heap, ground)?
            }
            (builtin::MEASURE, _) => {
                let measured = world.measure(id, there)?;
                world.world_value(&mut self.vm.heap, measured)?
            }
            (builtin::CAN_MOVE, 1) => {
                let Is::Direction(way) = arguments[0].kind() else {
                    return Ok(None);
                };
                Value::Bool(world.can_move(id, Direction::ALL[way as usize])?)
            }
            _ => return Ok(None),
        }))
    }
    /// Carries out common requests, if their arguments are what they should
    /// be. Returns the answer and the operations.
    #[inline]
    fn act(&mut self, id: usize, code: u16, arguments: &[Value]) -> Fallible<Option<(Value, f64)>> {
        let world = &mut self.world;
        let direction = match arguments {
            [way] if let Is::Direction(way) = way.kind() => Some(Direction::ALL[way as usize]),
            _ => None,
        };
        let (success, ops) = match (code, arguments, direction) {
            (builtin::MOVE, _, Some(direction)) => world.step(id, direction)?,
            (builtin::HARVEST, [], _) => world.harvest_below(id)?,
            (builtin::SWAP, _, Some(direction)) => world.swap_with(id, direction)?,
            (builtin::TILL, [], _) => {
                let ops = world.till_below(id)?;
                return Ok(Some((Value::None, ops)));
            }
            (builtin::GET_COMPANION, [], _) => {
                let companion = world.companion_below(id)?;
                let value = world.world_value(&mut self.vm.heap, companion)?;
                return Ok(Some((value, world.operation_ops)));
            }
            (builtin::PLANT, [entity], _)
                if let Is::Resource { category: 1, index } = entity.kind()
                    && (index as usize) < world.catalogue.entity_defs.len() =>
            {
                world.plant_below(id, index as u16)?
            }
            (builtin::USE_ITEM, [item, more @ ..], _)
                if let Is::Resource { category: 0, index } = item.kind() =>
            {
                let number = match more {
                    [] => 1,
                    [number] => number.number().map_or(0, mono_i32),
                    _ => 0,
                };
                if number < 1 {
                    return Ok(None);
                }
                world.apply_item(id, index as usize, number)?
            }
            _ => return Ok(None),
        };
        Ok(Some((Value::Bool(success), ops)))
    }
    /// Any other request to the world.
    fn request(&mut self, id: usize, code: u16, arguments: &[Value]) -> Fallible<Outcome> {
        let world = &mut self.world;
        Ok(match code {
            builtin::DIG
            | builtin::GET_HARDNESS
            | builtin::GET_STABILITY
            | builtin::PROSPECT_IRON
            | builtin::PROSPECT_QUARTZ
            | builtin::PUSH
            | builtin::CAN_PUSH
            | builtin::PLACE
            | builtin::JUMP => {
                let policy = EffectPolicy {
                    has_jumped: self.has_jumped,
                    ..self.policy
                };
                let action = world.mining_request(code, arguments, policy)?;
                let outcome = World::mining_action(world, id, action)?;
                self.has_jumped |= code == builtin::JUMP;
                outcome
            }
            _ => {
                let action = world.action_request(code, arguments)?;
                World::action(world, id, action)?
            }
        })
    }
    /// The first Power in stock starts the count again and sets the speed.
    #[cold]
    fn power_reset(&mut self, id: usize, round: Round) -> Fallible<()> {
        self.power_resets = self.world.power_resets;
        self.resume_all(key(round, id));
        // The rounds before this one had been added by then.
        self.rounds.flush(round, &mut self.world.used_power);
        self.world.used_power = 0.0;
        self.changed(id, round, Lead::Powered)
    }
    /// The speed, the size of the world or its drones changed in `round`.
    /// `lead` would have kept other drones from running ahead of that.
    fn changed(&mut self, id: usize, round: Round, lead: Lead) -> Fallible<()> {
        if self.furthest > key(round, id) {
            let freedom = Freedom { lead, wait: true };
            return Err(Abort::Overtaken(freedom.and(self.freedom)));
        }
        self.resume_all(key(round, id));
        self.set_anchor(self.start + i64::from(round >> REPEAT_BITS));
        Ok(())
    }
    /// Undoes what other drones, which end now, did after this request.
    fn forget_later(&mut self, id: usize, round: Round) {
        let place = key(round, id);
        for read in &self.reads {
            if *read > place && round_of(*read) == round {
                self.rounds.request(round, -1);
            }
        }
        self.reads.clear();
        self.furthest = UNKNOWN;
        self.rounds.truncate(round);
        let last = (2 * round + 1) * DRONES as i32 + id as i32;
        let mut places = self.prints.iter();
        let mut line = 0;
        let printed = self.printed;
        self.host.output.retain(|_| {
            line += 1;
            line <= printed || places.next().is_none_or(|place| *place <= last)
        });
        self.prints.retain(|place| *place <= last);
    }
    /// Another round at a counter that has as many as can be numbered. They
    /// can be added up if no other drone can still take part in them, and the
    /// numbers at this counter then start again.
    #[cold]
    pub(super) fn renumber(&mut self, drone: &mut Drone, ops: i64) -> Fallible<Round> {
        self.stall()?;
        if self.waiting.drones != 0 {
            return Err(Abort::Overtaken(Freedom {
                wait: false,
                ..self.freedom
            }));
        }
        let offset = ops - self.start;
        let next = if self.due != 0 || self.again & !(1 << drone.id) != 0 {
            UNKNOWN
        } else {
            self.keys.least()
        };
        let behind = next != NONE && i64::from(round_of(next) >> REPEAT_BITS) <= offset;
        if behind {
            return abort("too many rounds");
        }
        let event = drone.event;
        self.rounds.flush(event + 1, &mut self.world.used_power);
        // Lines after `event` come before those of the next round.
        self.order_output((2 * event + 3) * DRONES as i32);
        self.reads.retain(|read| round_of(*read) > event);
        if self.furthest != UNKNOWN && round_of(self.furthest) <= event {
            self.furthest = UNKNOWN;
        }
        drone.event = START;
        Ok((offset as i32) << REPEAT_BITS)
    }
    /// Carries out a request that involves the scheduler. Returns the drone
    /// when it can go on.
    fn effect(&mut self, mut drone: Box<Drone>, round: Round) -> Fallible<Option<Box<Drone>>> {
        let id = drone.id;
        let Request { code, to } = drone.request;
        self.rounds.step(drone.event, drone.ops - drone.mark);
        self.world.clock.now = self.time(drone.ops);
        self.global_ops = drone.ops;
        drone.event = round;
        drone.yields = 0;
        drone.paid = false;
        let mut arguments = std::mem::take(&mut drone.arguments);
        let reply = match code {
            builtin::TERMINATED => {
                self.rounds.request(round, 0);
                self.terminate(drone)?;
                self.stirred(key(round, id))?;
                return Ok(None);
            }
            builtin::SPAWN_DRONE => {
                drone.spawned = true;
                let reply = self.spawn(id, &arguments, round)?;
                self.stirred(key(round, id))?;
                reply
            }
            builtin::WAIT_FOR => {
                let [handle] = arguments[..] else {
                    return abort("error_wrong_number_args");
                };
                let Some(Object::Drone(handle)) = self.vm.heap.get(handle) else {
                    return abort("error_wrong_args");
                };
                let (awaited, result) = (handle.id as usize, handle.return_value);
                let space = handle.generation as u32;
                Reply::read(if let Some(result) = result {
                    self.vm.heap.space = space;
                    let copied = self.copy_result(result, drone.space)?;
                    self.vm.heap.space = drone.space;
                    copied
                } else {
                    drone.waiting = Some(awaited);
                    Value::None
                })
            }
            builtin::PRINT => {
                let text = self.vm.joined(&arguments, &self.host)?;
                self.host.output(&text)?;
                self.prints
                    .push((2 * round + 1) * DRONES as i32 + id as i32);
                let ops = whole((1.0 / self.world.op_duration.seconds()).floor())?;
                Reply {
                    value: Value::None,
                    ops,
                    excluded: ops,
                }
            }
            builtin::SIMULATE | builtin::LEADERBOARD_RUN => return abort("nested simulation"),
            builtin::CLEAR => {
                // Only the caller is left, as the main drone.
                self.resume_all(key(round, id));
                self.forget_later(id, round);
                let reply = self.perform(id, code, &arguments, round)?;
                self.changed(id, round, Lead::None)?;
                self.estates.retain(|estate| estate.spawner == drone.space);
                self.drones.clear();
                self.drones.push(None);
                self.ops = [f64::INFINITY; DRONES];
                self.keys = Keys([NONE; DRONES]);
                self.running = 1;
                self.due = 0;
                self.again = 0;
                self.fresh = 0;
                drone.id = 0;
                reply
            }
            _ => {
                if code == builtin::SET_EXECUTION_SPEED
                    && (0..self.drones.len()).any(|other| {
                        other != id
                            && SchedulerWorld::digging_remaining(&self.world, other)
                                .is_some_and(|remaining| remaining.0 > 0)
                    })
                {
                    return abort("speed change during another drone's dig");
                }
                let before = (self.world.op_duration, self.world.size);
                let reply = self.perform(id, code, &arguments, round)?;
                // A new size sends the drones home, also when the farm cannot
                // have it and so keeps the size that it has.
                if matches!(code, builtin::JUMP | builtin::SET_WORLD_SIZE)
                    || before != (self.world.op_duration, self.world.size)
                {
                    self.changed(id, round, Lead::None)?;
                }
                if code == builtin::UNLOCK {
                    self.refresh_unlocks();
                }
                reply
            }
        };
        self.rounds.request(round, reply.ops - reply.excluded);
        let window = drone.frame.base as usize;
        drone.registers[window + to as usize] = reply.value;
        arguments.clear();
        drone.arguments = arguments;
        drone.ops += reply.ops;
        drone.mark = drone.ops;
        if drone.waiting.is_some() {
            self.running &= !(1 << id);
            self.ops[id] = f64::INFINITY;
            self.drones[id] = Some(drone);
            return Ok(None);
        }
        Ok(Some(drone))
    }
    fn terminate(&mut self, mut drone: Box<Drone>) -> Fallible<()> {
        let id = drone.id;
        self.running &= !(1 << id);
        self.ops[id] = f64::INFINITY;
        if drone.spawned {
            // Nobody else can spawn from the scopes of this drone.
            self.estates.retain(|estate| estate.spawner != drone.space);
        }
        let spawner = |estate: &mut Estate| {
            let mut others = self.drones.iter().flatten();
            others.any(|other| other.space == estate.spawner)
        };
        if let Some(estate) = drone.estate.take_if(spawner) {
            // A function in the result would still need it. What can be shared
            // has none.
            self.vm.heap.space = drone.space;
            let result = drone.result;
            if result.object().is_none() || self.vm.heap.shared_result(result).is_some() {
                self.estates.push(estate);
            }
        }
        for other in 0..self.drones.len() {
            let Some(waiter) = &mut self.drones[other] else {
                continue;
            };
            if waiter.waiting != Some(id) {
                continue;
            }
            // The time it waited counts as its operations.
            waiter.waiting = None;
            waiter.ops = drone.ops;
            waiter.event = drone.event;
            let slot = waiter.frame.base as usize + waiter.request.to as usize;
            let space = waiter.space;
            let copied = self.copy_result(drone.result, space)?;
            if let Some(waiter) = &mut self.drones[other] {
                waiter.registers[slot] = copied;
            }
            self.running |= 1 << other;
            self.enter_window(other);
        }
        if let Some(handle) = drone.handle {
            let Some(Object::Drone(handle)) = self.vm.heap.get_mut(handle) else {
                return abort("invalid drone handle");
            };
            handle.return_value = Some(drone.result);
        }
        if self.drones.iter().all(Option::is_none) {
            self.stopped = true;
            SchedulerWorld::finish_execution(&mut self.world)?;
        } else {
            SchedulerWorld::remove_drone(&mut self.world, id)?;
        }
        self.spares.push(drone);
        Ok(())
    }
    /// Lets a drone run that joined in the middle of a window.
    fn enter_window(&mut self, id: usize) {
        if let Some(drone) = &self.drones[id] {
            self.ops[id] = drone.ops as f64;
            if drone.ops <= self.target {
                self.due |= 1 << id;
            }
        }
    }
    fn spawn(&mut self, parent: usize, arguments: &[Value], round: Round) -> Fallible<Reply> {
        let count = 1 + self.drones.iter().flatten().count();
        let Some(&function) = arguments.first() else {
            return abort("error_wrong_number_args");
        };
        let Some(Object::Function(target)) = self.vm.heap.get(function) else {
            return abort("error_wrong_args");
        };
        let Implementation::Script { node: index, .. } = target.implementation else {
            return abort("error_spawn_drone_builtin");
        };
        if count >= self.world.max_drones() {
            return Ok(Reply::read(Value::None));
        }
        let (copied, estate) = self.copy_spawned(arguments)?;
        let slot = World::add_drone(&mut self.world, parent)?;
        let generation = self.world.drone_generation;
        if slot == parent {
            return abort("occupied drone slot");
        }
        let random = Random::Seed(self.world.script_seed()?);
        let cost = self.world.action_ops as i64;
        let start = self.global_ops + cost;
        let Some(Object::Function(target)) = self.vm.heap.get(copied[0]) else {
            return abort("error_wrong_args");
        };
        let Some(lexical) = target.lexical_scope else {
            return abort("function without a scope");
        };
        let index = index as usize;
        let unit = self.function_unit(index)?;
        let mut spare = self.spares.pop();
        let mut registers = match &mut spare {
            Some(spare) => std::mem::take(&mut spare.registers),
            None => vec![],
        };
        registers.clear();
        registers.resize(unit.size as usize + 64, Value::Null);
        let count = copied.len() - 1;
        if count > unit.parameters as usize {
            return abort("error_wrong_number_args");
        }
        registers[..count].copy_from_slice(&copied[1..]);
        let (scope, globals) = self.enter(&unit, lexical, &mut registers, count)?;
        let yields = u32::from(unit.yields);
        let frame = Frame {
            unit,
            pc: 0,
            base: 0,
            scope,
            globals,
            module: self.functions[index].module,
            iterators: 0,
            to: 0,
        };
        let mut child = Self::drone(slot, start, random, frame);
        child.registers = registers;
        child.depth = 1;
        child.space = generation as u32;
        child.estate = estate;
        child.pending.yields = yields;
        child.event = round;
        let mut child = match spare {
            Some(mut spare) => {
                child.recycle(&mut spare);
                *spare = child;
                spare
            }
            None => Box::new(child),
        };
        let value = self.vm.heap.alloc(Object::Drone(DroneHandle {
            id: slot as i32,
            generation,
            return_value: None,
        }));
        child.handle = Some(value);
        self.add_drone(slot, child)?;
        self.enter_window(slot);
        #[cfg(feature = "ordinary-farm")]
        SchedulerWorld::confirmed_spawn(&mut self.world);
        Ok(Reply {
            value,
            ops: cost,
            excluded: 0,
        })
    }
}
