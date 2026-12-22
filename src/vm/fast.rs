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
//! draws and output. A drone that only waits for something is put away, and
//! what it does meanwhile is only counted (`wait`).
use super::memory::{Estate, Uses};
use super::*;
use crate::ast::builtin;
use crate::fxhash::FxHashMap;
use crate::host::Services;
use crate::numeric::Duration;
use crate::run::Patience;
use crate::runtime::port::{EffectPolicy, SchedulerWorld};
use crate::runtime::{Execution, Progress};
use crate::surface::{Advance, World};
use code::{GlobalName, ProgramCode, Target, Unit};
use rounds::{DRONES, Key, Keys, NONE, Round, Rounds, START, UNKNOWN};
use std::cell::Cell;
use wait::{Trail, Wait, Waiting};

pub(super) mod code;
mod fuse;
mod interp;
mod rounds;
mod schedule;
mod wait;

/// Why the fast engine gave up. Only for diagnosis: another run decides what
/// is reported.
#[derive(Debug)]
pub(crate) enum Abort {
    /// The run needs an engine that takes no more freedom than this.
    Overtaken(Freedom),
    /// The caller lost its patience.
    Abandoned,
    Reason(#[allow(dead_code)] String),
}
/// How far drones may run ahead of requests of others that come first, by
/// reading what those hardly ever change: the clock, their own position and
/// the size of the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Lead {
    None,
    /// Only while there is Power: the first to arrive sets the speed.
    Powered,
    Full,
}
/// What the fast engine may do out of order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Freedom {
    pub lead: Lead,
    /// Whether drones that only wait are put away.
    pub wait: bool,
}
impl Freedom {
    pub const FULL: Self = Self {
        lead: Lead::Full,
        wait: true,
    };
    pub fn and(self, other: Self) -> Self {
        Self {
            lead: self.lead.min(other.lead),
            wait: self.wait && other.wait,
        }
    }
}
type Fallible<T> = std::result::Result<T, Abort>;
impl From<ValueError> for Abort {
    #[cold]
    fn from(error: ValueError) -> Self {
        Self::Reason(error.key.into())
    }
}
impl From<String> for Abort {
    #[cold]
    fn from(error: String) -> Self {
        Self::Reason(error)
    }
}
impl From<crate::farm::Error> for Abort {
    #[cold]
    fn from(error: crate::farm::Error) -> Self {
        Self::Reason(error.0)
    }
}
#[cold]
fn abort<T>(reason: &str) -> Fallible<T> {
    Err(Abort::Reason(reason.into()))
}

/// The coroutine yields that end a scheduler step.
const YIELDS: u32 = 1000;
const CALL_DEPTH: u32 = 1100;
/// Garbage of 16 MB is worth a collection, even if it is only a few objects.
const MANY_WORDS: usize = 2 << 20;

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
    charge: Option<i64>,
    /// Charges of one operation.
    units: u32,
    yields: u32,
    /// Zero-operation charges, which only count at the step target.
    zeros: u32,
}

/// A request the scheduler carries out itself.
#[derive(Clone, Copy)]
struct Request {
    code: u16,
    /// Register that receives the answer.
    to: u16,
}

/// The numbers behind a drone's `random()`, worked out when it first asks.
enum Random {
    Seed(i32),
    Known(Box<MonoRandom>),
}
impl Random {
    fn next_double(&mut self) -> f64 {
        if let Self::Seed(seed) = self {
            *self = Self::Known(Box::new(MonoRandom::new(*seed)));
        }
        match self {
            Self::Known(random) => random.next_double(),
            Self::Seed(_) => unreachable!(),
        }
    }
}

