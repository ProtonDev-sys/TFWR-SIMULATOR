//! Explicit continuations replace managed iterator coroutines while retaining
//! their yield boundaries and operation accounting. World side effects are
//! returned to the execution scheduler, never applied speculatively here.
use crate::{
    ast::{self, Environment, Form, Id, Literal, Program},
    parse,
    random::MonoRandom,
    value::{
        self, Collation, Function, Heap, Implementation, Is, Object, StoreId, Value, ValueError,
        ValueFormatter, ValueIterator,
    },
};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

pub type Result<T> = value::Result<T>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    pub module: u32,
    pub node: Id,
}

/// Optional VM events. Locations identify copied code instances; Code::origin
/// identifies the shared parsed source. Observer code must not draw RNG/mutate
/// values. Native admission still requires an event-equivalence fixture gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    NodeEntry,
    Dependency,
    StoppingPoint,
    Blink,
}
#[derive(Clone, Copy, Debug)]
pub struct VmEvent {
    pub kind: EventKind,
    pub drone: usize,
    pub location: Location,
    /// Session code handle; high bits change when an arena slot is recycled.
    pub code_identity: u64,
    pub depth: u32,
    pub start: i32,
    pub end: i32,
    pub op_count: f64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObserverControl {
    Continue,
    Pause,
    /// Stop at the next original coroutine yield, after its charge.
    PauseAfterYield,
    /// Native debugger: yield this coroutine, then finish the scheduler round.
    NativeStepAfterYield,
    NativeBreakpointAfterYield,
}

pub trait Host: Collation + ValueFormatter {
    /// Native localization at an interpreter throw site, before scheduler delivery.
    fn localize_error(&mut self, _drone: usize, _key: &str) -> Result<()> {
        Ok(())
    }
    fn format_error(
        &mut self,
        _drone: usize,
        _key: &str,
        _arguments: &[Value],
        _vm: &Vm,
    ) -> Result<()> {
        Ok(())
    }
    /// Native immediate tap builtin. None retains the standalone dispatcher.
    fn tap_charge(&mut self, _drone: usize) -> Result<Option<f64>> {
        Ok(None)
    }
    fn resource_value(&self, bag: &str, name: &str, heap: &mut Heap) -> Result<Value>;
    fn constant_bag(&self, name: &str, heap: &mut Heap) -> Result<Value>;
    fn pow(&self, left: f64, right: f64) -> Result<f64>;
    fn output(&mut self, text: &[u16]) -> Result<()>;
    /// How many lines were printed.
    fn lines(&self) -> usize {
        0
    }
    /// External states must override this; never silently draw the unused Rust RNG.
    fn script_random(&mut self, thread: &mut Thread) -> Result<f64> {
        if thread.external_random {
            return Err(ValueError::new("missing_external_script_random"));
        }
        Ok(thread.random.next_double())
    }
    fn achievement(&mut self, _key: &str) -> Result<()> {
        Ok(())
    }
    fn observe(&mut self, _event: VmEvent) -> Result<ObserverControl> {
        Ok(ObserverControl::Continue)
    }
    /// Called only for an uncached per-thread import, at its original lazy point.
    /// None uses the standalone workspace. Some supplies copied UTF-16 source.
    fn resolve_module(&mut self, _name: &str) -> Result<Option<Vec<u16>>> {
        Ok(None)
    }
    fn unlock_max_level(&self, _: u32) -> Result<i32> {
        Err(ValueError::new("unsupported_unlock_metadata"))
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub name: &'static str,
    /// Index into `ast::BUILTINS`, or a scheduler code from `ast::builtin`.
    pub code: u16,
    pub arguments: Vec<Value>,
}

#[derive(Clone, Copy, Debug)]
pub struct Local {
    pub value: Value,
    pub is_static: bool,
}

/// Function scopes hold their fixed locals in slots; module scopes keep a
/// namespace store. `fields` is `NO_STORE` for slot scopes.
#[derive(Clone, Debug)]
pub struct Scope {
    pub fields: StoreId,
    pub locals: Vec<Local>,
    pub parent: Option<u32>,
    pub function: Option<Location>,
    pub call_site: Option<Location>,
    live: bool,
    generation: u32,
}
pub const NO_STORE: StoreId = StoreId(u32::MAX);

/// Owned graph records; ABI code remaps IDs before import. Continuation stacks
/// are deliberately excluded: these records do not enable mid-run fallback.
#[derive(Clone, Debug)]
pub struct ScopeSnapshotV1 {
    pub format_version: u32,
    pub fields: StoreId,
    pub locals: Vec<Local>,
    pub parent: Option<u32>,
    pub function: Option<Location>,
    pub call_site: Option<Location>,
}
#[derive(Clone, Debug)]
pub struct CodeStateV1 {
    pub format_version: u32,
    pub origin: u32,
    pub cache: Vec<Value>,
    pub seen: Vec<u8>,
    pub literals: Vec<Value>,
}

#[derive(Clone, Debug)]
pub struct Activation {
    pub globals: u32,
    /// Function scopes, innermost last. Change it only through `push_call`
    /// and `pop_call`, which keep `scope` current.
    pub calls: Vec<u32>,
    pub value: Value,
    pub is_static: bool,
    pub current: Option<Location>,
    /// The innermost function scope, or `globals`: read by every name lookup.
    scope: u32,
}
impl Activation {
    fn new(globals: u32, calls: Vec<u32>, current: Option<Location>) -> Self {
        Self {
            scope: calls.last().copied().unwrap_or(globals),
            globals,
            calls,
            value: Value::Null,
            is_static: false,
            current,
        }
    }
    #[inline]
    fn scope(&self) -> u32 {
        self.scope
    }
    #[inline]
    fn push_call(&mut self, scope: u32) {
        self.calls.push(scope);
        self.scope = scope;
    }
    #[inline]
    fn pop_call(&mut self) -> Option<u32> {
        let scope = self.calls.pop();
        self.scope = self.calls.last().copied().unwrap_or(self.globals);
        scope
    }
}

enum FrameKind {
    Root,
    Function,
    /// Module initialization; restores the importer's activation when done.
    Import(Box<(Activation, Value)>),
}

struct Frame {
    unit: Rc<compile::Unit>,
    module: u32,
    pc: u32,
    values: u32,
    iterators: u32,
    kind: FrameKind,
}

/// Scheduler-hot fields come first so each pass touches one cache line.
#[repr(C)]
pub struct Thread {
    pub op_count: f64,
    pub last_consumed: f64,
    pub awaited: Option<usize>,
    pub request: Option<Request>,
    pub drone_id: usize,
    pub is_main: bool,
    // Fit optional host flags in the existing repr(C) padding so interpreter
    // continuation/RNG/value fields retain the standalone cache layout.
    pub external_random: bool,
    /// Observer requested a debugger stop before the next original node.
    pub observer_paused: bool,
    pub observer_stop_at_yield: bool,
    pub native_debug_yield: u8,
    pub target: f64,
    pub start_ops: f64,
    pub active: Activation,
    pub modules: HashMap<String, Value>,
    pub random: MonoRandom,
    pub handle: Option<Value>,
    pub error: Option<ValueError>,
    pub fault: Option<ValueError>,
    pub dependencies: Vec<(&'static str, Location)>,
    frames: Vec<Frame>,
    /// Reused builtin argument buffer.
    spare: Vec<Value>,
    stack: Vec<Value>,
    iterators: Vec<ValueIterator>,
    call_depth: usize,
}

impl Thread {
    fn new(
        active: Activation,
        random: MonoRandom,
        start_ops: f64,
        drone_id: usize,
        frame: Frame,
    ) -> Self {
        Self {
            active,
            modules: HashMap::new(),
            random,
            external_random: false,
            observer_paused: false,
            observer_stop_at_yield: false,
            native_debug_yield: 0,
            op_count: start_ops,
            start_ops,
            last_consumed: start_ops,
            target: start_ops,
            drone_id,
            is_main: drone_id == 0,
            awaited: None,
            handle: None,
            request: None,
            error: None,
            fault: None,
            dependencies: vec![],
            frames: vec![frame],
            spare: vec![],
            stack: vec![],
            iterators: vec![],
            call_depth: 0,
        }
    }
    pub fn consume_ops(&mut self) -> f64 {
        let result = self.op_count - self.last_consumed;
        self.last_consumed = self.op_count;
        result
    }
    pub fn add_consumed(&mut self, ops: f64) {
        self.op_count += ops;
        self.last_consumed += ops;
    }
    pub fn recycle_arguments(&mut self, mut arguments: Vec<Value>) {
        arguments.clear();
        self.spare = arguments;
    }
    pub fn complete_request(&mut self, value: Value, ops: f64, consume: bool) {
        self.active.value = value;
        self.request = None;
        self.op_count += ops;
        if consume {
            self.last_consumed += ops;
        }
    }
}

pub struct Code {
    pub name: Arc<str>,
    pub program: Arc<Program>,
    pub origin: u32,
    live: bool,
    generation: u32,
    compiled: Rc<compile::Compiled>,
    /// Per-instance reusable argument/statement sequences; `Null` is empty.
    cache: Vec<Value>,
    /// First-entry flags and literal objects belong to the original instance.
    seen: Vec<u8>,
    literals: Vec<Value>,
}
impl Code {
    fn original(
        name: Arc<str>,
        program: Arc<Program>,
        origin: u32,
        compiled: Rc<compile::Compiled>,
    ) -> Self {
        Self {
            name,
            seen: vec![0; program.nodes.len()],
            literals: vec![Value::Null; compiled.literal_count as usize],
            program,
            origin,
            live: true,
            generation: 0,
            compiled,
            cache: vec![],
        }
    }
    fn empty_copy(&self) -> Self {
        Self {
            name: self.name.clone(),
            program: self.program.clone(),
            origin: self.origin,
            live: true,
            generation: 0,
            compiled: self.compiled.clone(),
            cache: vec![],
            seen: vec![],
            literals: vec![],
        }
    }
    fn cached(&self, node: Id) -> Option<Value> {
        let slot = self.compiled.sequence_slots[node.index()] as usize;
        self.cache
            .get(slot)
            .copied()
            .filter(|value| *value != Value::Null)
    }
    fn take_slot(&mut self, slot: u32) -> Option<Value> {
        let value = self.cache.get_mut(slot as usize)?;
        let taken = std::mem::replace(value, Value::Null);
        (taken != Value::Null).then_some(taken)
    }
    fn set_slot(&mut self, slot: u32, value: Value) {
        let slot = slot as usize;
        if self.cache.len() <= slot {
            self.cache
                .resize(self.compiled.cache_slots as usize, Value::Null);
        }
        self.cache[slot] = value;
    }
    fn fill_slot(&mut self, slot: u32, value: Value) {
        if self
            .cache
            .get(slot as usize)
            .is_none_or(|known| *known == Value::Null)
        {
            self.set_slot(slot, value);
        }
    }
    fn cache_value(&mut self, node: Id, value: Value) {
        let slot = self.compiled.sequence_slots[node.index()];
        self.set_slot(slot, value);
    }
    fn cache_values(&self) -> impl Iterator<Item = Value> + '_ {
        self.cache
            .iter()
            .copied()
            .filter(|value| *value != Value::Null)
    }
}

/// Parsed and compiled code that later runs on the same thread reuse.
///
/// Compiled code names namespace fields by interned symbol, so the heap's
/// interner travels with it. Symbol numbers are internal keys only, so a run
/// that inherits an interner behaves exactly like one that starts fresh.
/// Parsing and compiling depend only on the source, the parser environment
/// and the compile flags, which the cache keys on.
#[derive(Default)]
pub struct CodeCache {
    retain: bool,
    symbols: value::Symbols,
    sources: Option<Arc<BTreeMap<String, Vec<u16>>>>,
    environment: Option<Arc<Environment>>,
    programs: HashMap<String, Result<Arc<Program>>>,
    compiled: Vec<CachedCompile>,
    /// The fast engine's code.
    lowered: fast::Lowered,
}

struct CachedCompile {
    program: Arc<Program>,
    observed: bool,
    deferred: bool,
    compiled: Rc<compile::Compiled>,
}

pub struct Vm {
    pub heap: Heap,
    pub scopes: Vec<Scope>,
    pub codes: Vec<Code>,
    pub environment: Arc<Environment>,
    pub sources: Arc<BTreeMap<String, Vec<u16>>>,
    loaded: HashMap<String, u32>,
    builtins: Vec<Value>,
    free_scopes: Vec<u32>,
    free_codes: Vec<u32>,
    code_revision: u64,
    workspace_functions: OnceCell<BTreeMap<String, std::collections::BTreeSet<String>>>,
    workspace_order: Option<Arc<[String]>>,
    pub(crate) current_game_rules: bool,
    leaderboard_code: Option<LeaderboardCode>,
    pub error_forgot_call: bool,
    pub allow_locked_features: bool,
    /// Builtins whose unlock the scheduler has already proven (bit per index).
    pub proven_builtins: u128,
    /// Language features the scheduler has already proven, by dependency index.
    pub proven_features: u16,
    /// Set before loading any code. Observed units retain node-entry metadata
    /// and disable instruction fusion. Default compiled path is unchanged.
    pub observe_nodes: bool,
    /// Build local/scope layouts up front and compile function bodies on first
    /// use. Set before loading any code. Defaults to eager compilation.
    pub defer_functions: bool,
    cache: CodeCache,
    /// Kept between copies so its maps keep their capacity.
    clone_map: value::CloneMap,
    code_copies: crate::fxhash::FxHashMap<u32, u32>,
}

struct LeaderboardCode {
    remaining: Option<usize>,
    modules: HashSet<String>,
}

pub(crate) const LEADERBOARD_CODE_TOO_LARGE: &str = "error_leaderboard_code_too_large";

impl Vm {
    /// Changes whenever a new code identity becomes reachable, including reuse
    /// of a retired slot. Counter and value changes leave this revision alone.
    pub fn code_revision(&self) -> u64 {
        self.code_revision
    }

