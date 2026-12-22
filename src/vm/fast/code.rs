//! Register code for the fast engine, lowered straight from the syntax tree.
//!
//! Locals and temporaries are registers in a per-drone window, constants live
//! in a pool, and most instructions name their operands and destination. The
//! original charges operations and yields at fixed points; an instruction
//! performs the charges of everything it stands for, in the original order.
//!
//! Three things the reference interpreter tracks have no instructions here,
//! because nothing a finished run reports can depend on them:
//!
//! * the current node and the accumulator between instructions;
//! * the values of statements;
//! * zero-operation charges, except while a drone's counter equals the step
//!   target. `Unit::zeros` counts those after each instruction, and the
//!   `EDGE` build of the interpreter adds them to the fairness limit.
//!
//! Whatever is rare or can only fail lowers to `Op::Abort`: the run is
//! discarded and the reference interpreter repeats the seed.
use super::super::compile::Operator;
use super::super::memory::Use;
use super::super::*;
use super::fuse;
use crate::ast::{Form, Id, Literal, Word};
use crate::fxhash::FxHashMap;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

/// Set on an operand that names a constant rather than a register.
pub(super) const CONSTANT: u16 = 1 << 15;
/// Set on an attribute name that is a local where it is used, so it only
/// works as a member of a module.
pub(super) const SHADOWED: u16 = 1 << 15;
/// Static flags of a callee or module operand known when lowering. Any other
/// value names the register holding the flag.
pub(super) const DYNAMIC: u16 = u16::MAX;
pub(super) const UNKNOWN: u16 = u16::MAX - 1;
/// Registers one frame may use.
const REGISTERS: u16 = 30_000;
/// Longer literals build a sequence instead of using registers.
const SPREAD: usize = 48;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Collect {
    List,
    Tuple,
    Dict,
    Set,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    Abort,
    /// Carries zero charges after a join.
    Nop,
    /// These features must be unlocked.
    Require {
        features: u16,
    },
    /// A builtin's name is rebound: stop assuming the original function.
    Rebind {
        code: u8,
    },
    Yield {
        count: u16,
    },
    /// Charges one operation.
    Pass,
    /// Charges `count` times one operation, then continues at `target`.
    Charge {
        count: u8,
        target: u32,
    },
    Jump {
        target: u32,
    },
    /// The end of a `while` body: one yield.
    Repeat,
    Move {
        to: u16,
        from: u16,
    },
    /// Fails when the register is unassigned.
    Check {
        register: u16,
    },
    LoadGlobal {
        to: u16,
        name: u16,
    },
    /// Also writes the binding's static flag to the next register.
    LoadGlobalFlag {
        to: u16,
        name: u16,
    },
    StoreGlobal {
        name: u16,
        from: u16,
    },
    MoveGlobal {
        to: u16,
        from: u16,
    },
    LoadScope {
        to: u16,
        hops: u16,
        slot: u16,
    },
    LoadScopeFlag {
        to: u16,
        hops: u16,
        slot: u16,
    },
    StoreScope {
        hops: u16,
        slot: u16,
        from: u16,
    },
    /// A text or resource-bag literal, made once per run.
    Lazy {
        to: u16,
        slot: u32,
        node: u32,
    },
    Add {
        to: u16,
        left: u16,
        right: u16,
    },
    Sub {
        to: u16,
        left: u16,
        right: u16,
    },
    Mul {
        to: u16,
        left: u16,
        right: u16,
    },
    Mod {
        to: u16,
        left: u16,
        right: u16,
    },
    Floor {
        to: u16,
        left: u16,
        right: u16,
    },
    Binary {
        op: Operator,
        to: u16,
        left: u16,
        right: u16,
    },
    /// Augmented assignment on a value already loaded.
    Update {
        op: Operator,
        to: u16,
        left: u16,
        right: u16,
    },
    Negate {
        to: u16,
        from: u16,
    },
    Plus {
        to: u16,
        from: u16,
    },
    Not {
        to: u16,
        from: u16,
    },
    Compare {
        op: Operator,
        to: u16,
        left: u16,
        right: u16,
    },
    CompareChain {
        to: u16,
        base: u16,
        count: u16,
        operators: u32,
    },
    /// Compares, then charges `then_charges` or `else_charges` ones and jumps.
    CompareJump {
        op: Operator,
        then_charges: u8,
        else_charges: u8,
        left: u16,
        right: u16,
        then: u32,
        otherwise: u32,
    },
    TestJump {
        then_charges: u8,
        else_charges: u8,
        from: u16,
        then: u32,
        otherwise: u32,
    },
    /// The left side of `and`/`or` used as a value: it decides the result,
    /// or evaluation continues with the right side.
    Decide {
        and: bool,
        to: u16,
        from: u16,
        end: u32,
    },
    Build {
        kind: Collect,
        to: u16,
        base: u16,
        count: u16,
        node: u32,
    },
    /// A list or tuple of constants.
    BuildConstant {
        tuple: bool,
        to: u16,
        template: u32,
        node: u32,
    },
    SequenceBegin {
        to: u16,
        capacity: u32,
    },
    SequencePush {
        sequence: u16,
        from: u16,
    },
    BuildSequence {
        kind: Collect,
        to: u16,
        sequence: u16,
        node: u32,
    },
    Index {
        to: u16,
        object: u16,
        key: u16,
    },
    Slice {
        to: u16,
        object: u16,
        base: u16,
        count: u16,
    },
    SetIndex {
        object: u16,
        key: u16,
        from: u16,
    },
    UpdateIndex {
        op: Operator,
        object: u16,
        key: u16,
        from: u16,
    },
    /// `object.member`; `to + 1` receives the flag when `flagged`.
    Attribute {
        flagged: bool,
        to: u16,
        object: u16,
        member: u16,
        flag: u16,
    },
    SetAttribute {
        object: u16,
        member: u16,
        from: u16,
        flag: u16,
    },
    UpdateAttribute {
        op: Operator,
        object: u16,
        member: u16,
        from: u16,
        flag: u16,
    },
    /// `object.member` as a callee: function, flag and receiver registers.
    Method {
        base: u16,
        object: u16,
        member: u16,
        flag: u16,
    },
    /// Calls the function in `base` with `count` arguments from `base + 3`.
    /// `base + 1` holds its flag and `base + 2` a receiver or `Null`.
    Call {
        base: u16,
        count: u16,
        to: u16,
    },
    CallGlobal {
        name: u16,
        base: u16,
        count: u16,
        to: u16,
    },
    /// An original builtin with at most two arguments. `late` marks arguments
    /// that run script code, which could rebind the name after it was read.
    Builtin {
        code: u8,
        count: u8,
        late: bool,
        to: u16,
        name: u16,
        first: u16,
        second: u16,
    },
    /// The static flag of a builtin's name. Fails when it names anything else.
    BuiltinFlag {
        code: u8,
        to: u16,
        name: u16,
    },
    BuiltinMany {
        code: u8,
        late: bool,
        to: u16,
        name: u16,
        base: u16,
        count: u16,
    },
    /// `for` over the original `range` with its arguments in registers.
    ForRange {
        count: u8,
        late: bool,
        name: u16,
        base: u16,
    },
    For {
        from: u16,
    },
    Next {
        to: u16,
        exit: u32,
    },
    /// `Next`, then unpacks two elements.
    NextPair {
        first: u16,
        second: u16,
        exit: u32,
    },
    /// `break` or `continue`: one zero charge. `leave` abandons the
    /// innermost iterator.
    Break {
        leave: bool,
        target: u32,
    },
    Unpack {
        from: u16,
        base: u16,
        count: u16,
    },
    UnpackPair {
        from: u16,
        first: u16,
        second: u16,
    },
    DefineGlobal {
        stable: bool,
        name: u16,
        function: u32,
    },
    DefineScope {
        stable: bool,
        slot: u16,
        name: u16,
        function: u32,
    },
    Return {
        from: u16,
    },
    /// The end of a function body.
    End,
    Import {
        site: u16,
        index: u16,
    },
    /// The end of a module.
    RootEnd,
    /// Every unit's last instruction, where a drone reports its end.
    Terminate,

    // Joined instructions (see `fuse`).
    /// `Move` to consecutive registers.
    Move2 {
        to: u16,
        a: u16,
        b: u16,
    },
    Move3 {
        to: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    /// `Move` and `ForRange` with one argument.
    ForCount {
        name: u16,
        from: u16,
    },
    /// `LoadGlobal` and `CompareJump`.
    CompareGlobal {
        op: Operator,
        then_charges: u8,
        else_charges: u8,
        name: u16,
        other: u16,
        then: u32,
        otherwise: u32,
    },
    /// `LoadGlobal` and `TestJump`.
    TestGlobal {
        then_charges: u8,
        else_charges: u8,
        name: u16,
        then: u32,
        otherwise: u32,
    },
    /// `LoadGlobal` and `Index`.
    IndexGlobal {
        to: u16,
        name: u16,
        key: u16,
    },
    MoveGlobal2 {
        to: u16,
        from: u16,
        next: u16,
        other: u16,
    },
    StoreGlobal2 {
        name: u16,
        from: u16,
        next: u16,
        other: u16,
    },
    /// `Repeat` and `Jump`.
    RepeatFrom {
        target: u32,
    },
    /// `Jump` to the `Next` before `body`, whose exit follows this.
    NextAgain {
        to: u16,
        body: u32,
    },
    NextPairAgain {
        first: u16,
        second: u16,
        body: u32,
    },
}

/// A module-level name, or the member of an attribute.
pub(super) struct GlobalName {
    pub symbol: u32,
    /// Position the symbol last had in a namespace.
    pub hint: Cell<u32>,
}

/// Where an import binds a name.
#[derive(Clone, Copy)]
pub(super) enum Target {
    Global,
    /// Value and flag registers.
    Register(u16, u16),
    Scope(u16),
    /// Not a local of the importing function.
    Missing,
}
pub(super) struct ImportSite {
    pub node: u32,
    /// Where each bound name goes, in order; empty for `from m import *`.
    pub targets: Vec<Target>,
}

/// One function body or module root. What a call reads is in front, in the
/// cache line of the reference counts.
#[repr(C)]
pub(super) struct Unit {
    pub parameters: u16,
    /// Registers of the whole frame.
    pub size: u16,
    /// Parents between the scope a frame resolves outer names in and its
    /// module's scope.
    pub hops: u16,
    /// Yields of `global` statements that start the body.
    pub yields: u16,
    /// Tells the units of a module apart.
    pub number: u32,
    /// Calls with all arguments have nothing to prepare but the frame.
    pub plain: bool,
    /// Locals live in a scope that nested functions can keep.
    pub captures: bool,
    pub checked: bool,
    /// A module body rather than a function.
    pub root: bool,
    pub ops: Box<[Op]>,
    pub constants: Box<[Value]>,
    pub names: Box<[GlobalName]>,
    /// Zero-operation charges after each instruction.
    pub zeros: Box<[u8]>,
    /// Registers that must start unassigned.
    pub cleared: Box<[u16]>,
    pub rare: Box<Rare>,
}
/// What few instructions and calls need.
#[derive(Default)]
pub(super) struct Rare {
    pub operators: Box<[Operator]>,
    pub templates: Box<[Box<[Value]>]>,
    pub imports: Box<[ImportSite]>,
    /// Values of missing trailing arguments. `None` needs the reference.
    pub defaults: Box<[Option<Value>]>,
    /// Slots of the scope of a unit that captures, and the slot of each
    /// parameter.
    pub slots: u16,
    pub parameter_slots: Box<[u16]>,
    /// Features the body uses. A checked unit tests them as it runs; any
    /// other unit needs all of them unlocked.
    pub features: u16,
}

#[derive(Default)]
struct Versions {
    lean: OnceCell<Rc<Unit>>,
    checked: OnceCell<Rc<Unit>>,
}
/// Lowered code of one parsed program, shared by every run that uses it.
pub(in crate::vm) struct ProgramCode {
    /// By function number.
    functions: Vec<Versions>,
    root: Versions,
    scratch: RefCell<Scratch>,
    /// Text and bag literals numbered so far.
    lazies: Cell<u32>,
    uses: OnceCell<ModuleUses>,
}
/// The module-level names each function can read, with those of the functions
/// inside it, and every name read as an attribute.
pub(super) struct ModuleUses {
    pub functions: Vec<Rc<[Use]>>,
    pub members: Vec<u32>,
    /// The names of all functions, one function after the other.
    pub order: Vec<u32>,
}

impl ProgramCode {
    pub(in crate::vm) fn new(program: &Program) -> Self {
        Self {
            functions: program
                .functions
                .iter()
                .map(|_| Versions::default())
                .collect(),
            root: Versions::default(),
            scratch: RefCell::default(),
            lazies: Cell::new(0),
            uses: OnceCell::new(),
        }
    }
    pub(super) fn uses(&self, program: &Program, heap: &mut Heap) -> &ModuleUses {
        self.uses.get_or_init(|| {
            let mut functions = vec![BTreeSet::new(); self.functions.len()];
            let mut members = BTreeSet::new();
            let mut scratch = self.scratch.borrow_mut();
            let mut order = vec![];
            let mut pending = vec![(program.root, None)];
            while let Some((id, function)) = pending.pop() {
                let node = &program.nodes[id];
                let mut inner = function;
                // The functions around the node, the innermost first.
                let around = || {
                    let outer = |number: &u32| program.functions[*number as usize].parent;
                    std::iter::successors(function, outer)
                };
                let mut read = |symbol: u32| {
                    for number in around() {
                        if functions[number as usize].insert(symbol) {
                            order.push(symbol);
                        }
                    }
                };
                match node.form {
                    Form::Name(name) => {
                        if around().all(|number| program.local(number, name).is_none()) {
                            read(scratch.symbol(program, name, heap));
                        }
                    }
                    Form::Import(import) => {
                        let import = &program.imports[import as usize];
                        for name in import.modules.iter().chain(&import.variables) {
                            let local = |number| {
                                let locals = &program.functions[number as usize].locals;
                                locals.iter().any(|local| program.words[*local] == **name)
                            };
                            if !around().any(local) {
                                read(heap.symbol(name));
                            }
                        }
                    }
                    Form::Function(number) => inner = Some(number),
                    Form::For { pattern } => pending.push((pattern, function)),
                    Form::Binary { op, .. } if op == ast::Op::DOT => {
                        if let Some(Form::Name(name)) = program
                            .children(node)
                            .get(1)
                            .map(|id| program.nodes[*id].form)
                        {
                            members.insert(scratch.symbol(program, name, heap));
                        }
                    }
                    _ => {}
                }
                pending.extend(program.children(node).iter().map(|child| (*child, inner)));
            }
            ModuleUses {
                functions: functions
                    .into_iter()
                    .map(|symbols| {
                        symbols
                            .into_iter()
                            .map(|symbol| Use {
                                symbol,
                                hint: Cell::new(0),
                            })
                            .collect()
                    })
                    .collect(),
                members: members.into_iter().collect(),
                order,
            }
        })
    }
    /// The code of the function at `node`, or of the module root.
    pub(super) fn unit<H: Host>(
        &self,
        program: &Program,
        node: Option<Id>,
        unlocked: u16,
        heap: &mut Heap,
        host: &H,
    ) -> Option<Rc<Unit>> {
        let (versions, number) = match node {
            None => (&self.root, None),
            Some(node) => {
                let Form::Function(number) = program.nodes[node].form else {
                    return None;
                };
                (&self.functions[number as usize], Some(number))
            }
        };
        let lean = versions
            .lean
            .get_or_init(|| Rc::new(Lower::run(self, program, number, false, heap, host)));
        if lean.rare.features & !unlocked == 0 {
            return Some(Rc::clone(lean));
        }
        let checked = versions
            .checked
            .get_or_init(|| Rc::new(Lower::run(self, program, number, true, heap, host)));
        Some(Rc::clone(checked))
    }
}

/// A construct the fast engine leaves to the reference interpreter.
struct Unsupported;
type Lowered<T> = std::result::Result<T, Unsupported>;

#[derive(Clone, Copy)]
struct Label(u32);
/// A jump target and the unit charges on the way.
#[derive(Clone, Copy)]
struct Exit {
    label: Label,
    charges: u8,
}
impl Exit {
    fn more(self) -> Lowered<Self> {
        Ok(Self {
            label: self.label,
            charges: self.charges.checked_add(1).ok_or(Unsupported)?,
        })
    }
}

#[derive(Clone, Copy)]
enum Place {
    /// A register, and the one holding its static flag if it has one.
    Register(u16, Option<u16>),
    /// Enclosing function scope: hops and slot.
    Scope(u16, u16),
    Global(u16),
}

struct Loop {
    next: Label,
    end: Label,
    /// `break` abandons the iterator of a `for`.
    iterates: bool,
}

/// What lowering a unit knows of a name, unless an earlier one left it.
#[derive(Clone, Copy, Default)]
struct Known {
    /// The unit it is a local of, that has its value in a register.
    local: u32,
    register: u16,
    flag: Option<u16>,
    /// The unit whose `names` have it, and where.
    global: u32,
    name: u16,
    /// Its symbol plus one.
    symbol: u32,
}
/// Memory for lowering one unit after the other.
#[derive(Default)]
struct Scratch {
    /// By number of the name.
    words: Vec<Known>,
    /// Units lowered so far.
    units: u32,
    ops: Vec<Op>,
    zeros: Vec<u8>,
    labels: Vec<u32>,
    constant_numbers: FxHashMap<u64, u16>,
}
impl Scratch {
    fn symbol(&mut self, program: &Program, name: Word, heap: &mut Heap) -> u32 {
        if self.words.is_empty() {
            self.words.resize(program.words.count(), Known::default());
        }
        let known = &mut self.words[name.index()].symbol;
        if *known == 0 {
            *known = heap.symbol(&program.words[name]) + 1;
        }
        *known - 1
    }
}

struct Lower<'a, H> {
    code: &'a ProgramCode,
    program: &'a Program,
    heap: &'a mut Heap,
    host: &'a H,
    function: Option<u32>,
    captures: bool,
    checked: bool,
    ops: Vec<Op>,
    zeros: Vec<u8>,
    constants: Vec<Value>,
    names: Vec<GlobalName>,
    scratch: Scratch,
    operators: Vec<Operator>,
    templates: Vec<Box<[Value]>>,
    imports: Vec<ImportSite>,
    /// The first register that is not a local.
    locals: u16,
    cleared: BTreeSet<u16>,
    /// Registers of locals known to hold a value here.
    assigned: Vec<u64>,
    /// Statements after a jump out of the block never run.
    dead: bool,
    next: u16,
    size: u16,
    labels: Vec<u32>,
    /// Whether the current position is a jump target.
    joined: bool,
    loops: Vec<Loop>,
    features: u16,
    required: u16,
    depth: u32,
}

