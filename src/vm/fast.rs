//! The fast engine: runs one whole simulation, much sooner than the reference
//! interpreter, or gives up.
//!
//! It executes register code (`code`) and folds the scheduler's rounds into
//! the interpreter where only one drone can act (`interp`, `inline_request`).
//! It keeps no stack traces, node positions or accumulators, and it reports
//! no script error: whatever goes wrong, or is too rare to support, is an
//! `Abort`. The caller then repeats the run with the same entropy on the
//! reference interpreter, whose result stands. A run that does finish has
//! exactly the reference's operation counts, clock, power, world, random
//! draws and output.
use super::*;
use crate::ast::builtin;
use crate::fxhash::FxHashMap;
use crate::host::Services;
use crate::numeric::Duration;
use crate::runtime::port::{EffectPolicy, SchedulerWorld};
use crate::runtime::{Execution, Progress};
use crate::surface::{Advance, World};
use crate::value::DroneHandle;
use code::{GlobalName, ProgramCode, Target, Unit};

pub(super) mod code;
mod interp;

/// Why the fast engine gave up. Only for diagnosis: the reference run
/// decides what is reported.
#[derive(Debug)]
pub(crate) struct Abort(#[allow(dead_code)] pub String);
type Fallible<T> = std::result::Result<T, Abort>;
impl From<ValueError> for Abort {
    #[cold]
    fn from(error: ValueError) -> Self {
        Self(error.key.into())
    }
}
impl From<String> for Abort {
    #[cold]
    fn from(error: String) -> Self {
        Self(error)
    }
}
impl From<crate::farm::Error> for Abort {
    #[cold]
    fn from(error: crate::farm::Error) -> Self {
        Self(error.0)
    }
}
#[cold]
fn abort<T>(reason: &str) -> Fallible<T> {
    Err(Abort(reason.into()))
}

/// Drones are tracked in one 64-bit word.
const DRONES: usize = 64;
/// The coroutine yields that end a scheduler step.
const YIELDS: u32 = 1000;
const CALL_DEPTH: u32 = 1100;

/// Lowered programs that later runs on the same thread reuse.
#[derive(Default)]
pub(super) struct Lowered(Vec<(Arc<Program>, Rc<ProgramCode>)>);
impl Lowered {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
    fn get(&mut self, program: &Arc<Program>) -> Rc<ProgramCode> {
        if let Some((_, code)) = self.0.iter().find(|(known, _)| Arc::ptr_eq(known, program)) {
            return Rc::clone(code);
        }
        let code = Rc::new(ProgramCode::new(program));
        self.0.push((Arc::clone(program), Rc::clone(&code)));
        code
    }
}

struct Module {
    program: Arc<Program>,
    code: Rc<ProgramCode>,
    /// Index of its first function.
    first: u32,
    /// Text and bag literals made so far; `Null` is unmade.
    literals: Vec<Value>,
}
/// One script function. `Implementation::Script::node` indexes these.
struct Function_ {
    module: u32,
    node: Id,
    unit: Option<Rc<Unit>>,
}

struct Frame {
    unit: Rc<Unit>,
    pc: u32,
    /// First register.
    base: u32,
    /// The scope names resolve in: the frame's own when nested functions can
    /// keep it, otherwise the function's lexical scope.
    scope: u32,
    globals: StoreId,
    module: u32,
    /// Iterators below this frame's.
    iterators: u32,
    /// Register of the caller that receives the result.
    to: u16,
}

/// Charges and yields still to do before the next instruction, in order.
#[derive(Default)]
struct Pending {
    /// One charge of any size.
    charge: Option<f64>,
    /// Charges of one operation.
    units: u32,
    yields: u32,
    /// Zero-operation charges, which only count at the step target.
    zeros: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    /// The body ended; the next step reports it.
    Finished,
    Waiting(usize),
}
#[derive(Clone, Copy)]
struct Pended {
    code: u16,
    count: u8,
    to: u16,
    first: Value,
    second: Value,
}

struct Drone {
    ops: f64,
    frame: Frame,
    pending: Pending,
    /// Yields of the current step.
    yields: u32,
    /// The next instruction's own leading zero charge is already done.
    skip: bool,
    state: State,
    request: Pended,
    /// Arguments of a request with more than two.
    arguments: Vec<Value>,
    frames: Vec<Frame>,
    registers: Vec<Value>,
    iterators: Vec<ValueIterator>,
    depth: u32,
    id: usize,
    start_ops: f64,
    random: MonoRandom,
    /// Modules this drone has imported.
    modules: Vec<(String, Value)>,
    /// Modules being initialized, innermost last.
    importing: Vec<Value>,
    handle: Option<Value>,
    result: Value,
}
impl Drone {
    /// Performs owed charges and yields. False when they suspend the step.
    fn settle(&mut self, target: f64) -> bool {
        if self.ops > target {
            return false;
        }
        loop {
            let charge = if let Some(charge) = self.pending.charge.take() {
                charge
            } else if self.pending.units > 0 {
                self.pending.units -= 1;
                1.0
            } else {
                break;
            };
            self.ops += charge;
            if self.ops >= target {
                self.yields += 1;
                if self.ops > target || self.yields >= YIELDS {
                    return false;
                }
            }
        }
        while self.pending.yields > 0 {
            self.pending.yields -= 1;
            self.yields += 1;
            if self.yields >= YIELDS {
                return false;
            }
        }
        if self.ops < target {
            self.pending.zeros = 0;
        }
        while self.pending.zeros > 0 {
            self.pending.zeros -= 1;
            self.yields += 1;
            if self.yields >= YIELDS {
                return false;
            }
        }
        true
    }
}

/// How the interpreter left its loop.
enum Exit {
    /// Owed charges need settling first.
    Settle,
    Request,
    Finished,
}
/// What a world request answered. `excluded` operations use no power.
struct Reply {
    value: Value,
    ops: f64,
    excluded: f64,
}

pub(crate) struct Engine {
    pub world: World,
    pub vm: Vm,
    pub host: Services,
    pub global_ops: f64,
    next_time: Duration,
    stopped: bool,
    drones: Vec<Option<Box<Drone>>>,
    /// Counters of running drones; infinite for every other slot.
    ops: [f64; DRONES],
    /// Counters up to which each drone's operations have used power.
    consumed: [f64; DRONES],
    running: u64,
    /// Running, with a request.
    requests: u64,
    /// Running without a request, at or below the target: to be stepped in
    /// this round, and in the next.
    due: u64,
    again: u64,
    /// Counters that differ from their consumed mark.
    unconsumed: u64,
    target: f64,
    /// Operations the world clock is behind by.
    behind: f64,
    /// Every counter is a whole number, so clock steps can be merged.
    integral: bool,
    modules: Vec<Module>,
    loaded: FxHashMap<String, u32>,
    functions: Vec<Function_>,
    /// Builtins that are unlocked and still bound to the originals.
    ready: [bool; ast::BUILTINS.len()],
    unlocked: [bool; ast::BUILTINS.len()],
    rebound: [bool; ast::BUILTINS.len()],
    features: u16,
    generation: u64,
    /// The namespace every module starts with.
    template: StoreId,
    /// Nodes a leaderboard still allows, and the modules counted so far.
    budget: Option<usize>,
    threshold: usize,
    has_jumped: bool,
    policy: EffectPolicy,
}

impl Engine {
    pub fn new(
        mut world: World,
        vm: Vm,
        host: Services,
        entry: &str,
        program: &Arc<Program>,
    ) -> Fallible<Self> {
        match SchedulerWorld::script_random(&mut world, 0)? {
            Some(random) => Self::with_random(world, vm, host, entry, program, random),
            None => abort("external random"),
        }
    }
    /// Takes over an execution that has not advanced.
    pub fn take_over(execution: Execution, host: Services, entry: &str) -> Fallible<Self> {
        let Some((world, mut vm, thread)) = execution.into_unstarted() else {
            return abort("already started");
        };
        let program = vm.parsed(entry)?;
        // Functions refer to this engine's modules, not to the reference's.
        vm.codes.clear();
        Self::with_random(world, vm, host, entry, &program, thread.random)
    }
    /// The finished run as a reference execution.
    pub fn into_execution(self) -> (Execution, Services) {
        let slots = self.drones.len();
        let execution =
            Execution::finished(self.world, self.vm, slots, self.global_ops, self.next_time);
        (execution, self.host)
    }
    fn with_random(
        world: World,
        mut vm: Vm,
        host: Services,
        entry: &str,
        program: &Arc<Program>,
        random: MonoRandom,
    ) -> Fallible<Self> {
        if !world.current_game_rules() || world.external_random() {
            return abort("older game rules");
        }
        vm.current_game_rules = true;
        let template = vm.heap.new_store();
        vm.heap
            .store_set(template, "__name__".into(), Value::Null, false);
        for (index, name) in ast::BUILTINS.iter().enumerate() {
            let value = vm.builtins[index];
            vm.heap.store_set_ref(template, name, value, true);
        }
        let policy = EffectPolicy {
            allow_dig: world.allow_dig(),
            allow_jump: world.allow_jump(),
            has_jumped: false,
        };
        let mut engine = Self {
            next_time: world.now(),
            budget: world.leaderboard_node_limit(),
            generation: world.unlock_generation().wrapping_sub(1),
            world,
            vm,
            host,
            global_ops: 0.0,
            stopped: false,
            drones: vec![],
            ops: [f64::INFINITY; DRONES],
            consumed: [0.0; DRONES],
            running: 0,
            requests: 0,
            due: 0,
            again: 0,
            unconsumed: 0,
            target: 0.0,
            behind: 0.0,
            integral: true,
            modules: vec![],
            loaded: FxHashMap::default(),
            functions: vec![],
            ready: [false; ast::BUILTINS.len()],
            unlocked: [false; ast::BUILTINS.len()],
            rebound: [false; ast::BUILTINS.len()],
            features: 0,
            template,
            threshold: 16384,
            has_jumped: false,
            policy,
        };
        engine.refresh_unlocks();
        let module = engine.insert_module(entry, Arc::clone(program))?;
        let frame = engine.module_frame(module, "__main__")?;
        let drone = Self::drone(0, 0.0, random, frame);
        engine.add_drone(0, drone)?;
        Ok(engine)
    }
    fn script_random(&mut self, drone: usize) -> Fallible<MonoRandom> {
        match SchedulerWorld::script_random(&mut self.world, drone)? {
            Some(random) => Ok(random),
            None => abort("external random"),
        }
    }
    fn drone(id: usize, ops: f64, random: MonoRandom, frame: Frame) -> Drone {
        Drone {
            ops,
            frame,
            pending: Pending::default(),
            yields: 0,
            skip: false,
            state: State::Ready,
            request: Pended {
                code: 0,
                count: 0,
                to: 0,
                first: Value::Null,
                second: Value::Null,
            },
            arguments: vec![],
            frames: vec![],
            registers: vec![],
            iterators: vec![],
            depth: 0,
            id,
            start_ops: ops,
            random,
            modules: vec![],
            importing: vec![],
            handle: None,
            result: Value::None,
        }
    }
    fn add_drone(&mut self, id: usize, drone: Drone) -> Fallible<()> {
        if id >= DRONES {
            return abort("too many drones");
        }
        if id >= self.drones.len() {
            self.drones.resize_with(id + 1, || None);
        }
        if self.drones[id].is_some() {
            return abort("occupied drone slot");
        }
        let bit = 1_u64 << id;
        self.running |= bit;
        self.requests &= !bit;
        self.unconsumed &= !bit;
        self.ops[id] = drone.ops;
        self.consumed[id] = drone.ops;
        self.drones[id] = Some(Box::new(drone));
        self.reconsider(id);
        Ok(())
    }
    /// Recomputes whether a drone can be stepped.
    fn reconsider(&mut self, id: usize) {
        let bit = 1_u64 << id;
        if self.running & !self.requests & bit != 0 && self.ops[id] <= self.target {
            self.due |= bit;
        } else {
            self.due &= !bit;
        }
    }

    // Modules and functions.

    fn insert_module(&mut self, name: &str, program: Arc<Program>) -> Fallible<u32> {
        if let Some(remaining) = self.budget {
            // Each module counts once, when it is first loaded.
            match remaining.checked_sub(program.tree_size) {
                Some(remaining) => self.budget = Some(remaining),
                None => return abort(LEADERBOARD_CODE_TOO_LARGE),
            }
        }
        let code = self.vm.cache.lowered.get(&program);
        let id = self.modules.len() as u32;
        let first = self.functions.len() as u32;
        self.functions
            .extend(code.functions.iter().map(|function| Function_ {
                module: id,
                node: function.node,
                unit: None,
            }));
        self.modules.push(Module {
            program,
            code,
            first,
            literals: vec![],
        });
        self.loaded.insert(name.into(), id);
        Ok(id)
    }
    fn load(&mut self, name: &str) -> Fallible<u32> {
        if let Some(id) = self.loaded.get(name) {
            return Ok(*id);
        }
        let program = self.vm.parsed(name)?;
        self.insert_module(name, program)
    }
    #[inline]
    fn function_unit(&mut self, index: usize) -> Fallible<Rc<Unit>> {
        if let Some(Function_ {
            unit: Some(unit), ..
        }) = self.functions.get(index)
        {
            return Ok(Rc::clone(unit));
        }
        self.make_unit(index)
    }
    #[cold]
    fn make_unit(&mut self, index: usize) -> Fallible<Rc<Unit>> {
        let Some(function) = self.functions.get(index) else {
            return abort("unknown function");
        };
        let unit = self.lowered(function.module, Some(function.node))?;
        self.functions[index].unit = Some(Rc::clone(&unit));
        Ok(unit)
    }
    fn lowered(&mut self, module: u32, node: Option<Id>) -> Fallible<Rc<Unit>> {
        let module = &self.modules[module as usize];
        module
            .code
            .unit(
                &module.program,
                node,
                self.features,
                &mut self.vm.heap,
                &self.host,
            )
            .ok_or_else(|| Abort("unknown function".into()))
    }
    /// The frame that initializes a module in new globals.
    fn module_frame(&mut self, module: u32, name: &str) -> Fallible<Frame> {
        let unit = self.lowered(module, None)?;
        let globals = self.vm.heap.new_store_like(self.template);
        let name = self.vm.heap.string(name);
        self.vm.heap.store_set_ref(globals, "__name__", name, false);
        let scope = self.vm.new_scope(globals, None, None, None);
        Ok(Frame {
            unit,
            pc: 0,
            base: 0,
            scope,
            globals,
            module,
            iterators: 0,
            to: 0,
        })
    }
    /// Reads which builtins and features are unlocked. Nothing is ever
    /// locked again.
    fn refresh_unlocks(&mut self) {
        if self.generation == self.world.unlock_generation() {
            return;
        }
        self.generation = self.world.unlock_generation();
        for (index, name) in ast::BUILTINS.iter().enumerate() {
            self.unlocked[index] = self.unlocked[index] || self.world.assert_unlocked(name).is_ok();
            self.ready[index] = self.unlocked[index] && !self.rebound[index];
        }
        let before = self.features;
        for (index, name) in compile::DEPENDENCIES.iter().enumerate().skip(1) {
            if self.world.assert_unlocked(name).is_ok() {
                self.features |= 1 << index;
            }
        }
        if self.features != before {
            // Code lowered with unlock tests may no longer need them.
            for function in &mut self.functions {
                if function.unit.as_ref().is_some_and(|unit| unit.checked) {
                    function.unit = None;
                }
            }
        }
    }
    fn rebind(&mut self, code: usize) {
        self.rebound[code] = true;
        self.ready[code] = false;
    }

    // Clock and power.

    /// Moves the world clock by script operations.
    #[inline(always)]
    fn pass(&mut self, ops: f64) {
        if self.integral {
            // Whole operations take whole nanoseconds, so steps add up.
            self.behind += ops;
        } else {
            self.world.add_operations(ops);
        }
    }
    #[inline]
    fn sync_clock(&mut self) {
        if self.behind != 0.0 {
            self.world.add_operations(self.behind);
            self.behind = 0.0;
        }
    }
    /// Counts one round's operations. Rounds stay separate: the sum rounds.
    #[inline(always)]
    fn use_power(&mut self, ops: f64) {
        self.world.consume_power_operations(ops);
    }
    fn minimum(&self) -> f64 {
        let used = self.drones.len().next_multiple_of(8).min(DRONES);
        let mut lanes = [f64::INFINITY; 8];
        for chunk in self.ops[..used].as_chunks::<8>().0 {
            for (lane, &value) in lanes.iter_mut().zip(chunk) {
                *lane = if value < *lane { value } else { *lane };
            }
        }
        let mut minimum = lanes[0];
        for &lane in &lanes[1..] {
            minimum = if lane < minimum { lane } else { minimum };
        }
        minimum
    }
    /// The operations every drone has done since its last consumption, in
    /// drone order.
    fn consume_all(&mut self) -> f64 {
        let mut total = 0.0;
        let mut bits = std::mem::take(&mut self.unconsumed);
        while bits != 0 {
            let id = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let ops = match &self.drones[id] {
                Some(drone) => drone.ops,
                None => continue,
            };
            total += ops - self.consumed[id];
            self.consumed[id] = ops;
        }
        total
    }
    /// Settles a round whose requests ran at `at`; `next` is the smallest
    /// running counter now.
    #[inline(always)]
    fn finish_round(&mut self, at: f64, next: f64, consumed: f64) {
        self.use_power(consumed);
        if next > self.target || !self.integral {
            self.sync_clock();
            self.next_time = self.world.clock.now + self.world.op_duration * (next - at);
            self.pass(next.min(self.target) - at);
        } else {
            self.pass(next - at);
        }
        self.global_ops = next;
    }

    // Scheduling.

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
                    self.execute(budget)?;
                    if self.vm.heap.sharing_violated() {
                        return Ok((Progress::Execution, events));
                    }
                    if self.stopped {
                        return Ok((Progress::Finished, events));
                    }
                    if self.vm.heap.allocations_since_collection() > self.threshold {
                        self.collect()?;
                    }
                }
            }
        }
    }
    /// One original Execute: rounds up to about 199 operations ahead.
    fn execute(&mut self, budget: Duration) -> Fallible<()> {
        self.target =
            (self.global_ops + 199.0_f64.min(budget.ratio(self.world.op_duration))).floor();
        let target = self.target;
        self.due = 0;
        self.again = 0;
        self.refresh_unlocks();
        let mut bits = self.running & !self.requests;
        while bits != 0 {
            let id = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if self.ops[id] <= target {
                self.due |= 1 << id;
            }
        }
        loop {
            let mut settled = false;
            while self.due != 0 {
                let id = self.due.trailing_zeros() as usize;
                self.due &= self.due - 1;
                settled = self.step(id, self.due == 0)?;
            }
            if !settled {
                let minimum = if self.running == 0 {
                    target
                } else {
                    self.minimum()
                };
                let at = target.min(minimum);
                let elapsed = at - self.global_ops;
                self.pass(elapsed);
                self.global_ops = minimum;
                let mut consumed = self.consume_all();
                if minimum <= target {
                    let mut from = 0;
                    while from < DRONES {
                        let bits = self.requests & (!0 << from);
                        if bits == 0 {
                            break;
                        }
                        let id = bits.trailing_zeros() as usize;
                        from = id + 1;
                        if self.ops[id] <= minimum {
                            consumed += self.effect(id)?;
                            if self.stopped {
                                break;
                            }
                        }
                    }
                }
                if self.stopped {
                    self.use_power(consumed);
                    if self.integral {
                        // What the previous round scheduled.
                        self.sync_clock();
                        self.next_time = self.world.clock.now - self.world.op_duration * elapsed;
                    }
                    break;
                }
                let next = if self.running == 0 {
                    target
                } else {
                    self.minimum()
                };
                self.finish_round(at, next, consumed);
                self.due |= std::mem::take(&mut self.again);
            }
            if self.global_ops > target || self.running == 0 {
                break;
            }
        }
        self.sync_clock();
        Ok(())
    }
    /// Steps one drone to its next suspension. With every other drone
    /// stepped already (`last`), requests that no other drone can precede
    /// run on the spot, as rounds of their own. True when that also settled
    /// the last round.
    fn step(&mut self, id: usize, last: bool) -> Fallible<bool> {
        let bit = 1_u64 << id;
        let target = self.target;
        let mut drone = self.drones[id].take().expect("due drone");
        if drone.state == State::Finished {
            drone.request.code = builtin::TERMINATED;
            drone.request.count = 0;
            self.requests |= bit;
            self.drones[id] = Some(drone);
            return Ok(false);
        }
        // A drone that must be stepped again takes part in the next round.
        let others = if last && self.again == 0 {
            self.ops[id] = f64::INFINITY;
            self.minimum()
        } else {
            f64::NEG_INFINITY
        };
        drone.yields = 0;
        let mut settled = false;
        loop {
            if !drone.settle(target) {
                break;
            }
            let exit = if drone.ops < target {
                self.interpret::<false>(&mut drone, others)?
            } else {
                self.interpret::<true>(&mut drone, others)?
            };
            match exit {
                Exit::Settle => {
                    // An inline request that passed the target ended the step.
                    if drone.ops > target {
                        settled = true;
                        break;
                    }
                }
                Exit::Request => {
                    self.requests |= bit;
                    break;
                }
                Exit::Finished => {
                    drone.state = State::Finished;
                    break;
                }
            }
        }
        let drone_ops = drone.ops;
        self.ops[id] = drone_ops;
        if drone_ops != self.consumed[id] {
            self.unconsumed |= bit;
        }
        self.drones[id] = Some(drone);
        if self.requests & bit == 0 && drone_ops <= target {
            self.again |= bit;
        }
        Ok(settled)
    }

    /// Runs a request on the spot, at `at`, as its own round: the original
    /// round's clock, power and counter updates around it.
    #[inline(always)]
    fn inline_request(
        &mut self,
        drone: &mut Drone,
        others: f64,
        at: f64,
        code: u16,
        arguments: &[Value],
    ) -> Fallible<Value> {
        let id = drone.id;
        self.pass(at - self.global_ops);
        self.global_ops = at;
        let mut consumed = if self.unconsumed == 0 {
            at - self.consumed[id]
        } else {
            self.consume_with(id, at)
        };
        let reply = self.perform(id, code, arguments)?;
        let after = at + reply.ops;
        consumed += after - (at + reply.excluded);
        self.consumed[id] = after;
        drone.ops = after;
        let next = if after < others { after } else { others };
        self.finish_round(at, next, consumed);
        Ok(reply.value)
    }
    #[cold]
    fn consume_with(&mut self, id: usize, ops: f64) -> f64 {
        let mut total = 0.0;
        let mut bits = std::mem::take(&mut self.unconsumed) | 1 << id;
        while bits != 0 {
            let other = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let now = if other == id {
                ops
            } else {
                match &self.drones[other] {
                    Some(drone) => drone.ops,
                    None => continue,
                }
            };
            total += now - self.consumed[other];
            self.consumed[other] = now;
        }
        total
    }

    // Requests.

    /// Whether a request only reads or changes the world and its own drone,
    /// so that it may run inside the drone's step.
    #[inline(always)]
    fn is_plain(code: u16) -> bool {
        !matches!(
            code,
            builtin::PRINT
                | builtin::CLEAR
                | builtin::UNLOCK
                | builtin::LEADERBOARD_RUN
                | builtin::SIMULATE
                | builtin::SET_EXECUTION_SPEED
                | builtin::SET_WORLD_SIZE
                | builtin::SPAWN_DRONE
                | builtin::NUM_DRONES
                | builtin::MAX_DRONES
                | builtin::WAIT_FOR
                | builtin::HAS_FINISHED
                | builtin::JUMP
        )
    }
    /// Applies a request to the world.
    fn perform(&mut self, id: usize, code: u16, arguments: &[Value]) -> Fallible<Reply> {
        let operation = self.world.operation_ops;
        let read = |value| {
            Ok(Reply {
                value,
                ops: operation,
                excluded: 0.0,
            })
        };
        match (code, arguments) {
            (builtin::NUM_ITEMS, &[Value::Resource { category: 0, index }]) => {
                if let Some(&amount) = self.world.stock.items.get(index as usize) {
                    return read(Value::Number(amount));
                }
            }
            (builtin::GET_POS_X, []) => {
                if let Some(Some(drone)) = self.world.drones.get(id) {
                    return read(Value::Number(f64::from(drone.position.x)));
                }
            }
            (builtin::GET_POS_Y, []) => {
                if let Some(Some(drone)) = self.world.drones.get(id) {
                    return read(Value::Number(f64::from(drone.position.y)));
                }
            }
            (builtin::GET_WORLD_SIZE, []) => {
                return read(Value::Number(f64::from(self.world.size.height)));
            }
            (builtin::GET_TIME, []) => {
                self.sync_clock();
                return Ok(Reply {
                    value: Value::Number(self.world.clock.now.seconds()),
                    ops: 0.0,
                    excluded: 0.0,
                });
            }
            _ => {}
        }
        self.sync_clock();
        self.perform_any(id, code, arguments)
    }
    fn perform_any(&mut self, id: usize, code: u16, arguments: &[Value]) -> Fallible<Reply> {
        let mut arguments = arguments.to_vec();
        self.vm.validate_request(code, &mut arguments, &self.host)?;
        let world = &mut self.world;
        let outcome = match code {
            builtin::TAP => {
                return Ok(Reply {
                    value: Value::None,
                    ops: (0.1 / world.op_duration.seconds()).floor(),
                    excluded: 0.0,
                });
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
                let action = world.mining_request(
                    code,
                    &arguments,
                    EffectPolicy {
                        has_jumped: self.has_jumped,
                        ..self.policy
                    },
                )?;
                World::mining_action(world, id, action)?
            }
            _ => {
                let action = world.action_request(code, &arguments)?;
                World::action(world, id, action)?
            }
        };
        if code == builtin::JUMP {
            self.has_jumped = true;
        }
        let value = world.world_value(&mut self.vm.heap, outcome.value)?;
        let ops = outcome.operations;
        if self.integral && ops.trunc() != ops {
            self.sync_clock();
            self.integral = false;
        }
        if self.world.clock.paused {
            return abort("paused");
        }
        Ok(Reply {
            value,
            ops,
            excluded: if outcome.charges_power { 0.0 } else { ops },
        })
    }
    /// Runs the outstanding request of a drone and returns the operations
    /// it used power for.
    fn effect(&mut self, id: usize) -> Fallible<f64> {
        let bit = 1_u64 << id;
        self.requests &= !bit;
        let mut drone = self.drones[id].take().expect("requesting drone");
        let request = drone.request;
        let pair = [request.first, request.second];
        let mut arguments = std::mem::take(&mut drone.arguments);
        if request.count <= 2 {
            arguments.clear();
            arguments.extend_from_slice(&pair[..request.count as usize]);
        }
        let mut slot = id;
        let reply = match request.code {
            builtin::TERMINATED => {
                self.sync_clock();
                self.terminate(id, drone)?;
                return Ok(0.0);
            }
            builtin::SPAWN_DRONE => {
                self.sync_clock();
                self.spawn(id, &arguments)?
            }
            builtin::WAIT_FOR | builtin::HAS_FINISHED => {
                let [handle] = arguments[..] else {
                    return abort("error_wrong_number_args");
                };
                let Some(Object::Drone(handle)) = self.vm.heap.get(handle) else {
                    return abort("error_wrong_args");
                };
                let (awaited, result) = (handle.id as usize, handle.return_value);
                let value = if request.code == builtin::HAS_FINISHED {
                    Value::Bool(result.is_some())
                } else if let Some(result) = result {
                    self.vm.copy_values(&[result])?[0]
                } else {
                    drone.state = State::Waiting(awaited);
                    self.running &= !bit;
                    Value::None
                };
                Reply {
                    value,
                    ops: self.world.operation_ops,
                    excluded: 0.0,
                }
            }
            builtin::NUM_DRONES | builtin::MAX_DRONES => {
                if !arguments.is_empty() {
                    return abort("error_expected_no_args");
                }
                let number = if request.code == builtin::NUM_DRONES {
                    1 + self.drones.iter().flatten().count()
                } else {
                    self.world.max_drones()
                };
                Reply {
                    value: Value::Number(number as f64),
                    ops: self.world.operation_ops,
                    excluded: 0.0,
                }
            }
            builtin::PRINT => {
                let text = self.vm.joined(&arguments, &self.host)?;
                self.host.output(&text)?;
                let ops = (1.0 / self.world.op_duration.seconds()).floor();
                Reply {
                    value: Value::None,
                    ops,
                    excluded: ops,
                }
            }
            builtin::SIMULATE | builtin::LEADERBOARD_RUN => return abort("nested simulation"),
            code => self.perform(id, code, &arguments)?,
        };
        match request.code {
            builtin::SET_EXECUTION_SPEED => self.reschedule_digging(),
            builtin::UNLOCK => self.refresh_unlocks(),
            builtin::CLEAR => {
                // Only the caller is left, as the main drone.
                self.drones.clear();
                self.drones.push(None);
                self.consumed[0] = self.consumed[id];
                self.ops = [f64::INFINITY; DRONES];
                self.running = 1;
                self.requests = 0;
                self.due = 0;
                self.again = 0;
                self.unconsumed = 0;
                drone.id = 0;
                slot = 0;
            }
            _ => {}
        }
        let window = drone.frame.base as usize;
        drone.registers[window + request.to as usize] = reply.value;
        arguments.clear();
        drone.arguments = arguments;
        drone.ops += reply.ops;
        let used = drone.ops - (self.consumed[slot] + reply.excluded);
        self.consumed[slot] = drone.ops;
        if self.running & (1 << slot) != 0 {
            self.ops[slot] = drone.ops;
        } else {
            self.ops[slot] = f64::INFINITY;
        }
        self.drones[slot] = Some(drone);
        self.reconsider(slot);
        Ok(used)
    }
    /// A speed change moves the end of every other drone's running dig.
    fn reschedule_digging(&mut self) {
        for id in 0..self.drones.len() {
            let Some(remaining) = self.world.digging_remaining(id) else {
                continue;
            };
            if let Some(other) = self.drones[id].as_mut()
                && remaining.0 > 0
            {
                let rescheduled = self.global_ops + remaining.ratio(self.world.op_duration);
                self.consumed[id] += rescheduled - other.ops;
                other.ops = rescheduled;
                self.integral = false;
                if self.running & (1 << id) != 0 {
                    self.ops[id] = rescheduled;
                }
                if self.consumed[id] != rescheduled {
                    self.unconsumed |= 1 << id;
                }
                self.reconsider(id);
            }
        }
    }
    fn terminate(&mut self, id: usize, drone: Box<Drone>) -> Fallible<()> {
        let bit = 1_u64 << id;
        self.running &= !bit;
        self.due &= !bit;
        self.unconsumed &= !bit;
        self.ops[id] = f64::INFINITY;
        let value = drone.result;
        for other in 0..self.drones.len() {
            if self.drones[other]
                .as_ref()
                .is_some_and(|waiter| waiter.state == State::Waiting(id))
            {
                let copied = self.vm.copy_values(&[value])?[0];
                let waiter = self.drones[other].as_mut().expect("waiting drone");
                waiter.state = State::Ready;
                waiter.ops = self.global_ops;
                let window = waiter.frame.base as usize;
                waiter.registers[window + waiter.request.to as usize] = copied;
                self.running |= 1 << other;
                self.ops[other] = self.global_ops;
                if self.consumed[other] != self.global_ops {
                    self.unconsumed |= 1 << other;
                }
                self.reconsider(other);
            }
        }
        if let Some(handle) = drone.handle {
            let Some(Object::Drone(handle)) = self.vm.heap.get_mut(handle) else {
                return abort("invalid drone handle");
            };
            handle.return_value = Some(value);
        }
        if self.drones.iter().all(Option::is_none) {
            self.stopped = true;
            SchedulerWorld::finish_execution(&mut self.world)?;
        } else {
            SchedulerWorld::remove_drone(&mut self.world, id)?;
        }
        Ok(())
    }
    fn spawn(&mut self, parent: usize, arguments: &[Value]) -> Fallible<Reply> {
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
            return Ok(Reply {
                value: Value::None,
                ops: self.world.operation_ops,
                excluded: 0.0,
            });
        }
        let copied = self.vm.copy_values(arguments)?;
        let slot = World::add_drone(&mut self.world, parent)?;
        let generation = self.world.drone_generation;
        if slot == parent {
            return abort("occupied drone slot");
        }
        let random = self.script_random(slot)?;
        let start = self.global_ops + self.world.action_ops;
        let Some(Object::Function(target)) = self.vm.heap.get(copied[0]) else {
            return abort("error_wrong_args");
        };
        let Some(lexical) = target.lexical_scope else {
            return abort("function without a scope");
        };
        let unit = self.function_unit(index)?;
        let mut registers = vec![Value::Null; unit.size as usize + 64];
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
        child.pending.yields = yields;
        let value = self.vm.heap.alloc(Object::Drone(DroneHandle {
            id: slot as i32,
            generation,
            return_value: None,
        }));
        child.handle = Some(value);
        self.add_drone(slot, child)?;
        #[cfg(feature = "ordinary-farm")]
        SchedulerWorld::confirmed_spawn(&mut self.world);
        Ok(Reply {
            value,
            ops: self.world.action_ops,
            excluded: 0.0,
        })
    }
    /// Prepares a function's registers after its first `count` arguments and
    /// returns the scope and globals its names resolve in.
    #[inline]
    fn enter(
        &mut self,
        unit: &Unit,
        lexical: u32,
        registers: &mut [Value],
        count: usize,
    ) -> Fallible<(u32, StoreId)> {
        let parameters = unit.parameters as usize;
        if count != parameters {
            let defaults = &unit.defaults;
            if count > parameters || parameters - count > defaults.len() {
                return abort("error_wrong_number_args");
            }
            for position in count..parameters {
                match defaults[position + defaults.len() - parameters] {
                    Some(value) => registers[position] = value,
                    None => return abort("computed default"),
                }
            }
        }
        for &register in &unit.cleared {
            registers[register as usize] = Value::Unassigned;
        }
        let scope = if unit.captures {
            self.vm.heap.count_allocation();
            let scope = self.vm.new_scope(NO_STORE, Some(lexical), None, None);
            let mut locals = vec![
                Local {
                    value: Value::Unassigned,
                    is_static: false,
                };
                unit.slots as usize
            ];
            for (&slot, &value) in unit.parameter_slots.iter().zip(registers.iter()) {
                locals[slot as usize].value = value;
            }
            self.vm.scopes[scope as usize].locals = locals;
            scope
        } else {
            lexical
        };
        let module = self.vm.hop(scope, unit.hops);
        Ok((scope, self.vm.scopes[module as usize].fields))
    }

    // Imports.

    /// Continues an import statement. Some is a module that must be
    /// initialized before the statement runs again.
    fn import(
        &mut self,
        drone: &mut Drone,
        window: &mut [Value],
        site: usize,
        index: usize,
    ) -> Fallible<Option<Frame>> {
        let unit = Rc::clone(&drone.frame.unit);
        let site = &unit.imports[site];
        let program = Arc::clone(&self.modules[drone.frame.module as usize].program);
        let Form::Import {
            modules,
            unpack,
            unpack_all,
            variables,
            is_static,
        } = &program.nodes[site.node as usize].form
        else {
            return abort("not an import");
        };
        loop {
            let position = match window[index] {
                Value::Number(position) => position as usize,
                _ => return abort("import position"),
            };
            let Some(name) = modules.get(position) else {
                return Ok(None);
            };
            window[index] = Value::Number((position + 1) as f64);
            if name == "builtins" || name == "__builtins__" {
                continue;
            }
            let known = drone.modules.iter().find(|(known, _)| known == name);
            let Some(&(_, module)) = known else {
                window[index] = Value::Number(position as f64);
                if drone.importing.len() > 200 {
                    return abort("deep import");
                }
                let code = self.load(name)?;
                let frame = self.module_frame(code, name)?;
                let value = self.vm.heap.module(value::Module {
                    name: name.clone(),
                    fields: frame.globals,
                    fully_initialized: false,
                });
                drone.modules.push((name.clone(), value));
                drone.importing.push(value);
                return Ok(Some(frame));
            };
            if !unpack {
                let target = *site
                    .targets
                    .get(position)
                    .ok_or_else(|| Abort("import target".into()))?;
                self.bind_import(drone, window, target, name, module, *is_static)?;
            } else if *unpack_all {
                if !unit.root {
                    return abort("star import in a function");
                }
                self.import_all(drone, module)?;
            } else {
                for (name, target) in variables.iter().zip(&site.targets) {
                    let (value, is_static) = self.vm.heap.namespace_lookup(module, name)?;
                    self.bind_import(drone, window, *target, name, value, is_static)?;
                }
            }
        }
    }
    fn import_all(&mut self, drone: &Drone, module: Value) -> Fallible<()> {
        let Some(Object::Module(source)) = self.vm.heap.get(module) else {
            return abort("not a module");
        };
        let source = source.fields;
        let globals = drone.frame.globals;
        let version = self.vm.heap.store(source).version;
        let fields = self.vm.heap.store(source).fields.clone();
        for binding in fields {
            if self.vm.heap.store(source).version != version {
                break;
            }
            let name = self.vm.heap.symbol_name(binding.symbol);
            if name.starts_with('_') {
                continue;
            }
            if let Some(code) = ast::BUILTINS.iter().position(|builtin| *builtin == name) {
                // A copied original only loses its static flag, which only
                // matters to calls that would otherwise be free.
                let original = binding.value == self.vm.builtins[code];
                if !original
                    || matches!(
                        code as u16,
                        builtin::GET_TIME | builtin::GET_TICK_COUNT | builtin::QUICK_PRINT
                    )
                {
                    self.rebind(code);
                }
            }
            let known = self.vm.heap.store_get_symbol(globals, binding.symbol);
            let is_static =
                binding.is_static && !known.is_some_and(|(old, _)| old != Value::Unassigned);
            self.vm
                .heap
                .store_set_symbol(globals, binding.symbol, binding.value, is_static);
        }
        Ok(())
    }
    fn bind_import(
        &mut self,
        drone: &Drone,
        window: &mut [Value],
        target: Target,
        name: &str,
        value: Value,
        is_static: bool,
    ) -> Fallible<()> {
        match target {
            Target::Global => {
                let globals = drone.frame.globals;
                let known = self.vm.heap.store_get(globals, name);
                let is_static =
                    is_static && !known.is_some_and(|(old, _)| old != Value::Unassigned);
                self.vm.heap.store_set_ref(globals, name, value, is_static);
            }
            Target::Register(register, flag) => {
                let assigned = window[register as usize] != Value::Unassigned;
                window[register as usize] = value;
                window[flag as usize] = Value::Bool(is_static && !assigned);
            }
            Target::Scope(slot) => {
                let scope = &mut self.vm.scopes[drone.frame.scope as usize];
                let local = &mut scope.locals[slot as usize];
                let is_static = is_static && local.value == Value::Unassigned;
                *local = Local { value, is_static };
            }
            Target::Missing => return abort("import into an undeclared name"),
        }
        Ok(())
    }
    /// A text or bag literal, made on first use.
    #[cold]
    fn literal(&mut self, module: u32, slot: usize, node: usize) -> Fallible<Value> {
        let module = &mut self.modules[module as usize];
        if module.literals.len() <= slot {
            module.literals.resize(slot + 1, Value::Null);
        }
        let Form::Literal(literal) = &module.program.nodes[node].form else {
            return abort("not a literal");
        };
        let value = match literal {
            Literal::Text(units) => self.vm.heap.text(units.clone()),
            Literal::Bag(name) => self.host.constant_bag(name, &mut self.vm.heap)?,
            _ => return abort("plain literal"),
        };
        module.literals[slot] = value;
        Ok(value)
    }

    // Memory.

    fn collect(&mut self) -> Fallible<()> {
        let mut values = vec![];
        let mut scopes = vec![];
        let mut stores = vec![self.template];
        for module in &self.modules {
            values.extend_from_slice(&module.literals);
        }
        for drone in self.drones.iter().flatten() {
            // Registers past the live ones can hold freed handles.
            values.extend(
                drone
                    .registers
                    .iter()
                    .filter(|value| self.vm.heap.is_live_value(**value)),
            );
            values.extend(drone.iterators.iter().map(ValueIterator::source));
            values.extend(drone.modules.iter().map(|(_, module)| *module));
            values.extend(&drone.importing);
            values.extend(&drone.arguments);
            values.extend(drone.handle);
            values.push(drone.result);
            if self.requests & (1 << drone.id) != 0 {
                values.extend([drone.request.first, drone.request.second]);
            }
            for frame in drone.frames.iter().chain([&drone.frame]) {
                scopes.push(frame.scope);
                stores.push(frame.globals);
            }
        }
        values.retain(|value| self.vm.heap.is_live_value(*value));
        let collection = self.vm.collect_roots(values, scopes, stores, vec![])?;
        self.threshold = 16384.max(4 * (collection.objects_live + collection.stores_live));
        Ok(())
    }
}

/// The binding of a module-level name.
#[inline(always)]
fn global<'a>(heap: &'a Heap, globals: StoreId, name: &GlobalName) -> Fallible<&'a value::Binding> {
    match heap.field(globals, name.symbol, &name.hint) {
        Some(binding) if binding.value != Value::Unassigned => Ok(binding),
        _ => undefined(&name.text),
    }
}
#[cold]
fn undefined<T>(name: &str) -> Fallible<T> {
    Err(Abort(format!("undefined name {name}")))
}

impl Vm {
    /// The validated program of a workspace module.
    fn parsed(&mut self, name: &str) -> Result<Arc<Program>> {
        if let Some(program) = self.cache.programs.get(name) {
            return program.clone();
        }
        let source = self
            .sources
            .get(name)
            .ok_or_else(|| ValueError::new("error_module_not_found"))?;
        let program = parse::parse(source, &self.environment)
            .and_then(|program| {
                parse::validate(&program)?;
                Ok(Arc::new(program))
            })
            .map_err(|error| ValueError {
                key: "error_syntax_error_in_import",
                start: error.start,
                end: error.end,
            });
        self.cache.programs.insert(name.into(), program.clone());
        program
    }
}
