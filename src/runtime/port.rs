//! Safe scheduler/world boundary. This module contains no ABI pointers.
//! Implementations own the world; callbacks are synchronous and must not reenter
//! an Execution. Only SimulationDriver may advance timers (standalone only).
use crate::{
    ast::builtin,
    name::Name,
    numeric::{Duration, mono_i32},
    random::MonoRandom,
    surface::{self, Action, Advance, World},
    value::{Heap, Is, Value},
    vm::{Host, Location, Request, Thread, Vm},
    world::Direction,
};

#[derive(Clone, Copy, Debug)]
pub struct EffectPolicy {
    pub allow_dig: bool,
    pub allow_jump: bool,
    pub has_jumped: bool,
}
/// Exact dispatcher deltas, not a second guessed charge. Already-consumed ops
/// (dig/Print) are excluded from the scheduler's subsequent Power increment.
#[derive(Debug)]
pub enum EffectError {
    /// Native ExecuteException; key/args remain host-owned, indices preserved.
    Script { key: String, start: i32, end: i32 },
    /// A script exception after a native action already mutated counters/world.
    /// Preserve the reply once, including charges/rebases, before pausing.
    AppliedScript {
        key: String,
        start: i32,
        end: i32,
        reply: Box<EffectReply>,
    },
    /// Unexpected callback failure. Never reclassified as a script success.
    HostFault(String),
    /// Legacy standalone dispatcher error; retains the historical classification.
    Standalone(String),
}
impl From<String> for EffectError {
    fn from(error: String) -> Self {
        Self::Standalone(error)
    }
}
impl From<&str> for EffectError {
    fn from(error: &str) -> Self {
        Self::Standalone(error.into())
    }
}
#[derive(Debug)]
pub struct EffectReply {
    pub value: Value,
    pub operations: f64,
    pub consumed_operations: f64,
    pub clear_spawned: bool,
    pub rebases: Vec<CounterDelta>,
}
#[derive(Clone, Copy, Debug)]
pub struct CounterDelta {
    pub drone: usize,
    pub operations: f64,
    pub consumed_operations: f64,
}
/// Exact native post-dispatch fields, before the outer consume_ops pass.
/// Use these when subtracting then readding a delta would change f64 bits.
#[derive(Clone, Copy, Debug)]
pub struct StateCounters {
    pub op_count: f64,
    pub last_consumed: f64,
}
/// Lifecycle copies are already made by the shared Rust scheduler. The native
/// host creates a shadow from this graph; it must not copy/run a stale native VM.
pub struct SpawnRequest<'a> {
    pub parent: usize,
    pub arguments: &'a [Value],
    pub location: Option<Location>,
    pub start_ops: f64,
}
#[derive(Clone, Copy, Debug)]
pub enum SchedulerEvent<'a> {
    Error(&'a super::Failure),
    Wait {
        drone: usize,
        awaited: Option<usize>,
        value: Value,
    },
    Retired {
        drone: usize,
        value: Value,
    },
    Cleared {
        caller: usize,
    },
}
/// The actual slot and handle generation allocated by a native lifecycle call.
#[derive(Clone, Copy, Debug)]
pub struct SpawnedDrone {
    pub slot: usize,
    pub generation: i32,
}