    pub fn code_identity_v1(&self, id: u32) -> Result<u64> {
        let c = self
            .codes
            .get(id as usize)
            .filter(|c| c.live)
            .ok_or_else(|| ValueError::new("invalid_code_snapshot"))?;
        if c.generation >= (1 << 21) {
            return Err(ValueError::new("code_identity_exhausted"));
        }
        Ok((u64::from(c.generation) << 32) | (u64::from(id) + 1))
    }
    pub fn scope_identity_v1(&self, id: u32) -> Result<u64> {
        let s = self
            .scopes
            .get(id as usize)
            .filter(|s| s.live)
            .ok_or_else(|| ValueError::new("invalid_scope_snapshot"))?;
        Ok((u64::from(s.generation) << 32) | (u64::from(id) + 1))
    }
    pub fn valid_location(&self, location: Location) -> bool {
        self.codes
            .get(location.module as usize)
            .is_some_and(|c| c.live && location.node.index() < c.program.nodes.len())
    }
    pub fn scope_snapshot_v1(&self, id: u32) -> Result<ScopeSnapshotV1> {
        let s = self
            .scopes
            .get(id as usize)
            .filter(|s| s.live)
            .ok_or_else(|| ValueError::new("invalid_scope_snapshot"))?;
        Ok(ScopeSnapshotV1 {
            format_version: 1,
            fields: s.fields,
            locals: s.locals.clone(),
            parent: s.parent,
            function: s.function,
            call_site: s.call_site,
        })
    }
    /// Allocate every placeholder first, then link scopes/functions/stores.
    pub fn allocate_scope_v1(&mut self) -> u32 {
        self.new_scope(NO_STORE, None, None, None)
    }
    pub fn import_scope_v1(&mut self, id: u32, s: ScopeSnapshotV1) -> Result<()> {
        let invalid = || ValueError::new("invalid_scope_snapshot");
        if s.format_version != 1
            || self.scopes.get(id as usize).is_none_or(|s| !s.live)
            || (s.fields != NO_STORE && !self.heap.is_live_store(s.fields))
            || s.locals.iter().any(|v| !self.heap.is_live_value(v.value))
            || [s.function, s.call_site]
                .into_iter()
                .flatten()
                .any(|l| !self.valid_location(l))
        {
            return Err(invalid());
        }
        let mut parent = s.parent;
        let mut seen = HashSet::new();
        while let Some(p) = parent {
            if p == id || !seen.insert(p) {
                return Err(invalid());
            }
            parent = self
                .scopes
                .get(p as usize)
                .filter(|s| s.live)
                .ok_or_else(invalid)?
                .parent;
        }
        self.scopes[id as usize] = Scope {
            fields: s.fields,
            locals: s.locals,
            parent: s.parent,
            function: s.function,
            call_site: s.call_site,
            live: true,
            generation: self.scopes[id as usize].generation,
        };
        Ok(())
    }
    /// Native scope dictionaries must map names to these compiled local slots.
    pub fn function_locals_v1(&self, function: Location) -> Result<&[String]> {
        self.codes
            .get(function.module as usize)
            .filter(|c| c.live)
            .and_then(|c| c.compiled.function_locals(function.node))
            .ok_or_else(|| ValueError::new("invalid_code_snapshot"))
    }
    pub fn code_state_v1(&self, id: u32) -> Result<CodeStateV1> {
        let c = self
            .codes
            .get(id as usize)
            .filter(|c| c.live)
            .ok_or_else(|| ValueError::new("invalid_code_snapshot"))?;
        Ok(CodeStateV1 {
            format_version: 1,
            origin: c.origin,
            cache: c.cache.clone(),
            seen: c.seen.clone(),
            literals: c.literals.clone(),
        })
    }
    /// Allocate copied code identity against an already admitted/parsed unit.
    pub fn copy_code_instance_v1(&mut self, source: u32) -> Result<u32> {
        if self.codes.get(source as usize).is_none_or(|c| !c.live) {
            return Err(ValueError::new("invalid_code_snapshot"));
        }
        Ok(self.clone_code_instance(source))
    }
    pub fn import_code_state_v1(&mut self, id: u32, s: CodeStateV1) -> Result<()> {
        let invalid = || ValueError::new("invalid_code_snapshot");
        let c = self
            .codes
            .get(id as usize)
            .filter(|c| c.live)
            .ok_or_else(invalid)?;
        if s.format_version != 1
            || s.origin != c.origin
            || (!s.cache.is_empty() && s.cache.len() != c.compiled.cache_slots as usize)
            || ((id == c.origin || !s.seen.is_empty()) && s.seen.len() != c.program.nodes.len())
            || ((id == c.origin || !s.literals.is_empty())
                && s.literals.len() != c.compiled.literal_count as usize)
            || s.cache
                .iter()
                .chain(&s.literals)
                .any(|v| !self.heap.is_live_value(*v))
        {
            return Err(invalid());
        }
        let c = &mut self.codes[id as usize];
        c.cache = s.cache;
        c.seen = s.seen;
        c.literals = s.literals;
        Ok(())
    }
    pub fn new(sources: BTreeMap<String, Vec<u16>>, environment: Environment) -> Self {
        Self::with_sources(Arc::new(sources), environment)
    }
    pub(crate) fn with_sources(
        sources: Arc<BTreeMap<String, Vec<u16>>>,
        environment: Environment,
    ) -> Self {
        Self::with_shared_environment(sources, Arc::new(environment))
    }