struct Drone {
    ops: i64,
    /// Operations already counted as steps or requests.
    mark: i64,
    /// The round this step follows, in the current window.
    event: Round,
    id: usize,
    /// Tells whose version of a shared object this drone sees.
    space: u32,
    frame: Frame,
    registers: Vec<Value>,
    pending: Pending,
    /// Yields of the current step.
    yields: u32,
    /// The next instruction's own leading zero charge is already done.
    skip: bool,
    /// The next request's own charge is already done.
    paid: bool,
    request: Request,
    frames: Vec<Frame>,
    iterators: Vec<ValueIterator>,
    depth: u32,
    start_ops: i64,
    random: Random,
    /// The drone whose end this one waits for.
    waiting: Option<usize>,
    /// Arguments of `request`.
    arguments: Vec<Value>,
    /// Modules this drone has imported.
    modules: Vec<(String, Value)>,
    /// Modules being initialized, innermost last.
    importing: Vec<Value>,
    handle: Option<Value>,
    result: Value,
    trail: Trail,
    wait: Wait,
    /// Requests of the iteration it waited in still to be repeated.
    replay: u32,
    estate: Option<Estate>,
    /// Whether there may be estates that only this one can use.
    spawned: bool,
}
impl Drone {
    /// Takes the memory of one that ended.
    fn recycle(&mut self, spare: &mut Self) {
        self.frames = std::mem::take(&mut spare.frames);
        self.frames.clear();
        self.iterators = std::mem::take(&mut spare.iterators);
        self.iterators.clear();
        self.arguments = std::mem::take(&mut spare.arguments);
        self.arguments.clear();
        self.wait = std::mem::take(&mut spare.wait).cleared();
    }
    /// Performs owed charges and yields. False when they end the step.
    fn settle(&mut self, target: i64) -> bool {
        if self.ops > target {
            return false;
        }
        loop {
            let charge = if let Some(charge) = self.pending.charge.take() {
                charge
            } else if self.pending.units > 0 {
                self.pending.units -= 1;
                1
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

pub(crate) struct Engine {
    pub world: World,
    pub vm: Vm,
    pub host: Services,
    pub patience: Option<Arc<Patience>>,
    /// How often a loop that takes no time may have come by.
    stalls: u32,
    global_ops: i64,
    next_time: Duration,
    stopped: bool,
    drones: Vec<Option<Box<Drone>>>,
    /// Counters of running drones after their last step; infinity for every
    /// other slot. Floating point because processors find its minimum fast.
    ops: [f64; DRONES],
    running: u32,
    /// Drones to run up to their next request before any request is served.
    due: u32,
    /// Drones that ended a step at or below the target without a request.
    again: u32,
    /// Drones that have yet to begin this window.
    fresh: u32,
    keys: Keys,
    rounds: Rounds,
    /// Counters at which the window begins and ends.
    start: i64,
    target: i64,
    /// The clock at an operation counter, and the length of an operation.
    anchor: (Duration, i64),
    duration: Duration,
    power_resets: u32,
    freedom: Freedom,
    waiting: Waiting,
    /// Whether drones may run ahead in this window.
    ahead: bool,
    /// The furthest such read of this window, and all that cost something.
    furthest: Key,
    reads: Vec<Key>,
    /// Where in the window each line of output belongs, and how many lines
    /// came before the window.
    prints: Vec<i32>,
    printed: usize,
    /// What drones that ended left.
    estates: Vec<Estate>,
    /// Drones that ended, for the room they took.
    #[expect(clippy::vec_box, reason = "the boxes are used again")]
    spares: Vec<Box<Drone>>,
    modules: Vec<Module>,
    loaded: FxHashMap<String, u32>,
    functions: Vec<Function_>,
    /// What the code of the first `used` modules reads.
    uses: Uses,
    used: usize,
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
    /// The same for the words of what is allocated.
    words: usize,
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
        freedom: Freedom,
    ) -> Fallible<Self> {
        let random = Random::Seed(world.script_seed()?);
        let engine = Self::with_random(world, vm, host, entry, program, random)?;
        Ok(Self { freedom, ..engine })
    }
    /// Takes over an execution that has not advanced.
    pub fn take_over(
        execution: Execution,
        host: Services,
        entry: &str,
        freedom: Freedom,
    ) -> Fallible<Self> {
        let Some((world, mut vm, thread)) = execution.into_unstarted() else {
            return abort("already started");
        };
        let program = match vm.codes.iter().find(|code| &*code.name == entry) {
            Some(code) => Arc::clone(&code.program),
            None => vm.parsed(entry)?,
        };
        // Functions refer to this engine's modules, not to the reference's.
        vm.codes.clear();
        let random = Random::Known(Box::new(thread.random));
        let engine = Self::with_random(world, vm, host, entry, &program, random)?;
        Ok(Self { freedom, ..engine })
    }
    pub fn global_ops(&self) -> f64 {
        self.global_ops as f64
    }
    /// The finished run as a reference execution.
    pub fn into_execution(self) -> (Execution, Services) {
        let slots = self.drones.len();
        let execution = Execution::finished(
            self.world,
            self.vm,
            slots,
            self.global_ops as f64,
            self.next_time,
        );
        (execution, self.host)
    }
    fn with_random(
        mut world: World,
        mut vm: Vm,
        host: Services,
        entry: &str,
        program: &Arc<Program>,
        random: Random,
    ) -> Fallible<Self> {
        world.enable_fields();
        if !world.current_game_rules() || world.external_random() {
            return abort("older game rules");
        }
        if world.operation_ops != 1.0 || world.action_ops != 200.0 {
            return abort("unusual operation costs");
        }
        vm.current_game_rules = true;
        vm.heap.split_sharing();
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
            global_ops: 0,
            stopped: false,
            drones: vec![],
            ops: [f64::INFINITY; DRONES],
            running: 0,
            due: 0,
            again: 0,
            fresh: 0,
            keys: Keys([NONE; DRONES]),
            rounds: Rounds::new(),
            start: 0,
            target: 0,
            anchor: (Duration(0), 0),
            duration: Duration(0),
            power_resets: 0,
            freedom: Freedom::FULL,
            waiting: Waiting::default(),
            estates: vec![],
            spares: vec![],
            ahead: false,
            furthest: UNKNOWN,
            patience: None,
            stalls: 0,
            reads: vec![],
            prints: vec![],
            printed: 0,
            modules: vec![],
            loaded: FxHashMap::default(),
            functions: vec![],
            uses: Uses::default(),
            used: 0,
            ready: [false; ast::BUILTINS.len()],
            unlocked: [false; ast::BUILTINS.len()],
            rebound: [false; ast::BUILTINS.len()],
            features: 0,
            template,
            threshold: 16384,
            words: MANY_WORDS,
            has_jumped: false,
            policy,
        };
        engine.refresh_unlocks();
        let module = engine.insert_module(entry, Arc::clone(program))?;
        let frame = engine.module_frame(module, "__main__")?;
        let drone = Self::drone(0, 0, random, frame);
        engine.add_drone(0, Box::new(drone))?;
        Ok(engine)
    }
    fn drone(id: usize, ops: i64, random: Random, frame: Frame) -> Drone {
        Drone {
            ops,
            mark: ops,
            event: START,
            id,
            space: 0,
            frame,
            registers: vec![],
            pending: Pending::default(),
            yields: 0,
            skip: false,
            paid: false,
            request: Request { code: 0, to: 0 },
            frames: vec![],
            iterators: vec![],
            depth: 0,
            start_ops: ops,
            random,
            waiting: None,
            arguments: vec![],
            modules: vec![],
            importing: vec![],
            handle: None,
            result: Value::None,
            trail: Trail::new(),
            wait: Wait::default(),
            replay: 0,
            estate: None,
            spawned: false,
        }
    }
    fn add_drone(&mut self, id: usize, drone: Box<Drone>) -> Fallible<()> {
        if id >= DRONES {
            return abort("too many drones");
        }
        if id >= self.drones.len() {
            self.drones.resize_with(id + 1, || None);
        }
        if self.drones[id].is_some() {
            return abort("occupied drone slot");
        }
        self.running |= 1 << id;
        self.ops[id] = drone.ops as f64;
        self.drones[id] = Some(drone);
        Ok(())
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
            .extend(program.functions.iter().map(|function| Function_ {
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
    /// Finds out what the code loaded since last time reads.
    fn read_uses(&mut self) {
        while let Some(module) = self.modules.get(self.used) {
            let uses = module.code.uses(&module.program, &mut self.vm.heap);
            self.uses.functions.extend(uses.functions.iter().cloned());
            self.uses.order.extend(&uses.order);
            for &symbol in &uses.members {
                let symbol = symbol as usize;
                if self.uses.members.len() <= symbol {
                    self.uses.members.resize(symbol + 1, false);
                }
                self.uses.members[symbol] = true;
            }
            self.used += 1;
        }
    }
    /// Copies values of the current drone for a new one, without the
    /// module-level names that the functions among them can never read.
    fn copy_spawned(&mut self, values: &[Value]) -> Fallible<(Vec<Value>, Option<Estate>)> {
        self.read_uses();
        let estates = &mut self.estates;
        Ok(self.vm.copy_spawned(values, &self.uses, estates)?)
    }
    /// What the drone of `space` gets for the result of the current drone,
    /// which has ended.
    fn copy_result(&mut self, result: Value, space: u32) -> Fallible<Value> {
        if let Some(shared) = self.vm.heap.share_result(result, space) {
            return Ok(shared);
        }
        self.read_uses();
        Ok(self.vm.copy_used_result(result, Some(&self.uses))?)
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
            .ok_or_else(|| Abort::Reason("unknown function".into()))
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
            let defaults = &unit.rare.defaults;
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
                unit.rare.slots as usize
            ];
            for (&slot, &value) in unit.rare.parameter_slots.iter().zip(registers.iter()) {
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
        let site = &unit.rare.imports[site];
        let program = Arc::clone(&self.modules[drone.frame.module as usize].program);
        let Form::Import(import) = program.nodes[site.node as usize].form else {
            return abort("not an import");
        };
        let ast::Import {
            modules,
            unpack,
            unpack_all,
            variables,
            is_static,
            ..
        } = &program.imports[import as usize];
        loop {
            let position = match window[index].plain_number() {
                Some(position) => position as usize,
                None => return abort("import position"),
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
                    .ok_or_else(|| Abort::Reason("import target".into()))?;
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
        let fields: Vec<_> = self.vm.heap.store(source).fields().collect();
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
        let Form::Literal(literal) = module.program.nodes[node].form else {
            return abort("not a literal");
        };
        let value = match literal {
            Literal::Text(text) => {
                let text = &module.program.texts[text as usize];
                self.vm.heap.text(text.clone())
            }
            Literal::Bag(bag) => {
                let name = ast::BAGS[usize::from(bag)];
                self.host.constant_bag(name, &mut self.vm.heap)?
            }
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
        for estate in &self.estates {
            self.vm.vacate(estate);
            estate.roots(&mut values, &mut scopes);
        }
        for drone in self.drones.iter().flatten() {
            self.vm.heap.living.push(drone.space);
            if let Some(estate) = &drone.estate {
                estate.roots(&mut values, &mut scopes);
            }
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
            if self.waiting.drones >> drone.id & 1 != 0 {
                values.extend(drone.wait.values());
            }
            for frame in drone.frames.iter().chain([&drone.frame]) {
                scopes.push(frame.scope);
                stores.push(frame.globals);
            }
        }
        values.retain(|value| self.vm.heap.is_live_value(*value));
        let collection = self.vm.collect_roots(values, scopes, stores, vec![])?;
        self.vm.heap.living.clear();
        let live = collection.objects_live + collection.stores_live;
        self.threshold = 16384.max(4 * live);
        self.words = MANY_WORDS.max(32 * live + 4 * collection.elements);
        Ok(())
    }
}

/// The value of a module-level name, and what else is known of it.
#[inline(always)]
fn global<'a>(
    heap: &'a Heap,
    globals: StoreId,
    name: &GlobalName,
) -> Fallible<(Value, &'a Cell<value::Flags>)> {
    if let Some((namespace, place)) = heap.field(globals, name.symbol, &name.hint) {
        let value = namespace.values()[place];
        if value != Value::Unassigned {
            return Ok((value, namespace.flags(place)));
        }
    }
    undefined(heap.symbol_name(name.symbol))
}
#[cold]
fn undefined<T>(name: &str) -> Fallible<T> {
    Err(Abort::Reason(format!("undefined name {name}")))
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