fn feature_of(program: &Program, form: &Form) -> u8 {
    match form {
        Form::Binary { op, .. } if *op != ast::Op::DOT => 1,
        Form::Unary(_) | Form::Comparison(_) => 1,
        Form::List => 2,
        Form::Dict => 3,
        Form::Set => 4,
        Form::Assignment(_) => 5,
        Form::For { .. } => 6,
        Form::If => 7,
        Form::While => 8,
        Form::Definition { .. } => 9,
        Form::Import(import) if program.imports[*import as usize].modules != ["__builtins__"] => 10,
        _ => 0,
    }
}

impl<'a, H: Host> Lower<'a, H> {
    fn run(
        code: &'a ProgramCode,
        program: &'a Program,
        function: Option<u32>,
        checked: bool,
        heap: &'a mut Heap,
        host: &'a H,
    ) -> Unit {
        let captures = function.is_some_and(|number| program.functions[number as usize].nests);
        let mut scratch = code.scratch.take();
        if scratch.words.is_empty() {
            let count = program.words.count();
            scratch.words.resize(count, Known::default());
        }
        scratch.units += 1;
        scratch.constant_numbers.clear();
        let mut lower = Self {
            code,
            program,
            heap,
            host,
            function,
            captures,
            checked,
            ops: std::mem::take(&mut scratch.ops),
            zeros: std::mem::take(&mut scratch.zeros),
            labels: std::mem::take(&mut scratch.labels),
            scratch,
            constants: vec![],
            names: vec![],
            operators: vec![],
            templates: vec![],
            imports: vec![],
            locals: 0,
            cleared: BTreeSet::new(),
            assigned: vec![],
            dead: false,
            next: 0,
            size: 0,
            joined: false,
            loops: vec![],
            features: 0,
            required: 0,
            depth: 0,
        };
        let mut unit = lower.body().unwrap_or_else(|Unsupported| Unit {
            parameters: 0,
            size: 4,
            hops: 0,
            yields: 0,
            number: 0,
            plain: true,
            captures: false,
            checked: false,
            root: function.is_none(),
            // Entering the body aborts, whatever it is.
            ops: Box::new([Op::Abort, Op::Terminate]),
            constants: Box::default(),
            names: Box::default(),
            zeros: Box::new([0, 0]),
            cleared: Box::default(),
            rare: Box::default(),
        });
        unit.checked = checked;
        unit.number = function.map_or(0, |number| number + 1);
        let mut scratch = lower.scratch;
        (scratch.ops, scratch.zeros, scratch.labels) = (lower.ops, lower.zeros, lower.labels);
        scratch.ops.clear();
        scratch.zeros.clear();
        scratch.labels.clear();
        code.scratch.replace(scratch);
        unit
    }
    fn body(&mut self) -> Lowered<Unit> {
        let program = self.program;
        if program.deep {
            return Err(Unsupported);
        }
        let mut parameters = 0;
        let mut defaults = vec![];
        let mut parameter_slots = vec![];
        let mut slots = 0;
        let mut hops = 0;
        let mut yields = 0;
        if let Some(number) = self.function {
            let function = &program.functions[number as usize];
            let node = &program.nodes[function.node];
            let (names, locals) = (&function.parameters, &function.locals);
            // The scope a frame resolves outer names in is its own when nested
            // functions can keep it, and its parent's otherwise.
            hops = u16::from(self.captures);
            let mut parent = function.parent;
            while let Some(number) = parent {
                hops += 1;
                parent = program.functions[number as usize].parent;
            }
            parameters = u16::try_from(names.len()).map_err(|_| Unsupported)?;
            let mut distinct = names.to_vec();
            distinct.sort_unstable_by_key(|name| name.index());
            distinct.dedup();
            if distinct.len() != names.len() || locals.len() > usize::from(REGISTERS) / 2 {
                return Err(Unsupported);
            }
            if self.captures {
                slots = locals.len() as u16;
                for name in names {
                    let slot = program.local(number, *name);
                    parameter_slots.push(slot.ok_or(Unsupported)? as u16);
                }
                self.next = parameters;
            } else {
                let units = self.scratch.units;
                for name in names.iter().chain(locals) {
                    let known = &mut self.scratch.words[name.index()];
                    if known.local != units {
                        (known.local, known.register, known.flag) = (units, self.next, None);
                        self.next += 1;
                    }
                }
                self.assigned = vec![0; usize::from(self.next).div_ceil(64)];
                for register in 0..parameters {
                    self.assign(register);
                }
                let mut imported = BTreeSet::new();
                if function.imports {
                    self.imported_names(number, program.children(node)[0], &mut imported);
                }
                for position in imported {
                    let flag = self.next;
                    self.next += 1;
                    self.scratch.words[locals[position].index()].flag = Some(flag);
                    self.cleared.insert(flag);
                }
            }
            self.locals = self.next;
            self.size = self.next;
            for default in &program.children(node)[1..] {
                let value = self.default(*default);
                defaults.push(value);
            }
            let mut statements = program.children(&program.nodes[program.children(node)[0]]);
            while let [first, rest @ ..] = statements
                && matches!(program.nodes[*first].form, Form::Global)
                && yields < 900
            {
                yields += 1;
                statements = rest;
            }
            for &statement in statements {
                self.statement(statement)?;
            }
            self.emit(Op::End);
        } else {
            self.statements(program.root)?;
            self.emit(Op::RootEnd);
        }
        self.emit(Op::Terminate);
        self.resolve();
        Ok(Unit {
            parameters,
            size: self.size + 4,
            hops,
            yields,
            number: 0,
            plain: self.cleared.is_empty() && !self.captures && hops == 0,
            captures: self.captures,
            checked: false,
            root: self.function.is_none(),
            ops: self.ops[..].into(),
            constants: std::mem::take(&mut self.constants).into(),
            names: std::mem::take(&mut self.names).into(),
            zeros: self.zeros[..].into(),
            cleared: self.cleared.iter().copied().collect(),
            rare: Box::new(Rare {
                operators: std::mem::take(&mut self.operators).into(),
                templates: std::mem::take(&mut self.templates).into(),
                imports: std::mem::take(&mut self.imports).into(),
                defaults: defaults.into(),
                slots,
                parameter_slots: parameter_slots.into(),
                features: self.features,
            }),
        })
    }
    /// A default whose evaluation costs nothing and reads no variable.
    fn default(&mut self, id: Id) -> Option<Value> {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Bracket => self.default(self.program.children(node)[0]),
            _ => self.fixed(id),
        }
    }
    /// The value of a plain literal, or of a negative number.
    fn fixed(&mut self, id: Id) -> Option<Value> {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Literal(literal) => self.plain(literal),
            Form::Unary(op) if *op == *"-" => {
                let Form::Literal(Literal::Number(number)) =
                    self.program.nodes[self.program.children(node)[0]].form
                else {
                    return None;
                };
                self.features |= 1 << feature_of(self.program, &node.form);
                Some(Value::Number(-number.get()))
            }
            _ => None,
        }
    }
    /// The value of a literal that needs no heap object.
    fn plain(&mut self, literal: &Literal) -> Option<Value> {
        Some(match literal {
            Literal::Number(number) => Value::Number(number.get()),
            Literal::Bool(truth) => Value::Bool(*truth),
            Literal::None => Value::None,
            Literal::Direction(direction) => Value::Direction(*direction),
            Literal::Resource { bag, name } => {
                let bag = ast::BAGS[usize::from(*bag)];
                let name = &self.program.words[*name];
                self.host.resource_value(bag, name, self.heap).ok()?
            }
            Literal::Text(_) | Literal::Bag(_) => return None,
        })
    }
    /// Where locals bound by import statements of this body are among all.
    fn imported_names(&self, function: u32, id: Id, names: &mut BTreeSet<usize>) {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Import(import) => {
                let bound = &self.program.imports[*import as usize].bound;
                let local = |name: &Word| self.program.local(function, *name);
                names.extend(bound.iter().filter_map(local));
            }
            Form::Sequence | Form::If | Form::While | Form::For { .. } => {
                for child in self.program.children(node) {
                    self.imported_names(function, *child, names);
                }
            }
            _ => {}
        }
    }
    fn is_local(&self, name: Word) -> bool {
        self.function
            .is_some_and(|number| self.program.local(number, name).is_some())
    }

    fn emit(&mut self, op: Op) {
        self.ops.push(op);
        self.zeros.push(0);
        self.joined = false;
    }
    /// A zero-operation charge after the instruction just emitted.
    fn zero(&mut self) -> Lowered<()> {
        if self.joined || self.ops.is_empty() {
            self.emit(Op::Nop);
        }
        let last = self.zeros.last_mut().unwrap();
        *last = last.checked_add(1).ok_or(Unsupported)?;
        Ok(())
    }
    fn label(&mut self) -> Label {
        self.labels.push(u32::MAX);
        Label(self.labels.len() as u32 - 1)
    }
    fn bind(&mut self, label: Label) {
        self.labels[label.0 as usize] = self.ops.len() as u32;
        self.joined = true;
        self.required = 0;
    }
    /// Turns label numbers into instruction positions.
    fn resolve(&mut self) {
        let labels = &self.labels;
        for op in &mut self.ops {
            match op {
                Op::Charge { target, .. } | Op::Jump { target } | Op::Break { target, .. } => {
                    *target = labels[*target as usize];
                }
                Op::CompareJump {
                    then, otherwise, ..
                }
                | Op::TestJump {
                    then, otherwise, ..
                } => {
                    *then = labels[*then as usize];
                    *otherwise = labels[*otherwise as usize];
                }
                Op::Decide { end, .. } => *end = labels[*end as usize],
                Op::Next { exit, .. } | Op::NextPair { exit, .. } => {
                    *exit = labels[*exit as usize];
                }
                _ => {}
            }
        }
        fuse::thread(&mut self.ops);
        fuse::join(&mut self.ops, self.locals);
    }
    fn require(&mut self, form: &Form) {
        let feature = feature_of(self.program, form);
        if feature == 0 {
            return;
        }
        let bit = 1 << feature;
        self.features |= bit;
        if self.checked && self.required & bit == 0 {
            self.required |= bit;
            self.emit(Op::Require { features: bit });
        }
    }
    /// Unlocks can change while a drone waits for a call.
    fn called(&mut self) {
        self.required = 0;
    }
    fn temporary(&mut self) -> Lowered<u16> {
        self.temporaries(1)
    }
    fn temporaries(&mut self, count: usize) -> Lowered<u16> {
        let base = self.next;
        self.next = u16::try_from(usize::from(base) + count)
            .ok()
            .filter(|next| *next < REGISTERS)
            .ok_or(Unsupported)?;
        self.size = self.size.max(self.next);
        Ok(base)
    }
    fn constant(&mut self, value: Value) -> Lowered<u16> {
        if matches!(value.kind(), Is::Object(_) | Is::Unassigned) {
            return Err(Unsupported);
        }
        let key = value.word();
        let next = self.constants.len() as u16;
        let numbers = &mut self.scratch.constant_numbers;
        let number = *numbers.entry(key).or_insert(next);
        if number == next {
            if next >= CONSTANT - 8 {
                return Err(Unsupported);
            }
            self.constants.push(value);
        }
        Ok(CONSTANT | number)
    }
    fn name(&mut self, name: Word) -> Lowered<u16> {
        let units = self.scratch.units;
        let known = &mut self.scratch.words[name.index()];
        if known.global != units {
            let next = self.names.len() as u16;
            if next >= SHADOWED - 8 {
                return Err(Unsupported);
            }
            (known.global, known.name) = (units, next);
            self.names.push(GlobalName {
                symbol: self.scratch.symbol(self.program, name, self.heap),
                hint: Cell::new(0),
            });
        }
        Ok(self.scratch.words[name.index()].name)
    }
    fn place(&mut self, name: Word) -> Lowered<Place> {
        let mut hops = 0;
        let mut function = self.function;
        if let Some(number) = function
            && !self.captures
        {
            let known = &self.scratch.words[name.index()];
            if known.local == self.scratch.units {
                return Ok(Place::Register(known.register, known.flag));
            }
            function = self.program.functions[number as usize].parent;
        }
        while let Some(number) = function {
            if let Some(slot) = self.program.local(number, name) {
                let slot = u16::try_from(slot).map_err(|_| Unsupported)?;
                return Ok(Place::Scope(hops, slot));
            }
            hops += 1;
            function = self.program.functions[number as usize].parent;
        }
        Ok(Place::Global(self.name(name)?))
    }
    fn assign(&mut self, register: u16) {
        self.assigned[usize::from(register) / 64] |= 1 << (register % 64);
    }
    /// A local about to be read. It is tested unless every path here
    /// assigned it.
    fn read(&mut self, register: u16) {
        if self.assigned[usize::from(register) / 64] & (1 << (register % 64)) == 0 && !self.dead {
            self.cleared.insert(register);
            self.emit(Op::Check { register });
        }
    }

    fn statements(&mut self, id: Id) -> Lowered<()> {
        let program = self.program;
        if matches!(program.nodes[id].form, Form::Sequence) {
            for &child in program.children(&program.nodes[id]) {
                self.statement(child)?;
            }
            Ok(())
        } else {
            self.statement(id)
        }
    }
    fn statement(&mut self, id: Id) -> Lowered<()> {
        self.depth += 1;
        if self.depth > 400 {
            return Err(Unsupported);
        }
        let top = self.next;
        self.statement_here(id)?;
        self.next = top;
        self.depth -= 1;
        Ok(())
    }
    fn statement_here(&mut self, id: Id) -> Lowered<()> {
        let program = self.program;
        let node = &program.nodes[id];
        let form = &node.form;
        match form {
            Form::Assignment(op) => {
                self.require(form);
                self.assignment(program.children(node)[0], op, program.children(node)[1])
            }
            Form::If => {
                self.require(form);
                self.branch(
                    program.children(node)[0],
                    program.children(node)[1],
                    program.children(node).get(2).copied(),
                )
            }
            Form::While => {
                self.require(form);
                if program.children(node).len() > 2 {
                    return Err(Unsupported);
                }
                self.while_loop(form, program.children(node)[0], program.children(node)[1])
            }
            Form::For { pattern } => {
                self.require(form);
                self.for_loop(
                    form,
                    *pattern,
                    program.children(node)[0],
                    program.children(node)[1],
                )
            }
            Form::Pass => {
                self.emit(Op::Pass);
                Ok(())
            }
            Form::Global => {
                if let Some(Op::Yield { count }) = self.ops.last_mut()
                    && !self.joined
                    && *count < 900
                {
                    *count += 1;
                } else {
                    self.emit(Op::Yield { count: 1 });
                }
                Ok(())
            }
            Form::Break | Form::Continue => {
                let Some(current) = self.loops.last() else {
                    self.emit(Op::Abort);
                    self.dead = true;
                    return Ok(());
                };
                let (target, leave) = if matches!(form, Form::Break) {
                    (current.end, current.iterates)
                } else {
                    (current.next, false)
                };
                self.emit(Op::Break {
                    leave,
                    target: target.0,
                });
                self.dead = true;
                Ok(())
            }
            Form::Return => {
                let from = match program.children(node).first() {
                    Some(&child) => self.operand(child)?,
                    None => self.constant(Value::None)?,
                };
                // Outside a function it unwinds through imports.
                self.emit(if self.function.is_some() {
                    Op::Return { from }
                } else {
                    Op::Abort
                });
                self.dead = true;
                Ok(())
            }
            Form::Definition { name, is_static } => {
                self.require(form);
                self.definition(*name, *is_static, program.children(node)[0])
            }
            Form::Import(import) => {
                self.require(form);
                self.zero()?;
                let bound = &program.imports[*import as usize].bound;
                let mut targets = vec![];
                for name in bound {
                    targets.push(self.import_target(*name)?);
                }
                let site = u16::try_from(self.imports.len()).map_err(|_| Unsupported)?;
                self.imports.push(ImportSite {
                    node: id.number(),
                    targets,
                });
                let index = self.temporary()?;
                let from = self.constant(Value::Number(0.0))?;
                self.emit(Op::Move { to: index, from });
                self.emit(Op::Import { site, index });
                self.called();
                for name in bound {
                    let known = self.scratch.words[name.index()];
                    if known.local == self.scratch.units {
                        self.assign(known.register);
                    }
                }
                Ok(())
            }
            Form::Literal(Literal::Text(_)) => Ok(()),
            Form::Sequence | Form::Function(_) => Err(Unsupported),
            _ => {
                let to = self.temporary()?;
                self.into(id, to)
            }
        }
    }
    fn branch(&mut self, test: Id, body: Id, alternative: Option<Id>) -> Lowered<()> {
        let (then, otherwise) = (self.label(), self.label());
        self.condition(
            test,
            Exit {
                label: then,
                charges: 1,
            },
            Exit {
                label: otherwise,
                charges: 1,
            },
        )?;
        let before = self.assigned.clone();
        let was_dead = self.dead;
        self.bind(then);
        self.statements(body)?;
        let after = std::mem::replace(&mut self.assigned, before);
        let body_dead = std::mem::replace(&mut self.dead, was_dead);
        if let Some(alternative) = alternative {
            let end = self.label();
            if !body_dead {
                self.emit(Op::Jump { target: end.0 });
            }
            self.bind(otherwise);
            self.statements(alternative)?;
            self.bind(end);
        } else {
            self.bind(otherwise);
        }
        if self.dead {
            self.assigned = after;
            self.dead = body_dead;
        } else if !body_dead {
            for (known, other) in self.assigned.iter_mut().zip(after) {
                *known &= other;
            }
        }
        Ok(())
    }
    fn while_loop(&mut self, form: &Form, test: Id, body: Id) -> Lowered<()> {
        let (start, next, end) = (self.label(), self.label(), self.label());
        let exits = |charges| {
            (
                Exit {
                    label: start,
                    charges,
                },
                Exit {
                    label: end,
                    charges,
                },
            )
        };
        let (then, otherwise) = exits(1);
        self.condition(test, then, otherwise)?;
        let before = self.assigned.clone();
        let was_dead = self.dead;
        self.bind(start);
        self.loops.push(Loop {
            next,
            end,
            iterates: false,
        });
        self.statements(body)?;
        self.loops.pop();
        self.assigned = before;
        self.dead = was_dead;
        self.bind(next);
        self.emit(Op::Repeat);
        self.require(form);
        let (then, otherwise) = exits(0);
        self.condition(test, then, otherwise)?;
        self.bind(end);
        Ok(())
    }
    fn for_loop(&mut self, form: &Form, pattern: Id, iterable: Id, body: Id) -> Lowered<()> {
        let program = self.program;
        let pattern = self.bare(pattern);
        let source = self.bare(iterable);
        let top = self.next;
        let mut ranged = false;
        if matches!(program.nodes[source].form, Form::Call) {
            let [callee, arguments] = program.children(&program.nodes[source])[..] else {
                return Err(Unsupported);
            };
            let arguments = program.children(&program.nodes[arguments]);
            if let Form::Name(name) = program.nodes[callee].form
                && name.builtin() == Some(ast::builtin::RANGE)
                && (1..=3).contains(&arguments.len())
                && let Place::Global(name) = self.place(name)?
            {
                let late = arguments.iter().any(|argument| self.calls(*argument));
                let base = self.arguments(arguments)?;
                self.emit(Op::ForRange {
                    count: arguments.len() as u8,
                    late,
                    name,
                    base,
                });
                ranged = true;
            }
        }
        if !ranged {
            let from = self.operand(iterable)?;
            self.emit(Op::For { from });
        }
        self.next = top;
        let (next, end) = (self.label(), self.label());
        let before = self.assigned.clone();
        let was_dead = self.dead;
        self.bind(next);
        self.loops.push(Loop {
            next,
            end,
            iterates: true,
        });
        let (mut single, mut pair) = (None, None);
        match program.nodes[pattern].form {
            Form::Name(name) => {
                if let Place::Register(register, None) = self.place(name)? {
                    single = Some(register);
                }
            }
            Form::Tuple | Form::List => {
                let targets =
                    program.children(&program.nodes[program.children(&program.nodes[pattern])[0]]);
                pair = self.register_pair(targets)?;
            }
            _ => {}
        }
        if let Some((first, second)) = pair {
            self.emit(Op::NextPair {
                first,
                second,
                exit: end.0,
            });
            self.assign(first);
            self.assign(second);
            self.zero()?;
            self.zero()?;
        } else if let Some(to) = single {
            self.emit(Op::Next { to, exit: end.0 });
            self.assign(to);
            self.zero()?;
        } else {
            let to = self.temporary()?;
            self.emit(Op::Next { to, exit: end.0 });
            self.store(pattern, to)?;
            self.next = top;
        }
        self.statements(body)?;
        self.loops.pop();
        if !self.dead {
            self.require(form);
            self.emit(Op::Jump { target: next.0 });
        }
        self.assigned = before;
        self.dead = was_dead;
        self.bind(end);
        Ok(())
    }
    fn import_target(&mut self, name: Word) -> Lowered<Target> {
        self.rebind(name);
        if self.function.is_none() {
            return Ok(Target::Global);
        }
        if !self.is_local(name) {
            return Ok(Target::Missing);
        }
        Ok(match self.place(name)? {
            Place::Register(register, flag) => {
                // The binding tests whether the name already had a value.
                self.cleared.insert(register);
                Target::Register(register, flag.ok_or(Unsupported)?)
            }
            Place::Scope(_, slot) => Target::Scope(slot),
            Place::Global(_) => Target::Missing,
        })
    }
    fn definition(&mut self, name: Word, stable: bool, function: Id) -> Lowered<()> {
        let Form::Function(function) = self.program.nodes[function].form else {
            return Err(Unsupported);
        };
        let text = self.name(name)?;
        match self.place(name)? {
            Place::Global(name_number) => {
                self.rebind(name);
                self.emit(Op::DefineGlobal {
                    stable,
                    name: name_number,
                    function,
                });
            }
            Place::Scope(0, slot) => {
                self.emit(Op::DefineScope {
                    stable,
                    slot,
                    name: text,
                    function,
                });
            }
            _ => return Err(Unsupported),
        }
        Ok(())
    }
    /// `id` without the brackets around it.
    fn bare(&self, mut id: Id) -> Id {
        while matches!(self.program.nodes[id].form, Form::Bracket) {
            id = self.program.children(&self.program.nodes[id])[0];
        }
        id
    }
    fn assignment(&mut self, target: Id, op: &str, value: Id) -> Lowered<()> {
        let program = self.program;
        let target = self.bare(target);
        let node = &program.nodes[target];
        if op != "=" {
            let from = self.operand(value)?;
            return self.update(target, op, from);
        }
        match node.form {
            Form::Name(name) => {
                match self.place(name)? {
                    Place::Register(register, flag) => {
                        self.into(value, register)?;
                        self.stored(register, flag)?;
                    }
                    Place::Scope(hops, slot) => {
                        let from = self.operand(value)?;
                        self.emit(Op::StoreScope { hops, slot, from });
                    }
                    Place::Global(to) => {
                        let source = match program.nodes[self.bare(value)].form {
                            Form::Name(name) => match self.place(name)? {
                                Place::Global(from) => Some(from),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some(from) = source
                            && name.builtin().is_none()
                        {
                            self.emit(Op::MoveGlobal { to, from });
                        } else {
                            let from = self.operand(value)?;
                            self.rebind(name);
                            self.emit(Op::StoreGlobal { name: to, from });
                        }
                    }
                }
                self.zero()
            }
            Form::Tuple | Form::List => {
                let targets = program.children(&program.nodes[program.children(node)[0]]);
                let source = self.bare(value);
                if matches!(program.nodes[source].form, Form::Tuple) {
                    let elements = program
                        .children(&program.nodes[program.children(&program.nodes[source])[0]]);
                    if elements.len() == targets.len() && elements.len() <= SPREAD {
                        // The tuple is unpacked at once and never seen.
                        let base = self.arguments(elements)?;
                        self.emit(Op::Pass);
                        for (index, &target) in targets.iter().enumerate() {
                            self.store(target, base + index as u16)?;
                        }
                        return Ok(());
                    }
                }
                let from = self.operand(value)?;
                self.unpack(targets, from)
            }
            Form::Binary { .. } => {
                let from = self.operand(value)?;
                self.store(target, from)
            }
            _ => Err(Unsupported),
        }
    }
    /// The binding that follows may replace a builtin.
    fn rebind(&mut self, name: Word) {
        if let Some(code) = name.builtin() {
            self.emit(Op::Rebind { code: code as u8 });
        }
    }
    fn stored(&mut self, register: u16, flag: Option<u16>) -> Lowered<()> {
        self.assign(register);
        if let Some(flag) = flag {
            let from = self.constant(Value::Bool(false))?;
            self.emit(Op::Move { to: flag, from });
        }
        Ok(())
    }
    /// The registers of two plain local targets.
    fn register_pair(&mut self, targets: &[Id]) -> Lowered<Option<(u16, u16)>> {
        let [first, second] = targets else {
            return Ok(None);
        };
        let mut registers = [0; 2];
        for (register, id) in registers.iter_mut().zip([*first, *second]) {
            let Form::Name(name) = self.program.nodes[id].form else {
                return Ok(None);
            };
            let Place::Register(number, None) = self.place(name)? else {
                return Ok(None);
            };
            *register = number;
        }
        Ok(Some((registers[0], registers[1])))
    }
    fn unpack(&mut self, targets: &[Id], from: u16) -> Lowered<()> {
        if let Some((first, second)) = self.register_pair(targets)? {
            self.emit(Op::UnpackPair {
                from,
                first,
                second,
            });
            self.assign(first);
            self.assign(second);
            self.zero()?;
            return self.zero();
        }
        let base = self.temporaries(targets.len())?;
        self.emit(Op::Unpack {
            from,
            base,
            count: targets.len() as u16,
        });
        for (index, &target) in targets.iter().enumerate() {
            self.store(target, base + index as u16)?;
        }
        Ok(())
    }
    /// Assigns the value in `from` to a target expression.
    fn store(&mut self, target: Id, from: u16) -> Lowered<()> {
        let program = self.program;
        let node = &program.nodes[target];
        match node.form {
            Form::Name(name) => {
                match self.place(name)? {
                    Place::Register(register, flag) => {
                        self.emit(Op::Move { to: register, from });
                        self.stored(register, flag)?;
                    }
                    Place::Scope(hops, slot) => {
                        self.emit(Op::StoreScope { hops, slot, from });
                    }
                    Place::Global(to) => {
                        self.rebind(name);
                        self.emit(Op::StoreGlobal { name: to, from });
                    }
                }
                self.zero()
            }
            Form::Bracket => self.store(program.children(node)[0], from),
            Form::Tuple | Form::List => self.unpack(
                program.children(&program.nodes[program.children(node)[0]]),
                from,
            ),
            Form::Binary { op, .. } if op == ast::Op::INDEX => {
                let object = self.operand(program.children(node)[0])?;
                let [key] = program.children(&program.nodes[program.children(node)[1]])[..] else {
                    return Err(Unsupported);
                };
                let key = self.operand(key)?;
                self.emit(Op::SetIndex { object, key, from });
                Ok(())
            }
            Form::Binary { op, .. } if op == ast::Op::DOT => {
                let (object, flag) = self.flagged_operand(program.children(node)[0])?;
                let member = self.member(program.children(node)[1])?;
                self.emit(Op::SetAttribute {
                    object,
                    member,
                    from,
                    flag,
                });
                Ok(())
            }
            _ => Err(Unsupported),
        }
    }
    /// The member an attribute assignment writes.
    fn member(&mut self, id: Id) -> Lowered<u16> {
        let Form::Name(name) = self.program.nodes[id].form else {
            return Err(Unsupported);
        };
        self.rebind(name);
        self.name(name)
    }
    fn update(&mut self, target: Id, op: &str, right: u16) -> Lowered<()> {
        let program = self.program;
        let node = &program.nodes[target];
        let op = match op {
            "+=" => Operator::Add,
            "-=" => Operator::Sub,
            "*=" => Operator::Mul,
            "/=" => Operator::Div,
            "//=" => Operator::Floor,
            "%=" => Operator::Mod,
            _ => return Err(Unsupported),
        };
        match node.form {
            Form::Name(name) => match self.place(name)? {
                Place::Register(register, flag) => {
                    self.read(register);
                    self.emit(Op::Update {
                        op,
                        to: register,
                        left: register,
                        right,
                    });
                    self.stored(register, flag)?;
                }
                Place::Scope(hops, slot) => {
                    let to = self.temporary()?;
                    self.emit(Op::LoadScope { to, hops, slot });
                    self.emit(Op::Update {
                        op,
                        to,
                        left: to,
                        right,
                    });
                    self.emit(Op::StoreScope {
                        hops,
                        slot,
                        from: to,
                    });
                }
                Place::Global(global) => {
                    self.rebind(name);
                    let to = self.temporary()?;
                    self.emit(Op::LoadGlobal { to, name: global });
                    self.emit(Op::Update {
                        op,
                        to,
                        left: to,
                        right,
                    });
                    self.emit(Op::StoreGlobal {
                        name: global,
                        from: to,
                    });
                }
            },
            Form::Binary { op: access, .. } if access == ast::Op::INDEX => {
                let object = self.operand(program.children(node)[0])?;
                let [key] = program.children(&program.nodes[program.children(node)[1]])[..] else {
                    return Err(Unsupported);
                };
                let key = self.operand(key)?;
                self.emit(Op::UpdateIndex {
                    op,
                    object,
                    key,
                    from: right,
                });
            }
            Form::Binary { op: access, .. } if access == ast::Op::DOT => {
                let (object, flag) = self.flagged_operand(program.children(node)[0])?;
                let member = self.member(program.children(node)[1])?;
                self.emit(Op::UpdateAttribute {
                    op,
                    object,
                    member,
                    from: right,
                    flag,
                });
            }
            _ => return Err(Unsupported),
        }
        Ok(())
    }

    /// Whether evaluating `id` can run script functions.
    fn calls(&self, id: Id) -> bool {
        let node = &self.program.nodes[id];
        if matches!(node.form, Form::Call) {
            let callee = &self.program.nodes[self.bare(self.program.children(node)[0])];
            let builtin = matches!(callee.form, Form::Name(name)
                if name.builtin().is_some() && !self.is_local(name));
            if !builtin {
                return true;
            }
        }
        self.program
            .children(node)
            .iter()
            .any(|child| self.calls(*child))
    }
    /// The register or constant holding the value of `id`. No expression
    /// assigns a local, so a local's own register stays valid.
    fn operand(&mut self, id: Id) -> Lowered<u16> {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Bracket => return self.operand(self.program.children(node)[0]),
            Form::Name(name) => {
                if let Place::Register(register, _) = self.place(*name)? {
                    self.read(register);
                    return Ok(register);
                }
            }
            Form::Literal(_) | Form::Unary(_) => {
                if let Some(value) = self.fixed(id) {
                    self.require(&node.form);
                    return self.constant(value);
                }
            }
            _ => {}
        }
        let to = self.temporary()?;
        self.into(id, to)?;
        Ok(to)
    }
    /// Evaluates `id` into a register, written last.
    fn into(&mut self, id: Id, to: u16) -> Lowered<()> {
        self.depth += 1;
        if self.depth > 400 {
            return Err(Unsupported);
        }
        let top = self.next;
        self.lower_into(id, to)?;
        self.next = top;
        self.depth -= 1;
        Ok(())
    }
    fn lower_into(&mut self, id: Id, to: u16) -> Lowered<()> {
        let program = self.program;
        let node = &program.nodes[id];
        let form = &node.form;
        match form {
            Form::Literal(literal) => {
                if let Some(value) = self.plain(literal) {
                    let from = self.constant(value)?;
                    self.emit(Op::Move { to, from });
                } else if matches!(literal, Literal::Resource { .. }) {
                    return Err(Unsupported);
                } else {
                    let slot = self.code.lazies.get();
                    self.code.lazies.set(slot + 1);
                    self.emit(Op::Lazy {
                        to,
                        slot,
                        node: id.number(),
                    });
                }
            }
            Form::Bracket => return self.into(program.children(node)[0], to),
            Form::Name(name) => match self.place(*name)? {
                Place::Register(from, _) => {
                    self.read(from);
                    self.emit(Op::Move { to, from });
                }
                Place::Scope(hops, slot) => {
                    self.emit(Op::LoadScope { to, hops, slot });
                }
                Place::Global(name) => {
                    self.emit(Op::LoadGlobal { to, name });
                }
            },
            Form::Unary(op) => {
                self.require(form);
                if let Some(value) = self.fixed(id) {
                    let from = self.constant(value)?;
                    self.emit(Op::Move { to, from });
                    return Ok(());
                }
                let from = self.operand(program.children(node)[0])?;
                self.emit(match &**op {
                    "-" => Op::Negate { to, from },
                    "+" => Op::Plus { to, from },
                    "not" => Op::Not { to, from },
                    _ => return Err(Unsupported),
                });
            }
            Form::Comparison(operators) => {
                let operators = program.operators(*operators);
                self.require(form);
                if let [op] = operators {
                    let left = self.operand(program.children(node)[0])?;
                    let right = self.operand(program.children(node)[1])?;
                    self.emit(Op::Compare {
                        op: Operator::of(op),
                        to,
                        left,
                        right,
                    });
                } else {
                    let base = self.arguments(program.children(node))?;
                    let start = self.operators.len() as u32;
                    self.operators
                        .extend(operators.iter().map(|op| Operator::of(op)));
                    self.emit(Op::CompareChain {
                        to,
                        base,
                        count: program.children(node).len() as u16,
                        operators: start,
                    });
                }
            }
            Form::Binary { op, .. } => match &**op {
                "and" | "or" => {
                    self.require(form);
                    // The right side may read the local being assigned.
                    let result = if to < self.locals {
                        self.temporary()?
                    } else {
                        to
                    };
                    let end = self.label();
                    let from = self.operand(program.children(node)[0])?;
                    self.emit(Op::Decide {
                        and: *op == *"and",
                        to: result,
                        from,
                        end: end.0,
                    });
                    self.into(program.children(node)[1], result)?;
                    self.emit(Op::Pass);
                    self.bind(end);
                    if result != to {
                        self.emit(Op::Move { to, from: result });
                    }
                }
                "[]" => {
                    self.require(form);
                    let object = self.operand(program.children(node)[0])?;
                    let keys = program.children(&program.nodes[program.children(node)[1]]);
                    if let [key] = keys[..] {
                        let key = self.operand(key)?;
                        self.emit(Op::Index { to, object, key });
                    } else {
                        let base = self.arguments(keys)?;
                        self.emit(Op::Slice {
                            to,
                            object,
                            base,
                            count: keys.len() as u16,
                        });
                    }
                }
                "." => {
                    let (object, flag) = self.flagged_operand(program.children(node)[0])?;
                    self.attribute(to, object, flag, program.children(node)[1], false)?;
                }
                _ => {
                    self.require(form);
                    let left = self.operand(program.children(node)[0])?;
                    let right = self.operand(program.children(node)[1])?;
                    self.emit(match Operator::of(op) {
                        Operator::Add => Op::Add { to, left, right },
                        Operator::Sub => Op::Sub { to, left, right },
                        Operator::Mul => Op::Mul { to, left, right },
                        Operator::Mod => Op::Mod { to, left, right },
                        Operator::Floor => Op::Floor { to, left, right },
                        op => Op::Binary {
                            op,
                            to,
                            left,
                            right,
                        },
                    });
                }
            },
            Form::List | Form::Tuple | Form::Dict | Form::Set => {
                self.require(form);
                let elements = program.children(&program.nodes[program.children(node)[0]]);
                self.literal_collection(id.number(), form, elements, to)?;
            }
            Form::Call => {
                return self.call(program.children(node)[0], program.children(node)[1], to);
            }
            _ => return Err(Unsupported),
        }
        Ok(())
    }
    fn literal_collection(
        &mut self,
        node: u32,
        form: &Form,
        elements: &[Id],
        to: u16,
    ) -> Lowered<()> {
        let kind = match form {
            Form::List => Collect::List,
            Form::Tuple => Collect::Tuple,
            Form::Dict => Collect::Dict,
            _ => Collect::Set,
        };
        if elements.len() >= 4 && matches!(kind, Collect::List | Collect::Tuple) {
            let features = self.features;
            let values: Option<Box<[Value]>> = elements
                .iter()
                .map(|element| self.fixed(*element))
                .collect();
            if let Some(values) = values {
                if self.features != features {
                    // Negative numbers use the operators feature.
                    self.require(&Form::Unary(ast::Op::MINUS));
                }
                self.emit(Op::BuildConstant {
                    tuple: kind == Collect::Tuple,
                    to,
                    template: self.templates.len() as u32,
                    node,
                });
                self.templates.push(values);
                return Ok(());
            }
        }
        if elements.len() <= SPREAD {
            let base = self.arguments(elements)?;
            self.emit(Op::Build {
                kind,
                to,
                base,
                count: elements.len() as u16,
                node,
            });
            return Ok(());
        }
        let sequence = self.temporary()?;
        self.emit(Op::SequenceBegin {
            to: sequence,
            capacity: elements.len() as u32,
        });
        for &element in elements {
            let top = self.next;
            let from = self.operand(element)?;
            self.emit(Op::SequencePush { sequence, from });
            self.next = top;
        }
        self.emit(Op::BuildSequence {
            kind,
            to,
            sequence,
            node,
        });
        Ok(())
    }
    fn attribute(
        &mut self,
        to: u16,
        object: u16,
        flag: u16,
        member: Id,
        flagged: bool,
    ) -> Lowered<()> {
        let member = self.attribute_name(member)?;
        self.emit(Op::Attribute {
            flagged,
            to,
            object,
            member,
            flag,
        });
        Ok(())
    }
    /// The name after a dot. On anything but a module or a resource bag it
    /// is an ordinary name; one that is not global is left to the reference.
    fn attribute_name(&mut self, id: Id) -> Lowered<u16> {
        let Form::Name(name) = self.program.nodes[id].form else {
            return Err(Unsupported);
        };
        match self.place(name)? {
            Place::Global(name) => Ok(name),
            _ => Ok(self.name(name)? | SHADOWED),
        }
    }
    /// The value of `id` and the static flag it leaves behind.
    fn flagged_operand(&mut self, id: Id) -> Lowered<(u16, u16)> {
        let program = self.program;
        let node = &program.nodes[id];
        match node.form {
            Form::Bracket => self.flagged_operand(program.children(node)[0]),
            Form::Name(name) => match self.place(name)? {
                Place::Register(register, flag) => {
                    self.read(register);
                    Ok((register, flag.unwrap_or(DYNAMIC)))
                }
                Place::Scope(hops, slot) => {
                    let to = self.temporaries(2)?;
                    self.emit(Op::LoadScopeFlag { to, hops, slot });
                    Ok((to, to + 1))
                }
                Place::Global(name) => {
                    let to = self.temporaries(2)?;
                    self.emit(Op::LoadGlobalFlag { to, name });
                    Ok((to, to + 1))
                }
            },
            Form::Binary { op, .. } if op == ast::Op::DOT => {
                let to = self.temporaries(2)?;
                let (object, flag) = self.flagged_operand(program.children(node)[0])?;
                self.attribute(to, object, flag, program.children(node)[1], true)?;
                Ok((to, to + 1))
            }
            _ => {
                let value = self.operand(id)?;
                Ok((value, self.leftover(id)?))
            }
        }
    }
    /// The flag register for the last name or literal evaluated in `id`,
    /// which was just evaluated. Nothing ran since that could rebind it.
    fn leftover(&mut self, id: Id) -> Lowered<u16> {
        let program = self.program;
        let node = &program.nodes[id];
        match &node.form {
            Form::Literal(_) | Form::List | Form::Tuple | Form::Dict | Form::Set => Ok(DYNAMIC),
            Form::Name(_) => Ok(self.flagged_operand(id)?.1),
            Form::Bracket | Form::Unary(_) => self.leftover(program.children(node)[0]),
            Form::Comparison(_) => {
                self.leftover(*program.children(node).last().ok_or(Unsupported)?)
            }
            Form::Binary { op, .. } => match &**op {
                "and" | "or" | "." => Ok(UNKNOWN),
                "[]" => match program
                    .children(&program.nodes[program.children(node)[1]])
                    .last()
                {
                    Some(&key) => self.leftover(key),
                    None => Ok(UNKNOWN),
                },
                _ => self.leftover(program.children(node)[1]),
            },
            Form::Call => {
                // Calling a builtin leaves the flag of its last argument, or
                // its own. A script function leaves whatever it ends with.
                let Form::Name(name) = program.nodes[self.bare(program.children(node)[0])].form
                else {
                    return Ok(UNKNOWN);
                };
                let Some(code) = name.builtin() else {
                    return Ok(UNKNOWN);
                };
                let Place::Global(name) = self.place(name)? else {
                    return Ok(UNKNOWN);
                };
                let to = self.temporary()?;
                self.emit(Op::BuiltinFlag {
                    code: code as u8,
                    to,
                    name,
                });
                match program
                    .children(&program.nodes[program.children(node)[1]])
                    .last()
                {
                    Some(&argument) => self.leftover(argument),
                    None => Ok(to),
                }
            }
            _ => Ok(UNKNOWN),
        }
    }
    fn call(&mut self, callee: Id, arguments: Id, to: u16) -> Lowered<()> {
        let program = self.program;
        let callee = self.bare(callee);
        let arguments = program.children(&program.nodes[arguments]);
        if arguments.len() > 200 {
            return Err(Unsupported);
        }
        let late = arguments.iter().any(|argument| self.calls(*argument));
        if let Form::Name(name) = program.nodes[callee].form
            && let Place::Global(global) = self.place(name)?
        {
            if let Some(code) = name.builtin() {
                let code = code as u8;
                if arguments.len() <= 2 {
                    let mut operands = [0; 2];
                    for (operand, &argument) in operands.iter_mut().zip(arguments) {
                        *operand = self.operand(argument)?;
                    }
                    self.emit(Op::Builtin {
                        code,
                        count: arguments.len() as u8,
                        late,
                        to,
                        name: global,
                        first: operands[0],
                        second: operands[1],
                    });
                } else {
                    let base = self.arguments(arguments)?;
                    self.emit(Op::BuiltinMany {
                        code,
                        late,
                        to,
                        name: global,
                        base,
                        count: arguments.len() as u16,
                    });
                }
                self.called();
                return Ok(());
            }
            if !late {
                let base = self.arguments(arguments)?;
                self.emit(Op::CallGlobal {
                    name: global,
                    base,
                    count: arguments.len() as u16,
                    to,
                });
                self.called();
                return Ok(());
            }
        }
        // Function, flag and receiver, then the arguments.
        let base = self.temporaries(3)?;
        if let Form::Binary { op, .. } = program.nodes[callee].form
            && op == ast::Op::DOT
        {
            let children = program.children(&program.nodes[callee]);
            let (object, flag) = self.flagged_operand(children[0])?;
            let member = self.attribute_name(children[1])?;
            self.emit(Op::Method {
                base,
                object,
                member,
                flag,
            });
        } else {
            let (function, flag) = self.flagged_operand(callee)?;
            self.emit(Op::Move {
                to: base,
                from: function,
            });
            let from = match flag {
                DYNAMIC => self.constant(Value::Bool(false))?,
                UNKNOWN => self.constant(Value::None)?,
                register => register,
            };
            self.emit(Op::Move { to: base + 1, from });
            let from = self.constant(Value::Null)?;
            self.emit(Op::Move { to: base + 2, from });
        }
        self.next = base + 3;
        self.arguments(arguments)?;
        self.emit(Op::Call {
            base,
            count: arguments.len() as u16,
            to,
        });
        self.called();
        Ok(())
    }
    /// Evaluates expressions into consecutive registers.
    fn arguments(&mut self, arguments: &[Id]) -> Lowered<u16> {
        let base = self.temporaries(arguments.len())?;
        for (index, &argument) in arguments.iter().enumerate() {
            self.into(argument, base + index as u16)?;
        }
        Ok(base)
    }

    /// Evaluates a condition and leaves through one of two exits.
    fn condition(&mut self, id: Id, then: Exit, otherwise: Exit) -> Lowered<()> {
        let program = self.program;
        let node = &program.nodes[id];
        let form = &node.form;
        match form {
            Form::Bracket => return self.condition(program.children(node)[0], then, otherwise),
            Form::Unary(op) if *op == *"not" => {
                self.require(form);
                self.depth += 1;
                if self.depth > 400 {
                    return Err(Unsupported);
                }
                self.condition(program.children(node)[0], otherwise, then)?;
                self.depth -= 1;
                return Ok(());
            }
            Form::Binary { op, .. } if *op == *"and" || *op == *"or" => {
                self.require(form);
                let right = self.label();
                let enter = Exit {
                    label: right,
                    charges: 0,
                };
                if *op == *"and" {
                    self.condition(program.children(node)[0], enter, otherwise.more()?)?;
                } else {
                    self.condition(program.children(node)[0], then.more()?, enter)?;
                }
                self.bind(right);
                return self.condition(program.children(node)[1], then.more()?, otherwise.more()?);
            }
            Form::Comparison(operators) if operators.count == 1 => {
                self.require(form);
                let top = self.next;
                let left = self.operand(program.children(node)[0])?;
                let right = self.operand(program.children(node)[1])?;
                self.next = top;
                self.emit(Op::CompareJump {
                    op: Operator::of(&program.operators(*operators)[0]),
                    then_charges: then.charges,
                    else_charges: otherwise.charges,
                    left,
                    right,
                    then: then.label.0,
                    otherwise: otherwise.label.0,
                });
                return Ok(());
            }
            Form::Literal(literal) => {
                let truth = match literal {
                    Literal::Number(number) => Some(number.get() != 0.0),
                    Literal::Bool(truth) => Some(*truth),
                    Literal::None => Some(false),
                    Literal::Direction(_) => Some(true),
                    _ => None,
                };
                if let Some(truth) = truth {
                    let exit = if truth { then } else { otherwise };
                    self.emit(if exit.charges == 0 {
                        Op::Jump {
                            target: exit.label.0,
                        }
                    } else {
                        Op::Charge {
                            count: exit.charges,
                            target: exit.label.0,
                        }
                    });
                    return Ok(());
                }
            }
            _ => {}
        }
        let top = self.next;
        let from = self.operand(id)?;
        self.next = top;
        self.emit(Op::TestJump {
            then_charges: then.charges,
            else_charges: otherwise.charges,
            from,
            then: then.label.0,
            otherwise: otherwise.label.0,
        });
        Ok(())
    }
}