    pub(crate) fn with_shared_environment(
        sources: Arc<BTreeMap<String, Vec<u16>>>,
        environment: Arc<Environment>,
    ) -> Self {
        let mut heap = Heap::new();
        let builtins = ast::BUILTINS
            .iter()
            .enumerate()
            .map(|(index, name)| {
                heap.function(Function {
                    name: (*name).into(),
                    implementation: Implementation::Builtin {
                        index: index as u16,
                    },
                    lexical_scope: None,
                    method_object: None,
                    is_free: matches!(*name, "get_time" | "get_tick_count" | "quick_print"),
                })
            })
            .collect();
        Self {
            heap,
            scopes: vec![],
            codes: vec![],
            environment,
            sources,
            loaded: HashMap::new(),
            builtins,
            free_scopes: vec![],
            free_codes: vec![],
            code_revision: 0,
            workspace_functions: OnceCell::new(),
            workspace_order: None,
            current_game_rules: false,
            leaderboard_code: None,
            error_forgot_call: false,
            allow_locked_features: false,
            proven_builtins: 0,
            proven_features: 0,
            observe_nodes: false,
            defer_functions: false,
            cache: CodeCache::default(),
            clone_map: value::CloneMap::default(),
            code_copies: crate::fxhash::FxHashMap::default(),
        }
    }
    /// Reuses code an earlier run on this thread parsed and compiled. Call
    /// before loading any code; `take_cache` hands it on afterwards.
    pub fn adopt_cache(&mut self, mut cache: CodeCache) {
        let same_sources = cache
            .sources
            .as_ref()
            .is_some_and(|sources| Arc::ptr_eq(sources, &self.sources))
            && cache
                .environment
                .as_ref()
                .is_some_and(|environment| Arc::ptr_eq(environment, &self.environment));
        if !same_sources {
            cache.programs.clear();
            cache.lowered.clear();
        }
        if !self.heap.adopt_symbols(std::mem::take(&mut cache.symbols)) {
            cache.compiled.clear();
            cache.lowered.clear();
        }
        cache.sources = Some(Arc::clone(&self.sources));
        cache.environment = Some(Arc::clone(&self.environment));
        cache.retain = true;
        self.cache = cache;
    }
    /// Ends this VM's use of the cache, including its interner. Call only
    /// once the run's results have been read.
    pub fn take_cache(&mut self) -> CodeCache {
        let mut cache = std::mem::take(&mut self.cache);
        cache.symbols = self.heap.take_symbols();
        cache
    }
    fn compiled(&mut self, program: &Arc<Program>) -> Rc<compile::Compiled> {
        let (observed, deferred) = (self.observe_nodes, self.defer_functions);
        if let Some(entry) = self.cache.compiled.iter().find(|entry| {
            Arc::ptr_eq(&entry.program, program)
                && entry.observed == observed
                && entry.deferred == deferred
        }) {
            return Rc::clone(&entry.compiled);
        }
        let compiled = Rc::new(compile::compile(
            program,
            &mut self.heap,
            observed,
            deferred,
        ));
        if self.cache.retain {
            self.cache.compiled.push(CachedCompile {
                program: Arc::clone(program),
                observed,
                deferred,
                compiled: Rc::clone(&compiled),
            });
        }
        compiled
    }
    pub(crate) fn set_leaderboard_node_limit(&mut self, limit: Option<usize>) {
        self.leaderboard_code = limit.map(|remaining| LeaderboardCode {
            remaining: Some(remaining),
            modules: HashSet::new(),
        });
    }