/// Native implementations must not maintain a second timer/RNG/world copy.
/// Values passed to apply_effect belong to the session Heap. Import returned
/// host graphs synchronously into that Heap; never retain a borrowed argument.
/// All mutating methods are commit-only, except initial script_random(0).
pub trait SchedulerWorld {
    fn current_game_rules(&self) -> bool {
        false
    }
    fn leaderboard_node_limit(&self) -> Option<usize> {
        None
    }
    /// A standalone read that has no host callbacks, rebases or lifecycle effects.
    /// Called only at the normal commit point, after the round clock advances.
    #[inline]
    fn read_query(&self, _drone: usize, _request: &Request) -> Option<(Value, f64)> {
        None
    }
    fn now(&self) -> Duration;
    fn op_duration(&self) -> Duration;
    fn action_ops(&self) -> f64;
    fn operation_ops(&self) -> f64;
    fn paused(&self) -> bool;
    fn main_drone(&self) -> usize;
    fn unlock_generation(&self) -> u64;
    fn max_drones(&self) -> usize;
    fn allow_dig(&self) -> bool;
    fn allow_jump(&self) -> bool;
    fn add_operations(&mut self, operations: f64) -> Result<(), String>;
    fn consume_power_operations(&mut self, operations: f64) -> Result<(), String>;
    /// Settle a completed commit round. No script action or timer runs between
    /// its last Power charge and the final clock advance.
    fn finish_round_clock(
        &mut self,
        power: Option<f64>,
        next_ops: f64,
        elapsed_ops: f64,
    ) -> Result<Duration, String> {
        if let Some(operations) = power {
            self.consume_power_operations(operations)?;
        }
        let next = self.now() + self.op_duration() * next_ops;
        self.add_operations(elapsed_ops)?;
        Ok(next)
    }
    fn pause(&mut self, drone: usize) -> Result<(), String>;
    /// A native coroutine reached a debugger yield. Complete ordinary charging
    /// and other drones first; the host pauses at its next Execute boundary.
    fn debugger_yield(&mut self, _drone: usize, _breakpoint: bool) -> Result<(), String> {
        Err("unsupported_native_debugger_yield".into())
    }
    fn assert_feature_unlocked(&self, feature: &'static str) -> Result<(), String>;
    /// One-use counters captured by the last dispatcher reply. No native call
    /// or mutation here: only take the already-copied callback result.
    fn take_counters(&mut self, _drone: usize) -> Option<StateCounters> {
        None
    }
    fn has_jumped(&self) -> Option<bool> {
        None
    }
    fn assert_dependency(
        &mut self,
        _drone: usize,
        feature: &'static str,
        _location: Location,
        _start: i32,
        _end: i32,
    ) -> Result<(), String> {
        self.assert_feature_unlocked(feature)
    }
    fn spawn_drone(
        &mut self,
        request: SpawnRequest<'_>,
        vm: &mut Vm,
    ) -> Result<SpawnedDrone, String>;
    /// Publish native op/location/wait/pending-effect shadows before the next
    /// dispatcher call, including actions that inspect other drones. No RNG.
    fn sync_states(
        &mut self,
        _vm: &Vm,
        _states: &[Option<Box<Thread>>],
        _global_ops: f64,
        _next_time: Duration,
    ) -> Result<(), String> {
        Ok(())
    }
    #[cfg(feature = "ordinary-farm")]
    fn confirmed_spawn(&mut self) {}
    fn event(&mut self, _event: SchedulerEvent<'_>, _vm: &Vm) -> Result<(), String> {
        Ok(())
    }
    /// Standalone speed-change rescheduling only. Native ports return exact
    /// CounterDelta entries in EffectReply instead, and leave this None.
    fn digging_remaining(&self, _drone: usize) -> Option<Duration> {
        None
    }
    fn remove_drone(&mut self, drone: usize) -> Result<(), String>;
    fn finish_execution(&mut self) -> Result<(), String>;
    /// Standalone draws one world seed. External mode returns None and creates
    /// the native shadow exactly once; Host::script_random owns all later draws.
    fn script_random(&mut self, drone: usize) -> Result<Option<MonoRandom>, String>;
    fn external_random(&self) -> bool {
        false
    }
    fn apply_effect(
        &mut self,
        drone: usize,
        request: &Request,
        vm: &mut Vm,
        host: &mut impl Host,
        policy: EffectPolicy,
    ) -> Result<EffectReply, EffectError>;
}
/// Standalone timer/horizon driver. Deliberately separate from SchedulerWorld.
pub trait SimulationDriver: SchedulerWorld {
    fn advance(
        &mut self,
        goal: Duration,
        next: Option<Duration>,
        executing: bool,
    ) -> Result<Advance, String>;
}
impl SimulationDriver for World {
    fn advance(
        &mut self,
        goal: Duration,
        next: Option<Duration>,
        executing: bool,
    ) -> Result<Advance, String> {
        World::advance(self, goal, next, executing).map_err(|e| e.to_string())
    }
}
impl World {
    /// The seed of a new drone's `random()`.
    pub(crate) fn script_seed(&mut self) -> Result<i32, String> {
        self.random.random.next_i32().map_err(|e| e.to_string())
    }
}
impl SchedulerWorld for World {
    fn current_game_rules(&self) -> bool {
        self.catalogue.current_game_rules
    }
    fn leaderboard_node_limit(&self) -> Option<usize> {
        use crate::assets::LeaderboardType;
        (self.catalogue.current_game_rules
            && matches!(
                self.leaderboard_type,
                LeaderboardType::Reset | LeaderboardType::FarmResources
            ))
        .then_some(100_000)
    }

