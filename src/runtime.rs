//! Multi-drone execution and the boundary between the script VM and world.
//! Interpreter work is speculative until the original scheduler's side-effect
//! phase; timers and resource payments are always applied in clock order.
use crate::{
    ast::builtin,
    numeric::Duration,
    run::Patience,
    surface::{Advance, World},
    value::{DroneHandle, Object, Value, ValueError},
    vm::{Host, LEADERBOARD_CODE_TOO_LARGE, Location, Request, Thread, Vm},
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Failure {
    pub key: String,
    pub drone: usize,
    pub location: Option<Location>,
    pub start: i32,
    pub end: i32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Timer,
    Execution,
    Finished,
    Goal,
    Paused,
    Deadlocked,
    Fault,
}

pub mod phases;
pub mod port;
#[cfg(feature = "ordinary-farm")]
pub(crate) mod simulation;
use port::{
    EffectError, EffectPolicy, SchedulerEvent, SchedulerWorld, SimulationDriver, SpawnRequest,
};

pub struct Execution<W = World> {
    pub world: W,
    pub vm: Vm,
    /// Each drone's thread. Outside the runtime, change one only through
    /// `thread_mut`, which tells the schedule to reread its rows.
    states: Vec<Option<Box<Thread>>>,
    pub global_ops: f64,
    pub next_time: Duration,
    pub stopped: bool,
    pub failure: Option<Failure>,
    pub native_fault: Option<Failure>,
    pub return_value: Option<Value>,
    pub allow_locked_features: bool,
    pub steps: u64,
    pub allow_dig: bool,
    pub allow_jump: bool,
    pub has_jumped: bool,
    pub patience: Option<Arc<Patience>>,
    abandoned: bool,
    collection_threshold: usize,
    proven_generation: u64,
    phase: phases::PhaseState,
    schedule: Schedule,
}

mod schedule;
use schedule::{Bits, Schedule};

impl<W: SchedulerWorld> Execution<W> {
    pub fn new(mut world: W, mut vm: Vm, entry: &str) -> Result<Self, String> {
        vm.current_game_rules = world.current_game_rules();
        vm.set_leaderboard_node_limit(world.leaderboard_node_limit());
        let random = world.script_random(0)?;
        let mut state = vm
            .start(
                entry,
                random.unwrap_or_else(|| crate::random::MonoRandom::new(0)),
                0.0,
                0,
            )
            .map_err(|error| format!("{error:?}"))?;
        state.external_random = world.external_random();
        let next_time = world.now();
        let allow_dig = world.allow_dig();
        let allow_jump = world.allow_jump();
        Ok(Self {
            world,
            vm,
            states: vec![Some(Box::new(state))],
            global_ops: 0.0,
            next_time,
            stopped: false,
            failure: None,
            native_fault: None,
            return_value: None,
            allow_locked_features: false,
            steps: 0,
            allow_dig,
            allow_jump,
            has_jumped: false,
            patience: None,
            abandoned: false,
            collection_threshold: 8192,
            proven_generation: 0,
            phase: Default::default(),
            schedule: Schedule::default(),
        })
    }
    /// Attach already-initialized native state(s), including exact StartOpCount,
    /// consumed counters and handle generations. No world seed is drawn here.
    pub fn from_states(
        world: W,
        vm: Vm,
        mut states: Vec<Option<Box<Thread>>>,
        global_ops: f64,
        next_time: Duration,
    ) -> Self {
        for state in states.iter_mut().flatten() {
            state.external_random = world.external_random();
        }
        let allow_dig = world.allow_dig();
        let allow_jump = world.allow_jump();
        Self {
            world,
            vm,
            states,
            global_ops,
            next_time,
            stopped: false,
            failure: None,
            native_fault: None,
            return_value: None,
            allow_locked_features: false,
            steps: 0,
            allow_dig,
            allow_jump,
            has_jumped: false,
            patience: None,
            abandoned: false,
            collection_threshold: 8192,
            proven_generation: 0,
            phase: Default::default(),
            schedule: Schedule::default(),
        }
    }
    /// The world, VM and main thread of an execution that has not advanced.
    pub(crate) fn into_unstarted(self) -> Option<(W, Vm, Box<Thread>)> {
        if self.steps != 0 {
            return None;
        }
        let state = self.states.into_iter().next()??;
        Some((self.world, self.vm, state))
    }
    /// A finished execution, as one that ran elsewhere left it.
    pub(crate) fn finished(
        world: W,
        vm: Vm,
        slots: usize,
        global_ops: f64,
        next_time: Duration,
    ) -> Self {
        let states = std::iter::repeat_with(|| None).take(slots).collect();
        Self {
            stopped: true,
            ..Self::from_states(world, vm, states, global_ops, next_time)
        }
    }
    /// Every drone's thread, by drone slot.
    pub fn states(&self) -> &[Option<Box<Thread>>] {
        &self.states
    }
    /// Sets the main drone's starting globals.
    pub fn initialize_globals(
        &mut self,
        globals: &serde_json::Map<String, serde_json::Value>,
        host: &impl Host,
    ) -> crate::value::Result<()> {
        self.schedule.stale = true;
        let main = self.states[0].as_deref_mut().expect("main drone");
        self.vm.initialize_globals(main, globals, host)
    }
    /// One live drone's thread, for a change made outside the scheduler.
    pub fn thread_mut(&mut self, id: usize) -> Option<&mut Thread> {
        self.schedule.stale = true;
        self.states.get_mut(id)?.as_deref_mut()
    }
    /// Advances the simulation clock and recurring timers across a pure-compute
    /// run that produced `total_ops` operations with no world actions, matching
    /// `Execution::execute` chunking and power accounting exactly.
    pub fn advance_pure_ops(
        &mut self,
        total_ops: f64,
        goal: Duration,
    ) -> Result<(Progress, u64), String>
    where
        W: SimulationDriver,
    {
        let mut events = 0_u64;
        loop {
            match self
                .world
                .advance(goal, Some(self.next_time), true)
                .map_err(|error| error.to_string())?
            {
                Advance::Timer => events = events.wrapping_add(1),
                Advance::Idle => return Ok((Progress::Goal, events)),
                Advance::Paused => return Ok((Progress::Paused, events)),
                Advance::Execute { budget } => {
                    events = events.wrapping_add(1);
                    let target = (self.global_ops
                        + 199.0_f64.min(budget.ratio(self.world.op_duration())))
                    .floor();
                    let previous = self.global_ops;
                    let step_end = (target + 1.0).min(total_ops);
                    let advance_ops = target.min(step_end);
                    self.global_ops = step_end;
                    self.world.add_operations(advance_ops - previous)?;
                    let consumed = step_end - previous;
                    self.next_time = self.world.finish_round_clock(
                        Some(consumed),
                        step_end - advance_ops,
                        step_end.min(target) - advance_ops,
                    )?;
                    if self.global_ops >= total_ops {
                        self.stopped = true;
                        self.world.finish_execution()?;
                        return Ok((Progress::Finished, events));
                    }
                }
            }
        }
    }
    pub fn advance(&mut self, goal: Duration, host: &mut impl Host) -> Result<Progress, String>
    where
        W: SimulationDriver,
    {
        if self.native_fault.is_some() {
            return Ok(Progress::Fault);
        }
        if self.failure.is_some() {
            return Ok(Progress::Paused);
        }
        if self.stopped {
            return Ok(Progress::Finished);
        }
        match self
            .world
            .advance(goal, Some(self.next_time), true)
            .map_err(|error| error.to_string())?
        {
            Advance::Timer => Ok(Progress::Timer),
            Advance::Idle => Ok(Progress::Goal),
            Advance::Paused => Ok(Progress::Paused),
            Advance::Execute { budget } => {
                if self
                    .states
                    .iter()
                    .flatten()
                    .all(|state| state.awaited.is_some())
                {
                    return Ok(Progress::Deadlocked);
                }
                self.execute(budget, host)?;
                self.steps = self.steps.wrapping_add(1);
                if self.abandoned || self.steps.is_multiple_of(256) && self.impatient(host) {
                    return Ok(Progress::Goal);
                }
                // Collection timing is unobservable; scale it with the live heap.
                // Allowing twice the live heap between collections halves the
                // tracing per allocation for about 1.6x the peak memory; with
                // 12 seeds in parallel, Dynamite Multi still runs 11% faster.
                if self.vm.heap.allocations_since_collection() > self.collection_threshold {
                    let roots: Vec<_> = self.return_value.into_iter().collect();
                    let collection = self
                        .vm
                        .collect(self.states.iter().flatten().map(|state| &**state), &roots)
                        .map_err(|error| format!("VM collection: {error:?}"))?;
                    self.collection_threshold =
                        16384.max(4 * (collection.objects_live + collection.stores_live));
                }
                Ok(if self.native_fault.is_some() {
                    Progress::Fault
                } else if self.failure.is_some() {
                    Progress::Paused
                } else if self.stopped {
                    Progress::Finished
                } else {
                    Progress::Execution
                })
            }
        }
    }
    pub(crate) fn error(
        &mut self,
        id: usize,
        key: String,
        error: Option<ValueError>,
    ) -> Result<(), String> {
        let state = self.states[id].as_ref().unwrap();
        let (start, end) = error
            .map(|error| (error.start, error.end))
            .unwrap_or((-1, -1));
        self.failure = Some(Failure {
            key,
            drone: id,
            location: state.active.current,
            start,
            end,
        });
        self.world.pause(id)?;
        self.world.event(
            SchedulerEvent::Error(self.failure.as_ref().unwrap()),
            &self.vm,
        )?;
        Ok(())
    }
    /// Standalone Execute invocation. Native integrations use the phase API.
    pub fn execute(&mut self, budget: Duration, host: &mut impl Host) -> Result<(), String> {
        if self.phase.pending.is_some() {
            return Err("pending_scheduler_phase".into());
        }
        self.vm.allow_locked_features = self.allow_locked_features;
        let target =
            (self.global_ops + 199.0_f64.min(budget.ratio(self.world.op_duration()))).floor();
        // The rounds keep every row current, and changes from outside mark
        // the schedule stale.
        if self.schedule.stale || self.schedule.len() != self.states.len() {
            self.schedule.refresh_all(&self.states);
        }
        debug_assert!(
            self.schedule.matches(&self.states),
            "schedule rows differ from the threads"
        );
        let mut rounds = 0_u32;
        loop {
            let round = self.vm_round(target, host);
            if !self.commit_round(round, host)? {
                break;
            }
            // A loop that takes no time stays in here.
            rounds = rounds.wrapping_add(1);
            if rounds.is_multiple_of(4096) && self.impatient(host) {
                self.abandoned = true;
                break;
            }
        }
        Ok(())
    }
    fn impatient(&self, host: &impl Host) -> bool {
        self.patience
            .as_ref()
            .is_some_and(|patience| patience.ends(self.world.now(), host.lines()))
    }
    /// The schedule rows must match `states` on entry; both round functions
    /// keep them current.
    #[inline(always)]
    fn vm_round(&mut self, target: f64, host: &mut impl Host) -> phases::Round {
        let previous = self.global_ops;
        if self.proven_generation != self.world.unlock_generation() {
            self.proven_generation = self.world.unlock_generation();
            self.vm.proven_builtins = 0;
            self.vm.proven_features = 0;
        }
        let main = self.world.main_drone();
        let mut dependencies = self.phase.dependencies;
        self.schedule.retarget(target);
        // Stepping changes only the stepped thread's row, so each word of the
        // steppable set can be read before its drones step.
        let mut paused_at = None;
        'step: for word in 0..self.schedule.words() {
            for bit in Bits(self.schedule.due_word(word)) {
                let id = word * 64 + bit;
                let state = self.states[id].as_mut().unwrap();
                // Only the VM reads this flag, and only while stepping.
                state.is_main = state.drone_id == main;
                if let Err(error) = self.vm.step(state, target, host) {
                    if error.key.ends_with("Exception") {
                        state.fault = Some(error);
                    } else {
                        state.error = Some(error);
                    }
                    state.request = Some(Request {
                        name: "$error",
                        code: crate::ast::builtin::ERROR,
                        arguments: vec![],
                    });
                }
                // Only a stepped drone can have recorded new requirements.
                dependencies |= !state.dependencies.is_empty();
                let paused = self.vm.observe_nodes && state.observer_paused;
                self.schedule.set_row(id, Some(state));
                if paused {
                    paused_at = Some(id);
                    break 'step;
                }
            }
        }
        // The original post-step bounds over running drones in ascending
        // order; a pausing drone ended that pass before its own row.
        let (minimum, advance_ops) = match paused_at {
            None => self.schedule.round_bounds(target),
            Some(stop) => self.schedule.round_bounds_before(target, stop),
        };
        phases::Round {
            target,
            previous,
            minimum,
            advance_ops,
            dependencies,
        }
    }
    #[inline(always)]
    fn commit_round(&mut self, round: phases::Round, host: &mut impl Host) -> Result<bool, String> {
        if self.vm.observe_nodes
            && self
                .states
                .iter()
                .flatten()
                .any(|state| state.observer_paused)
        {
            let drone = self
                .states
                .iter()
                .flatten()
                .find(|state| state.observer_paused)
                .unwrap()
                .drone_id;
            self.world.pause(drone)?;
            return Ok(false);
        }
        let phases::Round {
            target,
            previous,
            minimum,
            advance_ops,
            dependencies,
        } = round;
        // Requirement failures never change operation counts or waits.
        self.global_ops = minimum;
        if dependencies {
            self.check_dependencies()?;
            self.phase.dependencies = false;
            self.schedule.refresh_all(&self.states);
        }
        self.world.add_operations(advance_ops - previous)?;
        let mut power = None;
        if !self.stopped && !self.world.paused() {
            let mut consumed = 0.0;
            // Rows without unconsumed operations would contribute exactly +0.0.
            for word in 0..self.schedule.words() {
                for bit in Bits(self.schedule.take_unconsumed(word)) {
                    let state = self.states[word * 64 + bit].as_mut().unwrap();
                    consumed += state.consume_ops();
                }
            }
            // The global counter is fixed for this pass.
            if self.global_ops.partial_cmp(&target) != Some(std::cmp::Ordering::Greater) {
                let mut id = 0;
                loop {
                    // Observed runs visit every row for debugger yields; the
                    // rest jump to the next drone with a request due now.
                    let next = if self.vm.observe_nodes {
                        (id < self.schedule.len()).then_some(id)
                    } else {
                        self.schedule.next_request(id, self.global_ops)
                    };
                    let Some(next) = next else {
                        break;
                    };
                    id = next;
                    if self.vm.observe_nodes
                        && let Some(state) = self.states[id].as_ref()
                        && state.native_debug_yield == 2
                        && state.awaited.is_none()
                    {
                        self.world.debugger_yield(id, true)?;
                        id += 1;
                        continue;
                    }
                    if self.schedule.has_request(id, self.global_ops) {
                        let state = self.states[id].as_mut().unwrap();
                        if let Some((value, operations)) =
                            self.world.read_query(id, state.request.as_ref().unwrap())
                        {
                            let request = state.request.take().unwrap();
                            state.complete_request(value, operations, false);
                            state.recycle_arguments(request.arguments);
                            consumed += state.consume_ops();
                        } else {
                            consumed += self.apply_effect(id, host)?;
                        }
                        self.schedule.refresh(id, &self.states);
                        if self.stopped || self.native_fault.is_some() {
                            break;
                        }
                    }
                    id += 1;
                }
            }
            if self.native_fault.is_none() {
                power = Some(consumed);
            }
        }
        if self.stopped || self.native_fault.is_some() {
            if let Some(consumed) = power {
                self.world.consume_power_operations(consumed)?;
            }
            return Ok(false);
        }
        let (minimum, running) = self.minimum_running(target);
        self.global_ops = minimum;
        self.next_time = self.world.finish_round_clock(
            power,
            self.global_ops - advance_ops,
            self.global_ops.min(target) - advance_ops,
        )?;
        let mut debug_yielded = false;
        if self.vm.observe_nodes {
            for state in self.states.iter_mut().flatten() {
                if state.native_debug_yield != 0 {
                    // Breakpoint reselection happened in ascending commit order.
                    self.world.debugger_yield(state.drone_id, false)?;
                    state.native_debug_yield = 0;
                    debug_yielded = true;
                }
            }
        }
        Ok(!(self.global_ops > target || self.world.paused() || !running || debug_yielded))
    }
    fn minimum_running(&self, fallback: f64) -> (f64, bool) {
        self.schedule.minimum_running(fallback)
    }
    fn check_dependencies(&mut self) -> Result<(), String> {
        for id in 0..self.states.len() {
            let Some(state) = self.states[id].as_mut() else {
                continue;
            };
            if state.dependencies.is_empty() {
                continue;
            }
            let dependencies = state.dependencies.clone();
            let mut failed = false;
            for (dependency, location) in dependencies {
                let node = &self.vm.codes[location.module as usize].program.nodes[location.node];
                let (start, end) = (node.start, node.end);
                if let Err(error) = self
                    .world
                    .assert_dependency(id, dependency, location, start, end)
                {
                    let failure = ValueError {
                        key: if error == "error_missing_x_unlock" {
                            "error_missing_x_unlock"
                        } else {
                            "error_missing_unlock"
                        },
                        start,
                        end,
                    };
                    self.states[id].as_mut().unwrap().error = Some(failure.clone());
                    self.states[id].as_mut().unwrap().request = Some(Request {
                        name: "$error",
                        code: crate::ast::builtin::ERROR,
                        arguments: vec![],
                    });
                    self.error(id, error, Some(failure))?;
                    failed = true;
                    break;
                }
                self.vm.prove(dependency);
            }
            if !failed {
                self.states[id].as_mut().unwrap().dependencies.clear();
            }
        }
        Ok(())
    }
    fn apply_effect(&mut self, id: usize, host: &mut impl Host) -> Result<f64, String> {
        self.world
            .sync_states(&self.vm, &self.states, self.global_ops, self.next_time)?;
        let mut state = self.states[id].take().unwrap();
        let request = state.request.take().unwrap();
        let code = request.code;
        let args = &request.arguments;
        let mut value = Value::None;
        let mut operations = self.world.operation_ops();
        let mut consumed_delta = 0.0;
        let mut keep = true;
        let mut clear = false;
        let result = (|| -> Result<(), String> {
            match code {
                builtin::ERROR => {
                    if let Some(error) = &state.fault {
                        self.native_fault = Some(Failure {
                            key: error.key.into(),
                            drone: id,
                            location: state.active.current,
                            start: error.start,
                            end: error.end,
                        });
                        operations = 0.0;
                        value = state.active.value;
                        return Ok(());
                    }
                    let error = state.error.clone().ok_or("missing interpreter error")?;
                    self.failure = Some(Failure {
                        key: error.key.into(),
                        drone: id,
                        location: state.active.current,
                        start: error.start,
                        end: error.end,
                    });
                    self.world.pause(id)?;
                    self.world.event(
                        SchedulerEvent::Error(self.failure.as_ref().unwrap()),
                        &self.vm,
                    )?;
                    if error.key == LEADERBOARD_CODE_TOO_LARGE {
                        self.stopped = true;
                        self.world.finish_execution()?;
                    }
                    operations = 0.0;
                    value = state.active.value;
                }
                builtin::TERMINATED => {
                    self.schedule.stale = true;
                    value = state.active.value;
                    for index in 0..self.states.len() {
                        if self.states[index]
                            .as_ref()
                            .is_some_and(|waiter| waiter.awaited == Some(id))
                        {
                            let copied = self
                                .vm
                                .copy_result(value)
                                .map_err(|error| format!("return copy: {error:?}"))?;
                            let waiter = self.states[index].as_mut().unwrap();
                            waiter.awaited = None;
                            waiter.op_count = self.global_ops;
                            waiter.active.value = copied;
                            self.world.event(
                                SchedulerEvent::Wait {
                                    drone: index,
                                    awaited: None,
                                    value: copied,
                                },
                                &self.vm,
                            )?;
                        }
                    }
                    self.world
                        .event(SchedulerEvent::Retired { drone: id, value }, &self.vm)?;
                    if let Some(handle) = state.handle {
                        let Some(Object::Drone(handle)) = self.vm.heap.get_mut(handle) else {
                            return Err("invalid drone handle".into());
                        };
                        handle.return_value = Some(value);
                    }
                    if self.states.iter().all(Option::is_none) {
                        self.return_value = Some(value);
                        self.stopped = true;
                        self.world.finish_execution()?;
                    } else {
                        self.world.remove_drone(id)?;
                    }
                    keep = false;
                    operations = 0.0;
                }
                builtin::SPAWN_DRONE => {
                    self.schedule.stale = true;
                    let count = 1 + self.states.iter().flatten().count();
                    if count >= self.world.max_drones() {
                        value = Value::None;
                    } else {
                        let copied = self
                            .vm
                            .copy_values(args)
                            .map_err(|error| format!("spawn copy: {error:?}"))?;
                        let spawned = self.world.spawn_drone(
                            SpawnRequest {
                                parent: id,
                                arguments: &copied,
                                location: state.active.current,
                                start_ops: self.global_ops + self.world.action_ops(),
                            },
                            &mut self.vm,
                        )?;
                        let drone = spawned.slot;
                        if drone == id || self.states.get(drone).is_some_and(Option::is_some) {
                            return Err("InvalidNativeDroneSlotException".into());
                        }
                        let random = self.world.script_random(drone)?;
                        let mut child = self
                            .vm
                            .start_function(
                                copied[0],
                                copied[1..].to_vec(),
                                random.unwrap_or_else(|| crate::random::MonoRandom::new(0)),
                                self.global_ops + self.world.action_ops(),
                                drone,
                                state.active.current,
                            )
                            .map_err(|error| format!("spawn start: {error:?}"))?;
                        child.external_random = self.world.external_random();
                        value = self.vm.heap.alloc(Object::Drone(DroneHandle {
                            id: drone as i32,
                            generation: spawned.generation,
                            return_value: None,
                        }));
                        child.handle = Some(value);
                        if drone >= self.states.len() {
                            self.states.resize_with(drone + 1, || None);
                        }
                        self.states[drone] = Some(Box::new(child));
                        #[cfg(feature = "ordinary-farm")]
                        self.world.confirmed_spawn();
                        operations = self.world.action_ops();
                    }
                }
                builtin::WAIT_FOR | builtin::HAS_FINISHED => {
                    let Some(Object::Drone(handle)) = self.vm.heap.get(args[0]).cloned() else {
                        return Err("invalid wait handle".into());
                    };
                    if code == builtin::HAS_FINISHED {
                        value = Value::Bool(handle.return_value.is_some());
                    } else if let Some(result) = handle.return_value {
                        value = self
                            .vm
                            .copy_result(result)
                            .map_err(|error| format!("wait copy: {error:?}"))?;
                    } else {
                        state.awaited = Some(handle.id as usize);
                        value = state.active.value;
                    }
                    // A completion query does not attach or wake a waiter.
                    // Keep its normal return/charge but do not invent a wait
                    // transition in the native scheduler observer stream.
                    if code == builtin::WAIT_FOR {
                        self.world.event(
                            SchedulerEvent::Wait {
                                drone: id,
                                awaited: state.awaited,
                                value,
                            },
                            &self.vm,
                        )?;
                    }
                }
                builtin::NUM_DRONES => {
                    value = Value::Number((1 + self.states.iter().flatten().count()) as f64)
                }
                builtin::MAX_DRONES => value = Value::Number(self.world.max_drones() as f64),
                _ => {
                    let reply = self.world.apply_effect(
                        id,
                        &request,
                        &mut self.vm,
                        host,
                        EffectPolicy {
                            allow_dig: self.allow_dig,
                            allow_jump: self.allow_jump,
                            has_jumped: self.has_jumped,
                        },
                    );
                    let reply = match reply {
                        Ok(reply) => reply,
                        Err(EffectError::Standalone(error)) => return Err(error),
                        Err(EffectError::Script { key, start, end }) => {
                            self.failure = Some(Failure {
                                key,
                                drone: id,
                                location: state.active.current,
                                start,
                                end,
                            });
                            self.world.pause(id)?;
                            self.world.event(
                                SchedulerEvent::Error(self.failure.as_ref().unwrap()),
                                &self.vm,
                            )?;
                            value = state.active.value;
                            operations = 0.0;
                            return Ok(());
                        }
                        Err(EffectError::AppliedScript {
                            key,
                            start,
                            end,
                            reply,
                        }) => {
                            self.failure = Some(Failure {
                                key,
                                drone: id,
                                location: state.active.current,
                                start,
                                end,
                            });
                            self.world.pause(id)?;
                            self.world.event(
                                SchedulerEvent::Error(self.failure.as_ref().unwrap()),
                                &self.vm,
                            )?;
                            *reply
                        }
                        Err(EffectError::HostFault(key)) => {
                            self.native_fault = Some(Failure {
                                key,
                                drone: id,
                                location: state.active.current,
                                start: -1,
                                end: -1,
                            });
                            return Ok(());
                        }
                    };
                    value = reply.value;
                    operations = reply.operations;
                    consumed_delta = reply.consumed_operations;
                    clear = reply.clear_spawned;
                    if code == builtin::JUMP {
                        self.has_jumped = self.world.has_jumped().unwrap_or(true);
                    }
                    if code == builtin::SET_EXECUTION_SPEED {
                        self.schedule.stale = true;
                        for (index, other) in self.states.iter_mut().enumerate() {
                            if let (Some(other), Some(remaining)) =
                                (other, self.world.digging_remaining(index))
                                && remaining.0 > 0
                            {
                                let rescheduled =
                                    self.global_ops + remaining.ratio(self.world.op_duration());
                                other.last_consumed += rescheduled - other.op_count;
                                other.op_count = rescheduled;
                            }
                        }
                    }
                    self.schedule.stale |= !reply.rebases.is_empty();
                    for rebase in reply.rebases {
                        if let Some(other) =
                            self.states.get_mut(rebase.drone).and_then(Option::as_mut)
                        {
                            other.op_count += rebase.operations;
                            other.last_consumed += rebase.consumed_operations;
                            if let Some(counters) = self.world.take_counters(rebase.drone) {
                                other.op_count = counters.op_count;
                                other.last_consumed = counters.last_consumed;
                            }
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            if self.world.external_random() || error.ends_with("Exception") {
                self.native_fault = Some(Failure {
                    key: error,
                    drone: id,
                    location: state.active.current,
                    start: -1,
                    end: -1,
                });
                state.request = Some(request);
                self.states[id] = Some(state);
                return Ok(0.0);
            }
            if let Some(key) = [
                "error_jump_not_allowed",
                "error_dig_not_allowed",
                "error_non_jumpable_unlock",
                "error_can_only_jump_once",
                "error_place_too_high",
                "error_plant_not_allowed",
                "error_negative_use_item",
                "error_missing_x_unlock",
            ]
            .into_iter()
            .find(|key| *key == error)
            {
                state.error = Some(ValueError::new(key));
                if code == builtin::DIG && key == "error_missing_x_unlock" {
                    // The native dispatcher sets success before attempting the
                    // implicit mining hat change, which can fail before charging.
                    state.active.value = Value::Bool(true);
                }
            }
            self.states[id] = Some(state);
            self.error(id, error, None)?;
            return Ok(0.0);
        }
        if self.native_fault.is_some() {
            state.request = Some(request);
            self.states[id] = Some(state);
            return Ok(0.0);
        }
        state.complete_request(value, operations, false);
        if consumed_delta != 0.0 {
            state.last_consumed += consumed_delta;
        }
        if let Some(counters) = self.world.take_counters(id) {
            state.op_count = counters.op_count;
            state.last_consumed = counters.last_consumed;
        }
        state.recycle_arguments(request.arguments);
        let consumed = state.consume_ops();
        if clear {
            self.schedule.stale = true;
            self.world
                .event(SchedulerEvent::Cleared { caller: id }, &self.vm)?;
            self.states.clear();
            state.drone_id = 0;
            state.is_main = true;
            if state.awaited.take().is_some() {
                state.op_count = self.global_ops;
                state.active.value = Value::None;
            }
            self.states.push(Some(state));
        } else if keep {
            self.states[id] = Some(state);
        }
        Ok(consumed)
    }
}