    fn register_leaderboard_module(&mut self, name: &str, module: u32) -> Result<()> {
        let Some(budget) = &mut self.leaderboard_code else {
            return Ok(());
        };
        let Some(remaining) = budget.remaining else {
            return Err(ValueError::new(LEADERBOARD_CODE_TOO_LARGE));
        };
        if !budget.modules.insert(name.into()) {
            return Ok(());
        }
        // Each node charges one unit; the walk fails on the first node the
        // budget cannot cover, so it fails exactly when the tree is larger.
        let size = self.codes[module as usize].program.tree_size;
        budget.remaining = remaining.checked_sub(size);
        match budget.remaining {
            Some(_) => Ok(()),
            None => Err(ValueError::new(LEADERBOARD_CODE_TOO_LARGE)),
        }
    }
    /// Records that `dependency`, a builtin or feature requirement, passed its
    /// unlock check in the current unlock generation.
    pub(crate) fn prove(&mut self, dependency: &'static str) {
        if let Some(index) = compile::DEPENDENCIES
            .iter()
            .position(|name| std::ptr::eq(*name, dependency))
        {
            self.proven_features |= 1 << index;
        } else if let Some(index) = crate::ast::BUILTINS
            .iter()
            .position(|name| std::ptr::eq(*name, dependency))
        {
            self.proven_builtins |= 1 << index;
        }
    }
    pub fn load(&mut self, name: &str) -> Result<u32> {
        if let Some(id) = self.loaded.get(name) {
            return Ok(*id);
        }
        let source = self
            .sources
            .get(name)
            .ok_or_else(|| ValueError::new("error_module_not_found"))?;
        let program = match self.cache.programs.get(name) {
            Some(program) => program.clone(),
            None => {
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
                if self.cache.retain {
                    self.cache.programs.insert(name.into(), program.clone());
                }
                program
            }
        }?;
        Ok(self.insert_shared_program(name, program))
    }
    pub fn configure_workspace(
        &mut self,
        insertion_order: Vec<String>,
        processors: usize,
    ) -> Result<()> {
        self.workspace_order = Some(Self::prepare_workspace(
            &self.sources,
            insertion_order,
            processors,
        )?);
        Ok(())
    }

    pub(crate) fn prepare_workspace(
        sources: &BTreeMap<String, Vec<u16>>,
        insertion_order: Vec<String>,
        processors: usize,
    ) -> Result<Arc<[String]>> {
        let keys: std::collections::BTreeSet<_> = insertion_order.iter().collect();
        if keys.len() != insertion_order.len() || !keys.into_iter().eq(sources.keys()) {
            return Err(ValueError::new("invalid_workspace_inventory"));
        }
        workspace::ordered_keys(
            insertion_order,
            workspace::Profile::mono_default(processors),
        )
        .map(Arc::from)
        .map_err(|_| ValueError::new("unsupported_workspace_profile"))
    }