    #[inline]
    fn read_query(&self, drone: usize, request: &Request) -> Option<(Value, f64)> {
        let (number, operations) = match request.code {
            builtin::GET_TIME => (self.clock.now.seconds(), 0.0),
            builtin::NUM_ITEMS => {
                let Is::Resource { index, .. } = request.arguments.first()?.kind() else {
                    return None;
                };
                (*self.stock.items.get(index as usize)?, self.operation_ops)
            }
            _ => return None,
        };
        self.drones.get(drone)?.as_ref()?;
        Some((Value::Number(number), operations))
    }
    #[cfg(feature = "ordinary-farm")]
    fn confirmed_spawn(&mut self) {
        self.controller_events.achievement("USE_MULTIPLE_DRONES");
        if self.controller_events.attached() && self.drones.iter().flatten().count() == 32 {
            self.controller_events.achievement("SWARM");
        }
    }
    #[cfg(feature = "ordinary-farm")]
    fn event(&mut self, event: SchedulerEvent<'_>, _: &Vm) -> Result<(), String> {
        if matches!(event, SchedulerEvent::Error(_)) {
            self.controller_events.achievement("CAUSE_A_RUNTIME_ERROR");
        }
        Ok(())
    }

    #[inline]
    fn now(&self) -> Duration {
        self.clock.now
    }
    #[inline]
    fn op_duration(&self) -> Duration {
        self.op_duration
    }
    #[inline]
    fn action_ops(&self) -> f64 {
        self.action_ops
    }
    #[inline]
    fn operation_ops(&self) -> f64 {
        self.operation_ops
    }
    #[inline]
    fn paused(&self) -> bool {
        self.clock.paused
    }
    #[inline]
    fn main_drone(&self) -> usize {
        self.main_drone
    }
    #[inline]
    fn unlock_generation(&self) -> u64 {
        self.unlocks.generation
    }
    #[inline]
    fn max_drones(&self) -> usize {
        self.unlocks.max_drones(&self.catalogue) as usize
    }
    fn allow_dig(&self) -> bool {
        self.leaderboard_type == crate::assets::LeaderboardType::None
            || self.underground.generation.enabled
    }
    fn allow_jump(&self) -> bool {
        matches!(
            self.leaderboard_type,
            crate::assets::LeaderboardType::None | crate::assets::LeaderboardType::Simulation
        )
    }
    #[inline]
    fn add_operations(&mut self, ops: f64) -> Result<(), String> {
        World::add_operations(self, ops);
        Ok(())
    }
    #[inline]
    fn consume_power_operations(&mut self, ops: f64) -> Result<(), String> {
        World::consume_power_operations(self, ops);
        Ok(())
    }
    fn pause(&mut self, drone: usize) -> Result<(), String> {
        self.main_drone = drone;
        self.clock.paused = true;
        Ok(())
    }
    fn assert_feature_unlocked(&self, feature: &'static str) -> Result<(), String> {
        World::assert_feature_unlocked(self, feature).map_err(|e| e.0)
    }
    fn spawn_drone(
        &mut self,
        request: SpawnRequest<'_>,
        _: &mut Vm,
    ) -> Result<SpawnedDrone, String> {
        Ok(SpawnedDrone {
            slot: World::add_drone(self, request.parent).map_err(|e| e.to_string())?,
            generation: self.drone_generation,
        })
    }
    fn digging_remaining(&self, drone: usize) -> Option<Duration> {
        self.drones
            .get(drone)
            .and_then(Option::as_ref)
            .map(|d| d.digging_remaining(self.clock.now))
    }
    fn remove_drone(&mut self, drone: usize) -> Result<(), String> {
        World::remove_drone(self, drone).map_err(|e| e.to_string())
    }
    fn finish_execution(&mut self) -> Result<(), String> {
        World::finish_execution(self).map_err(|e| e.to_string())
    }
    fn script_random(&mut self, _: usize) -> Result<Option<MonoRandom>, String> {
        Ok(Some(MonoRandom::new(self.script_seed()?)))
    }
    // Keep the default adapter inside the shared scheduler's dispatcher, as
    // before extraction. Native ports remain synchronous callback boundaries.
    #[inline(always)]
    fn apply_effect(
        &mut self,
        id: usize,
        request: &Request,
        vm: &mut Vm,
        host: &mut impl Host,
        policy: EffectPolicy,
    ) -> Result<EffectReply, EffectError> {
        let heap = &mut vm.heap;
        let code = request.code;
        let args = &request.arguments;
        let mut reply = EffectReply {
            value: Value::None,
            operations: self.operation_ops,
            consumed_operations: 0.0,
            clear_spawned: false,
            rebases: vec![],
        };
        match code {
            builtin::PRINT => {
                host.output(
                    heap.string_view(args[0])
                        .ok_or("invalid print text")?
                        .as_slice(),
                )
                .map_err(|e| format!("output: {e:?}"))?;
                reply.operations = (1.0 / self.op_duration.seconds()).floor();
                reply.consumed_operations = reply.operations;
            }
            builtin::TAP => reply.operations = (0.1 / self.op_duration.seconds()).floor(),
            #[cfg(feature = "ordinary-farm")]
            builtin::SIMULATE if self.accepts_child_simulations => {
                self.pending_simulation =
                    Some(Box::new(super::simulation::Call::read(self, heap, args)?));
                self.clock.paused = true;
                reply.operations = self.action_ops;
            }
            #[cfg(feature = "ordinary-farm")]
            builtin::LEADERBOARD_RUN
                if self.accepts_child_simulations && self.controller_events.attached() =>
            {
                let (_, index) = args[0].resource().ok_or("error_wrong_args")?;
                let board = &self.catalogue.boards[&self.catalogue.board_order[index as usize]];
                let unlock = match board.dlc {
                    crate::assets::DlcType::None => "leaderboard",
                    crate::assets::DlcType::Mining => "underground_leaderboard",
                };
                self.assert_unlocked(unlock).map_err(|error| error.0)?;
                let entry = String::from_utf16(
                    heap.string_view(args[1])
                        .ok_or("error_wrong_args")?
                        .as_slice(),
                )
                .map_err(|_| "error_file_not_found")?;
                let scale = args[2].number().ok_or("error_wrong_args")?;
                self.controller_events.emit(
                    || {
                        serde_json::json!({
                            "kind":"leaderboard_start","board":board.name,"entry":entry,
                            "drone":id,"speed_bits":format!("{:016x}", scale.to_bits())
                        })
                    },
                    true,
                );
                self.clock.paused = true;
                reply.operations = self.action_ops;
            }
            builtin::SIMULATE | builtin::LEADERBOARD_RUN => {
                if self.leaderboard_type == crate::assets::LeaderboardType::None {
                    return Err("unsupported_main_game_simulation_handoff".into());
                }
                reply.operations = self.action_ops;
            }
            builtin::DIG
            | builtin::GET_HARDNESS
            | builtin::GET_STABILITY
            | builtin::PROSPECT_IRON
            | builtin::PROSPECT_QUARTZ
            | builtin::PUSH
            | builtin::CAN_PUSH
            | builtin::PLACE
            | builtin::JUMP => {
                let action = self.mining_request(code, args, policy)?;
                let outcome = World::mining_action(self, id, action).map_err(|e| e.to_string())?;
                reply.value = self.world_value(heap, outcome.value)?;
                reply.operations = outcome.operations;
                if !outcome.charges_power {
                    reply.consumed_operations = outcome.operations;
                }
            }
            _ => {
                let action = self.action_request(code, args)?;
                let outcome = World::action(self, id, action).map_err(|e| e.to_string())?;
                reply.value = self.world_value(heap, outcome.value)?;
                reply.operations = outcome.operations;
                if !outcome.charges_power {
                    reply.consumed_operations = outcome.operations;
                }
                reply.clear_spawned = outcome.clear_spawned;
            }
        }
        Ok(reply)
    }
}
impl World {
    fn resource_name(&self, value: Value) -> Result<String, String> {
        let (category, index) = value.resource().ok_or("expected catalogue resource")?;
        let index = index as usize;
        let catalogue = &self.catalogue;
        let name = match category {
            0 => catalogue
                .items
                .get(index)
                .map(|definition| &definition.name),
            1 => catalogue.entity_order.get(index),
            2 => catalogue.ground_order.get(index),
            3 => catalogue.unlock_order.get(index),
            4 => catalogue.board_order.get(index),
            5 => catalogue.hat_order.get(index),
            _ => None,
        };
        name.cloned()
            .ok_or_else(|| "invalid catalogue index".into())
    }
    fn entity_id(&self, value: Value) -> Result<u16, String> {
        match value.kind() {
            Is::Resource { category: 1, index }
                if self.catalogue.entity_defs.len() > index as usize =>
            {
                Ok(index as u16)
            }
            _ => Err("invalid catalogue index".into()),
        }
    }
    pub(crate) fn action_request(&self, code: u16, args: &[Value]) -> Result<Action, String> {
        let direction = || match args.first().map(|value| value.kind()) {
            Some(Is::Direction(value)) => Ok(Direction::ALL[value as usize]),
            _ => Err("expected direction".to_string()),
        };
        let optional = || {
            if args.is_empty() {
                Ok(None)
            } else {
                direction().map(Some)
            }
        };
        let number = |index: usize| {
            args.get(index)
                .and_then(|value| value.number())
                .ok_or_else(|| "expected numeric argument".to_string())
        };
        Ok(match code {
            builtin::HARVEST => Action::Harvest,
            builtin::CAN_HARVEST => Action::CanHarvest,
            builtin::PLANT => Action::Plant(self.entity_id(args[0])?),
            builtin::MOVE => Action::Move(direction()?),
            builtin::CAN_MOVE => Action::CanMove(direction()?),
            builtin::SWAP => Action::Swap(direction()?),
            builtin::TILL => Action::Till,
            builtin::GET_POS_X => Action::GetX,
            builtin::GET_POS_Y => Action::GetY,
            builtin::GET_POS_Z => Action::GetZ(optional()?),
            builtin::GET_WORLD_SIZE => Action::GetWorldSize,
            builtin::GET_ENTITY_TYPE => Action::GetEntity(optional()?),
            builtin::GET_GROUND_TYPE => Action::GetGround(optional()?),
            builtin::GET_WATER => Action::GetWater,
            builtin::USE_ITEM => {
                let Is::Resource { index, .. } = args[0].kind() else {
                    return Err("expected item".into());
                };
                Action::UseItem {
                    item: index as usize,
                    number: mono_i32(number(1)?),
                }
            }
            builtin::NUM_ITEMS => {
                let Is::Resource { index, .. } = args[0].kind() else {
                    return Err("expected item".into());
                };
                Action::NumItems(index as usize)
            }
            builtin::GET_COST => {
                if matches!(args[0].kind(), Is::Resource { category: 3, .. }) {
                    Action::UnlockCost {
                        name: self.resource_name(args[0])?,
                        level: if args.len() > 1 {
                            mono_i32(number(1)?)
                        } else {
                            -1
                        },
                    }
                } else {
                    Action::EntityCost(self.entity_id(args[0])?)
                }
            }
            builtin::UNLOCK => Action::Unlock(self.resource_name(args[0])?),
            builtin::NUM_UNLOCKED => Action::NumUnlocked(self.resource_name(args[0])?),
            builtin::CLEAR => Action::Clear,
            builtin::GET_COMPANION => Action::Companion,
            builtin::MEASURE => Action::Measure(optional()?),
            builtin::GET_TIME => Action::GetTime,
            builtin::SET_EXECUTION_SPEED => Action::SetExecutionSpeed(number(0)?),
            builtin::SET_WORLD_SIZE => Action::SetWorldSize(mono_i32(number(0)?)),
            builtin::HOVER => Action::Hover(mono_i32(number(0)?)),
            builtin::GET_HOVER => Action::GetHover,
            builtin::CHANGE_HAT => Action::ChangeHat(Name::new(&self.resource_name(args[0])?)),
            builtin::DO_A_FLIP => Action::DoFlip,
            builtin::PET_THE_PIGGY => Action::PetPiggy,
            _ => {
                return Err(format!(
                    "unimplemented_world_request:{}",
                    crate::ast::BUILTINS[code as usize]
                ));
            }
        })
    }
    pub(crate) fn mining_request(
        &self,
        code: u16,
        args: &[Value],
        policy: EffectPolicy,
    ) -> Result<crate::mining::Action, String> {
        use crate::mining::Action as Mining;
        let direction = || match args.first().map(|value| value.kind()) {
            Some(Is::Direction(value)) => Ok(Direction::ALL[value as usize]),
            _ => Err("expected direction".to_string()),
        };
        let optional = || {
            if args.is_empty() {
                Ok(None)
            } else {
                direction().map(Some)
            }
        };
        Ok(match code {
            builtin::DIG => {
                if !policy.allow_dig {
                    return Err("error_dig_not_allowed".into());
                }
                Mining::Dig
            }
            builtin::GET_HARDNESS => Mining::Hardness(optional()?),
            builtin::GET_STABILITY => Mining::Stability(optional()?),
            builtin::PROSPECT_IRON => Mining::ProspectIron,
            builtin::PROSPECT_QUARTZ => Mining::ProspectQuartz,
            builtin::PUSH => Mining::Push(direction()?),
            builtin::CAN_PUSH => Mining::CanPush(direction()?),
            builtin::PLACE => Mining::Place(Name::new(&self.resource_name(args[0])?)),
            builtin::JUMP => {
                if !policy.allow_jump {
                    return Err("error_jump_not_allowed".into());
                }
                let unlock = self.resource_name(args[0])?;
                let features: Vec<_> = self
                    .catalogue
                    .features
                    .iter()
                    .filter(|feature| {
                        !feature.jump_unlock.is_empty() && feature.jump_unlock == unlock
                    })
                    .map(|feature| feature.name.clone())
                    .collect();
                if features.is_empty() {
                    return Err("error_non_jumpable_unlock".into());
                }
                if policy.has_jumped {
                    return Err("error_can_only_jump_once".into());
                }
                Mining::Jump(features)
            }
            _ => {
                return Err(format!(
                    "unknown_mining_request:{}",
                    crate::ast::BUILTINS[code as usize]
                ));
            }
        })
    }
    pub(crate) fn world_value(
        &self,
        heap: &mut Heap,
        value: surface::Value,
    ) -> Result<Value, String> {
        Ok(match value {
            surface::Value::None => Value::None,
            surface::Value::Bool(value) => Value::Bool(value),
            surface::Value::Number(value) => Value::Number(value),
            surface::Value::Direction(value) => Value::Direction(value),
            surface::Value::Text(value) => heap.string(&value),
            surface::Value::Entity(index) => Value::Resource(1, index as u32),
            surface::Value::Ground(name, variant) => {
                let ground = self
                    .catalogue
                    .ground(name)
                    .ok_or_else(|| format!("unknown_ground:{name}"))?;
                heap.ground(ground.id as u32, variant, &ground.name)
            }
            surface::Value::Position(position) => heap.tuple(vec![
                Value::Number(position.x as f64),
                Value::Number(position.y as f64),
            ]),
            surface::Value::Companion(index, position) => {
                let entity = Value::Resource(1, index as u32);
                let position = heap.tuple(vec![
                    Value::Number(position.x as f64),
                    Value::Number(position.y as f64),
                ]);
                heap.tuple(vec![entity, position])
            }
            surface::Value::Cost(stock) => {
                let dict = heap.dict();
                for id in stock.ids() {
                    heap.dict_insert(
                        dict,
                        Value::Resource(0, id as u32),
                        Value::Number(stock.items[id]),
                    )
                    .map_err(|error| format!("cost dictionary: {error:?}"))?;
                }
                dict
            }
        })
    }
}