    pub(crate) fn use_prepared_workspace(&mut self, order: Arc<[String]>) {
        self.workspace_order = Some(order);
    }
    pub fn insert_program(&mut self, name: &str, program: Program) -> u32 {
        self.insert_shared_program(name, Arc::new(program))
    }
    pub fn insert_shared_program(&mut self, name: &str, program: Arc<Program>) -> u32 {
        let id = self.codes.len() as u32;
        let compiled = self.compiled(&program);
        self.codes
            .push(Code::original(name.into(), program, id, compiled));
        self.loaded.insert(name.into(), id);
        self.code_revision += 1;
        id
    }
    fn new_globals(&mut self, name: &str) -> u32 {
        let fields = self.heap.new_store();
        let value = self.heap.string(name);
        self.heap.store_set(fields, "__name__".into(), value, false);
        for (index, name) in ast::BUILTINS.iter().enumerate() {
            self.heap
                .store_set(fields, (*name).into(), self.builtins[index], true);
        }
        self.new_scope(fields, None, None, None)
    }
    fn new_scope(
        &mut self,
        fields: StoreId,
        parent: Option<u32>,
        function: Option<Location>,
        call_site: Option<Location>,
    ) -> u32 {
        memory::allocate_scope(
            &mut self.scopes,
            &mut self.free_scopes,
            Scope {
                fields,
                locals: vec![],
                parent,
                function,
                call_site,
                live: true,
                generation: 0,
            },
        )
    }
    /// A function scope with every local unassigned, reusing a freed slot array.
    fn function_scope(
        &mut self,
        unit: &compile::Unit,
        parent: Option<u32>,
        function: Location,
        call_site: Option<Location>,
    ) -> u32 {
        let locals = unit.locals.len();
        // Scopes that cannot be captured are released on return, not traced.
        if unit.captures {
            self.heap.count_allocation();
        }
        let unassigned = Local {
            value: Value::Unassigned,
            is_static: false,
        };
        if let Some(id) = self.free_scopes.pop() {
            let scope = &mut self.scopes[id as usize];
            scope.generation = scope
                .generation
                .checked_add(1)
                .expect("scope identity exhausted");
            scope.fields = NO_STORE;
            scope.locals.clear();
            scope.locals.resize(locals, unassigned);
            scope.parent = parent;
            scope.function = Some(function);
            scope.call_site = call_site;
            scope.live = true;
            id
        } else {
            let id = self.scopes.len() as u32;
            self.scopes.push(Scope {
                fields: NO_STORE,
                locals: vec![unassigned; locals],
                parent,
                function: Some(function),
                call_site,
                live: true,
                generation: 0,
            });
            id
        }
    }
    fn release_scope(&mut self, id: u32) {
        let scope = &mut self.scopes[id as usize];
        scope.live = false;
        self.free_scopes.push(id);
    }
    pub fn start(
        &mut self,
        entry: &str,
        random: MonoRandom,
        start_ops: f64,
        drone_id: usize,
    ) -> Result<Thread> {
        if self.workspace_order.is_none() {
            let mut keys: Vec<_> = self
                .sources
                .keys()
                .filter(|name| name.as_str() != entry)
                .cloned()
                .collect();
            keys.push(entry.into());
            self.configure_workspace(keys, 16)?;
        }
        let module = self.load(entry)?;
        let admission = self.register_leaderboard_module(entry, module);
        let globals = self.new_globals("__main__");
        let unit = self.root_unit(module, 0);
        let mut thread = Thread::new(
            Activation::new(globals, vec![], None),
            random,
            start_ops,
            drone_id,
            Frame {
                unit,
                module,
                pc: 0,
                values: 0,
                iterators: 0,
                kind: FrameKind::Root,
            },
        );
        if let Err(error) = admission {
            thread.active.current = Some(Location {
                module,
                node: self.codes[module as usize].program.root,
            });
            thread.error = Some(error);
            thread.request = Some(Request {
                name: "$error",
                code: ast::builtin::ERROR,
                arguments: vec![],
            });
        }
        Ok(thread)
    }

    /// Prepare the entry's root bytecode without creating globals or a thread.
    /// Function bodies use the compiler policy set before loading this VM.
    pub fn prepare_entry_root(&mut self, entry: &str) -> Result<()> {
        let module = self.load(entry)?;
        self.root_unit(module, 0);
        Ok(())
    }
    pub fn start_function(
        &mut self,
        function: Value,
        arguments: Vec<Value>,
        random: MonoRandom,
        start_ops: f64,
        drone_id: usize,
        current: Option<Location>,
    ) -> Result<Thread> {
        let Some(Object::Function(function)) = self.heap.get(function).cloned() else {
            return Err(ValueError::new("error_wrong_args"));
        };
        let Implementation::Script { module, node } = function.implementation else {
            return Err(ValueError::new("error_spawn_drone_builtin"));
        };
        let node = Id::from(node);
        let location = Location { module, node };
        if !matches!(self.node(location).form, Form::Function { .. }) {
            return Err(ValueError::new("InvalidCastException"));
        }
        let globals = self.new_globals("__main__");
        let unit = self.function_unit(module, node)?;
        let scope = self.function_scope(&unit, function.lexical_scope, location, None);
        let arguments = self.heap.alloc(Object::Sequence(arguments));
        self.codes[module as usize].cache_value(node, arguments);
        let mut thread = Thread::new(
            Activation::new(globals, vec![scope], current),
            random,
            start_ops,
            drone_id,
            Frame {
                unit,
                module,
                pc: 0,
                values: 0,
                iterators: 0,
                kind: FrameKind::Function,
            },
        );
        thread.is_main = false;
        thread.call_depth = 1;
        Ok(thread)
    }
    fn root_unit(&mut self, module: u32, depth: u32) -> Rc<compile::Unit> {
        let code = &self.codes[module as usize];
        compile::root_unit(&code.program, &code.compiled, depth, &mut self.heap)
    }
    fn function_unit(&mut self, module: u32, node: Id) -> Result<Rc<compile::Unit>> {
        let code = self
            .codes
            .get(module as usize)
            .filter(|code| code.live)
            .ok_or_else(|| ValueError::new("invalid_code_snapshot"))?;
        code.compiled
            .function(&code.program, node, &mut self.heap)
            .ok_or_else(|| ValueError::new("invalid_code_snapshot"))
    }
    fn node(&self, location: Location) -> &ast::Node {
        &self.codes[location.module as usize].program.nodes[location.node]
    }
    /// The original missing-name diagnosis after the scope walk reached `scope`.
    fn name_error(&self, scope: u32, name: &str, location: Location) -> ValueError {
        let functions = self.workspace_functions.get_or_init(|| {
            self.sources
                .iter()
                .map(|(name, source)| {
                    (
                        name.clone(),
                        parse::registered_functions(source, &self.environment),
                    )
                })
                .collect()
        });
        for module in self.workspace_order.as_deref().expect("started workspace") {
            if functions
                .get(module)
                .is_some_and(|functions| functions.contains(name))
            {
                if *module == *self.codes[location.module as usize].name {
                    return ValueError::new("error_call_before_def");
                }
                let fields = self.scopes[scope as usize].fields;
                if fields != NO_STORE
                    && self
                        .heap
                        .store_get(fields, module)
                        .is_some_and(|(value, _)| {
                            matches!(self.heap.get(value), Some(Object::Module(_)))
                        })
                {
                    return ValueError::new("error_missing_module_access");
                }
                return ValueError::new("error_missing_import");
            }
        }
        ValueError::new("error_name_not_defined")
    }
    #[inline(always)]
    fn hop(&self, mut scope: u32, hops: u16) -> u32 {
        for _ in 0..hops {
            scope = self.scopes[scope as usize]
                .parent
                .expect("lexical scope depth");
        }
        scope
    }
    #[inline(always)]
    fn lookup(
        &self,
        thread: &Thread,
        unit: &compile::Unit,
        name: compile::Name,
        location: Location,
    ) -> Result<(Value, bool)> {
        let local = match name {
            compile::Name::Local(slot) => {
                self.scopes[thread.active.scope() as usize].locals[slot as usize]
            }
            compile::Name::Outer(hops, slot) => {
                self.scopes[self.hop(thread.active.scope(), hops) as usize].locals[slot as usize]
            }
            compile::Name::Global(hops, text) => {
                let scope = self.hop(thread.active.scope(), hops);
                let fields = self.scopes[scope as usize].fields;
                let hint = &unit.hints[text as usize];
                let Some(position) = self.heap.store_position(
                    fields,
                    unit.symbols[text as usize],
                    hint.get() as usize,
                ) else {
                    return Err(self.name_error(scope, &unit.texts[text as usize], location));
                };
                hint.set(position as u32);
                let binding = self.heap.store_binding(fields, position);
                Local {
                    value: binding.value,
                    is_static: binding.is_static,
                }
            }
        };
        if local.value == Value::Unassigned {
            return Err(ValueError::new("error_use_before_assign"));
        }
        Ok((local.value, local.is_static))
    }
    #[inline(always)]
    fn assign_name(
        &mut self,
        thread: &Thread,
        unit: &compile::Unit,
        name: compile::Name,
        value: Value,
        is_static: bool,
    ) {
        let (scope, slot) = match name {
            compile::Name::Local(slot) => (thread.active.scope(), slot),
            compile::Name::Outer(hops, slot) => (self.hop(thread.active.scope(), hops), slot),
            compile::Name::Global(hops, text) => {
                let scope = self.hop(thread.active.scope(), hops);
                let fields = self.scopes[scope as usize].fields;
                let symbol = unit.symbols[text as usize];
                let hint = &unit.hints[text as usize];
                if let Some(position) =
                    self.heap
                        .store_position(fields, symbol, hint.get() as usize)
                {
                    hint.set(position as u32);
                    self.heap.store_update(fields, position, value, is_static);
                } else {
                    self.heap.store_set_symbol(fields, symbol, value, is_static);
                }
                return;
            }
        };
        self.scopes[scope as usize].locals[slot as usize] = Local { value, is_static };
    }
    fn sequence(&self, value: Value) -> Result<Vec<Value>> {
        if let Some(Object::Sequence(values)) = self.heap.get(value) {
            Ok(values.clone())
        } else {
            Err(ValueError::new("InvalidCastException"))
        }
    }
    fn sequence_len(&self, value: Value) -> Result<usize> {
        if let Some(Object::Sequence(values)) = self.heap.get(value) {
            Ok(values.len())
        } else {
            Err(ValueError::new("InvalidCastException"))
        }
    }
    /// Original node entry after its depth check: current location and the
    /// first-visit unlock requirement of the original program node.
    #[inline]
    fn enter(&mut self, thread: &mut Thread, module: u32, node: u32, dependency: u8) {
        thread.active.current = Some(Location {
            module,
            node: Id::from(node),
        });
        if dependency != 0
            && (self.observe_nodes
                || (!self.allow_locked_features && self.proven_features & (1 << dependency) == 0))
        {
            let origin = self.codes[module as usize].origin as usize;
            if self.codes[origin].seen[node as usize] == 0 {
                self.first_entry(thread, module, origin, node, dependency);
            }
        }
    }
    /// Marks an original node seen and queues its unlock requirement. Runs
    /// once per node, so it stays out of the interpreter loop.
    #[cold]
    #[inline(never)]
    fn first_entry(
        &mut self,
        thread: &mut Thread,
        module: u32,
        origin: usize,
        node: u32,
        dependency: u8,
    ) {
        self.codes[origin].seen[node as usize] = 1;
        // A feature proven in this unlock generation passes its check without
        // effect, so it need not be queued again.
        if !self.allow_locked_features
            && (self.observe_nodes || self.proven_features & (1 << dependency) == 0)
        {
            thread.dependencies.push((
                compile::DEPENDENCIES[dependency as usize],
                Location {
                    module,
                    node: Id::from(node),
                },
            ));
        }
    }
    fn literal(&mut self, module: u32, node: u32, host: &impl Host) -> Result<Value> {
        let origin = self.codes[module as usize].origin as usize;
        let slot = self.codes[origin].compiled.literal_slots[node as usize] as usize;
        let known = self.codes[origin].literals[slot];
        if known != Value::Null {
            return Ok(known);
        }
        let program = &self.codes[origin].program;
        let Form::Literal(literal) = program.nodes[node as usize].form else {
            unreachable!()
        };
        let value = match literal {
            Literal::Number(x) => Value::Number(x.get()),
            Literal::Bool(x) => Value::Bool(x),
            Literal::None => Value::None,
            Literal::Direction(x) => Value::Direction(x),
            Literal::Text(text) => self.heap.text(program.texts[text as usize].clone()),
            Literal::Bag(bag) => host.constant_bag(ast::BAGS[usize::from(bag)], &mut self.heap)?,
            Literal::Resource { bag, name } => host.resource_value(
                ast::BAGS[usize::from(bag)],
                &program.words[name],
                &mut self.heap,
            )?,
        };
        self.codes[origin].literals[slot] = value;
        Ok(value)
    }
    /// One original ProgramState.PerformExecutionStep, including its 1000-yield
    /// fairness limit. Node traversal itself does not spend game operations.
    pub fn step(&mut self, thread: &mut Thread, target: f64, host: &mut impl Host) -> Result<()> {
        thread.observer_paused = false;
        thread.native_debug_yield = 0;
        thread.target = target;
        if thread.frames.is_empty() {
            thread.request = Some(Request {
                name: "$terminated",
                code: ast::builtin::TERMINATED,
                arguments: vec![],
            });
            return Ok(());
        }
        if thread.awaited.is_some() {
            thread.add_consumed(1.0);
            return Ok(());
        }
        self.run(thread, target, host)
    }
}

mod builtins;
mod compile;
pub(crate) mod fast;
mod input;
pub mod interp;
mod memory;
mod operations;

pub mod workspace;

#[cfg(test)]
mod port_tests {
    use super::*;
    #[test]
    fn failed_fused_right_load_keeps_the_same_stack_as_unfused_code() {
        let run = |observed| {
            let mut vm = Vm::new(
                BTreeMap::from([(
                    "main".into(),
                    "a=42\nb=a+missing\n".encode_utf16().collect(),
                )]),
                Environment::default(),
            );
            vm.observe_nodes = observed;
            let mut t = vm.start("main", MonoRandom::new(9), 0., 0).unwrap();
            let error = vm.step(&mut t, 199., &mut Observer::default()).unwrap_err();
            assert_eq!(t.stack.last(), Some(&Value::Number(42.)));
            (error.key, t.stack, t.active.current, t.op_count)
        };
        assert_eq!(run(false), run(true));
    }
    #[test]
    fn every_literal_branch_reports_the_native_achievement() {
        let mut vm = Vm::new(
            BTreeMap::from([("main".into(), "if True:\n    pass\nif False:\n    pass\nwhile False:\n    pass\nwhile True:\n    break\n".encode_utf16().collect())]),
            Environment::default(),
        );
        vm.observe_nodes = true;
        let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
        let mut host = Observer::default();
        vm.step(&mut thread, 199.0, &mut host).unwrap();
        assert_eq!(host.achievements, vec!["INFINITE_LOOP"; 4]);
    }
    #[test]
    fn invalid_function_arity_does_not_enter_the_function() {
        let mut vm = Vm::new(
            BTreeMap::from([(
                "main".into(),
                "def f(a):\n    return a\nf(1, 2)\n"
                    .encode_utf16()
                    .collect(),
            )]),
            Environment::default(),
        );
        vm.observe_nodes = true;
        let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
        let mut host = Observer::default();
        let error = vm.step(&mut thread, 199.0, &mut host).unwrap_err();
        assert_eq!(error.key, "error_wrong_number_args");
        assert!(host.events.iter().all(|e| !matches!(
            vm.codes[e.location.module as usize].program.nodes[e.location.node].form,
            Form::Function { .. }
        )));
    }
    /// The leaderboard budget charges each module's tree once, failing exactly
    /// when the modules loaded so far exceed it.
    #[test]
    fn leaderboard_budget_fails_exactly_past_the_tree_size() {
        let main = "import child
x = 1
for i in range(3):
    x = x + child.value
";
        // The test host serves `child` with this source.
        let child = "value = 5
";
        let size = |source: &str| {
            let units: Vec<u16> = source.encode_utf16().collect();
            crate::parse::parse(&units, &Environment::default())
                .unwrap()
                .tree_size
        };
        let (main_size, child_size) = (size(main), size(child));
        assert!(main_size > 1 && child_size > 1);
        let run = |budget: usize| {
            let mut vm = Vm::new(
                BTreeMap::from([("main".into(), main.encode_utf16().collect())]),
                Environment::default(),
            );
            vm.set_leaderboard_node_limit(Some(budget));
            let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
            if let Some(error) = thread.error.take() {
                return Some(error.key);
            }
            let mut host = Observer::default();
            match vm.step(&mut thread, 1e6, &mut host) {
                Err(error) => Some(error.key),
                Ok(()) => None,
            }
        };
        assert_eq!(run(main_size + child_size), None);
        assert_eq!(
            run(main_size + child_size - 1),
            Some(LEADERBOARD_CODE_TOO_LARGE)
        );
        assert_eq!(run(main_size), Some(LEADERBOARD_CODE_TOO_LARGE));
        assert_eq!(run(main_size - 1), Some(LEADERBOARD_CODE_TOO_LARGE));
    }
    #[derive(Default)]
    struct Observer {
        output: Vec<Vec<u16>>,
        events: Vec<VmEvent>,
        pause: bool,
        pause_after_yield: bool,
        native_yield: u8,
        tap_ops: Option<f64>,
        draws: usize,
        imports: usize,
        achievements: Vec<String>,
    }
    impl Collation for Observer {
        fn compare(&self, a: &[u16], b: &[u16]) -> Result<i32> {
            Ok(a.cmp(b) as i32)
        }
    }
    impl ValueFormatter for Observer {
        fn number(&self, v: f64) -> Result<Vec<u16>> {
            Ok(v.to_string().encode_utf16().collect())
        }
        fn general_number(&self, v: f64) -> Result<Vec<u16>> {
            self.number(v)
        }
        fn resource(&self, _: u8, _: u32) -> Result<Vec<u16>> {
            Err(ValueError::new("unused_resource"))
        }
    }
    impl Host for Observer {
        fn achievement(&mut self, key: &str) -> Result<()> {
            self.achievements.push(key.into());
            Ok(())
        }
        fn tap_charge(&mut self, _: usize) -> Result<Option<f64>> {
            Ok(self.tap_ops)
        }
        fn resource_value(&self, _: &str, _: &str, _: &mut Heap) -> Result<Value> {
            Err(ValueError::new("unused_resource"))
        }
        fn constant_bag(&self, _: &str, _: &mut Heap) -> Result<Value> {
            Err(ValueError::new("unused_bag"))
        }
        fn pow(&self, a: f64, b: f64) -> Result<f64> {
            Ok(crate::exact_math::pow(a, b))
        }
        fn output(&mut self, text: &[u16]) -> Result<()> {
            self.output.push(text.to_vec());
            Ok(())
        }
        fn script_random(&mut self, thread: &mut Thread) -> Result<f64> {
            assert!(thread.external_random);
            self.draws += 1;
            Ok(0.25)
        }
        fn resolve_module(&mut self, name: &str) -> Result<Option<Vec<u16>>> {
            assert_eq!(name, "child");
            self.imports += 1;
            Ok(Some("value = 5\n".encode_utf16().collect()))
        }
        fn observe(&mut self, event: VmEvent) -> Result<ObserverControl> {
            self.events.push(event);
            Ok(if std::mem::take(&mut self.pause) {
                ObserverControl::Pause
            } else if std::mem::take(&mut self.pause_after_yield) {
                ObserverControl::PauseAfterYield
            } else if self.native_yield != 0 {
                if std::mem::take(&mut self.native_yield) == 2 {
                    ObserverControl::NativeBreakpointAfterYield
                } else {
                    ObserverControl::NativeStepAfterYield
                }
            } else {
                ObserverControl::Continue
            })
        }
    }
    #[test]
    fn native_tap_is_immediate_and_retains_the_argument_sequence() {
        let mut vm = Vm::new(
            BTreeMap::from([("main".into(), "tap()\n".encode_utf16().collect())]),
            Environment::default(),
        );
        vm.observe_nodes = true;
        let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
        let mut host = Observer {
            tap_ops: Some(3.25),
            ..Default::default()
        };
        vm.step(&mut thread, 0.0, &mut host).unwrap();
        assert_eq!(thread.op_count, 3.25);
        assert!(thread.request.is_none());
        assert!(
            matches!(vm.heap.get(thread.active.value), Some(Object::Sequence(values)) if values.is_empty())
        );
    }
    #[test]
    fn native_debugger_yields_resume_after_charge_without_replaying_entry() {
        for control in [1, 2] {
            let mut vm = Vm::new(
                BTreeMap::from([(
                    "main".into(),
                    "x = 2 + 3\nquick_print(x)\n".encode_utf16().collect(),
                )]),
                Environment::default(),
            );
            vm.observe_nodes = true;
            let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
            let mut host = Observer {
                native_yield: control,
                ..Default::default()
            };
            vm.step(&mut thread, 199.0, &mut host).unwrap();
            assert_eq!(thread.native_debug_yield, control);
            assert!(!thread.observer_paused);
            assert_eq!(thread.op_count.to_bits(), 1.0_f64.to_bits());
            let first = host.events[0];
            vm.step(&mut thread, 199.0, &mut host).unwrap();
            assert_eq!(thread.native_debug_yield, 0);
            assert_eq!(host.output, vec![vec![u16::from(b'5')]]);
            assert_eq!(
                host.events
                    .iter()
                    .filter(|e| e.kind == first.kind && e.location == first.location)
                    .count(),
                1
            );
        }
    }
    #[test]
    fn observer_yield_stop_keeps_the_native_charge_before_pausing() {
        let mut vm = Vm::new(
            BTreeMap::from([(
                "main".into(),
                "x = 2 + 3\nx = 3 + 4\n".encode_utf16().collect(),
            )]),
            Environment::default(),
        );
        vm.observe_nodes = true;
        let mut thread = vm.start("main", MonoRandom::new(9), 0.0, 0).unwrap();
        let mut host = Observer {
            pause_after_yield: true,
            ..Default::default()
        };
        vm.step(&mut thread, 199.0, &mut host).unwrap();
        assert!(thread.observer_paused);
        assert_eq!(thread.op_count.to_bits(), 1.0f64.to_bits());
        assert!(!thread.observer_stop_at_yield);
        vm.step(&mut thread, 199.0, &mut host).unwrap();
        assert!(!thread.observer_paused);
        assert_eq!(thread.op_count.to_bits(), 2.0f64.to_bits());
    }
    #[test]
    fn observer_pause_rng_and_lazy_import_preserve_operations_and_outputs() {
        let source = "import child\nquick_print(random())\nquick_print(child.value)\n";
        let execute = |observed| {
            let mut vm = Vm::new(
                BTreeMap::from([("entry".into(), source.encode_utf16().collect())]),
                Environment::default(),
            );
            vm.observe_nodes = observed;
            let mut t = vm.start("entry", MonoRandom::new(9), 0.0, 0).unwrap();
            t.external_random = true;
            let rng = t.random.snapshot();
            let mut host = Observer {
                pause: observed,
                ..Default::default()
            };
            vm.step(&mut t, 199.0, &mut host).unwrap();
            if observed {
                assert!(t.observer_paused);
                assert_eq!(t.op_count.to_bits(), 0.0f64.to_bits());
                assert_eq!(host.imports, 0);
            }
            for _ in 0..100 {
                if t.request.is_some() {
                    break;
                }
                let target = t.op_count + 199.0;
                vm.step(&mut t, target, &mut host).unwrap();
            }
            assert_eq!(t.request.as_ref().unwrap().code, ast::builtin::TERMINATED);
            assert_eq!(host.imports, 1);
            assert_eq!(host.draws, 1);
            assert_eq!(
                t.random.snapshot(),
                rng,
                "external mode touched unused owned RNG"
            );
            if observed {
                assert!(
                    host.events
                        .iter()
                        .all(|e| vm.valid_location(e.location) && e.end >= e.start)
                );
            }
            (t.op_count.to_bits(), host.output)
        };
        assert_eq!(execute(false), execute(true));
    }
    #[test]
    fn deferred_function_bodies_keep_slots_and_observed_closure_behavior() {
        let source = "def unused(arg):\n\tlocal = arg\n\treturn local\ndef outer(b, a=2):\n\tfrom child import value\n\tdef inner(p):\n\t\treturn a + b + p + value\n\treturn inner\nf = outer(3)\nquick_print(f(4))\n";
        let run = |defer| {
            let mut vm = Vm::new(
                BTreeMap::from([("entry".into(), source.encode_utf16().collect())]),
                Environment::default(),
            );
            vm.observe_nodes = true;
            vm.defer_functions = defer;
            let mut thread = vm.start("entry", MonoRandom::new(1), 0.0, 0).unwrap();
            let module = vm.loaded["entry"];
            let unused = vm.codes[module as usize]
                .program
                .function("unused")
                .unwrap()
                .node;
            let outer = vm.codes[module as usize]
                .program
                .function("outer")
                .unwrap()
                .node;
            assert_eq!(
                vm.function_locals_v1(Location {
                    module,
                    node: unused
                })
                .unwrap(),
                ["arg", "local"]
            );
            assert_eq!(
                vm.codes[module as usize]
                    .compiled
                    .function_is_compiled(outer),
                !defer
            );
            let mut host = Observer::default();
            for _ in 0..100 {
                if thread.request.is_some() {
                    break;
                }
                let target = thread.op_count + 199.0;
                vm.step(&mut thread, target, &mut host).unwrap();
            }
            assert_eq!(
                thread.request.as_ref().unwrap().code,
                ast::builtin::TERMINATED
            );
            assert_eq!(host.output, ["14".encode_utf16().collect::<Vec<_>>()]);
            assert_eq!(host.imports, 1);
            assert_eq!(
                vm.codes[module as usize]
                    .compiled
                    .function_is_compiled(unused),
                !defer
            );
            assert!(
                vm.codes[module as usize]
                    .compiled
                    .function_is_compiled(outer)
            );
            (
                thread.op_count.to_bits(),
                host.events
                    .into_iter()
                    .map(|e| {
                        (
                            e.kind as u8,
                            e.code_identity,
                            e.location.node,
                            e.depth,
                            e.start,
                            e.end,
                            e.op_count.to_bits(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn safe_scope_and_code_identity_import_are_validated() {
        let mut vm = Vm::new(
            BTreeMap::from([(
                "entry".into(),
                "def f():\n\treturn 1\n".encode_utf16().collect(),
            )]),
            Environment::default(),
        );
        let t = vm.start("entry", MonoRandom::new(1), 0.0, 0).unwrap();
        let module = vm.loaded["entry"];
        let copy = vm.copy_code_instance_v1(module).unwrap();
        assert_ne!(copy, module);
        assert_eq!(vm.code_state_v1(copy).unwrap().origin, module);
        let before = vm.code_state_v1(module).unwrap();
        let mut invalid = before.clone();
        invalid.seen.clear();
        assert!(vm.import_code_state_v1(module, invalid).is_err());
        vm.import_code_state_v1(module, before).unwrap();
        let scope = vm.allocate_scope_v1();
        let mut state = vm.scope_snapshot_v1(t.active.globals).unwrap();
        state.parent = Some(t.active.globals);
        vm.import_scope_v1(scope, state).unwrap();
        let mut cycle = vm.scope_snapshot_v1(t.active.globals).unwrap();
        cycle.parent = Some(scope);
        assert!(vm.import_scope_v1(t.active.globals, cycle).is_err());
        assert!(
            vm.scope_snapshot_v1(t.active.globals)
                .unwrap()
                .parent
                .is_none()
        );
    }
}
