//! Lowers the AST into linear code for the interpreter. Every instruction ends at
//! most one original continuation yield, so suspension points, operation charges,
//! node entry, and accumulator contents match the original coroutine exactly.
use super::*;
use crate::ast::Word;
use crate::fxhash::FxHashMap;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Floor,
    Mod,
    Other,
}
impl AssignOp {
    fn of(op: &str) -> Self {
        match op {
            "=" => Self::Set,
            "+=" => Self::Add,
            "-=" => Self::Sub,
            "*=" => Self::Mul,
            "/=" => Self::Div,
            "//=" => Self::Floor,
            "%=" => Self::Mod,
            _ => Self::Other,
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Self::Set => "=",
            Self::Add => "+=",
            Self::Sub => "-=",
            Self::Mul => "*=",
            Self::Div => "/=",
            Self::Floor => "//=",
            Self::Mod => "%=",
            Self::Other => "?",
        }
    }
}

/// Binary and comparison operators, decoded once instead of per evaluation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Operator {
    Add,
    Sub,
    Mul,
    Div,
    Floor,
    Mod,
    Pow,
    Index,
    Dot,
    And,
    Or,
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    In,
    NotIn,
    Other,
}
impl Operator {
    pub(super) fn of(op: &str) -> Self {
        match op {
            "+" => Self::Add,
            "-" => Self::Sub,
            "*" => Self::Mul,
            "/" => Self::Div,
            "//" => Self::Floor,
            "%" => Self::Mod,
            "**" => Self::Pow,
            "[]" => Self::Index,
            "." => Self::Dot,
            "and" => Self::And,
            "or" => Self::Or,
            "==" => Self::Eq,
            "!=" => Self::Ne,
            ">" => Self::Gt,
            "<" => Self::Lt,
            ">=" => Self::Ge,
            "<=" => Self::Le,
            "in" => Self::In,
            "not in" => Self::NotIn,
            _ => Self::Other,
        }
    }
}

/// Lexical binding resolved from the static function nesting.
#[derive(Clone, Copy)]
pub(super) enum Name {
    Local(u32),
    Outer(u16, u32),
    /// Module namespace reached after the given number of parent hops.
    Global(u16, u32),
}

/// Unlock requirements recorded the first time an original node is entered.
pub(super) const DEPENDENCIES: [&str; 11] = [
    "",
    "operators",
    "lists",
    "dicts",
    "sets",
    "variables",
    "for",
    "if",
    "while",
    "functions",
    "import",
];

#[derive(Clone, Copy)]
pub(super) enum Construct {
    List,
    Tuple,
    Dict,
    Set,
}

#[derive(Clone, Copy)]
pub(super) enum Condition {
    Value,
    Literal(Value),
    Lazy(u32),
}

#[derive(Clone, Copy)]
pub(super) enum Operand {
    Literal(Value),
    Load(Name),
}
#[derive(Clone, Copy)]
pub(super) enum CallArgument {
    Empty,
    Literal(u32, Value),
    Lazy(u32),
    Load(u32, Name),
}
#[derive(Clone, Copy)]
pub(super) struct ShortCall {
    pub node: u32,
    pub slot: u32,
    pub argument: CallArgument,
}
#[derive(Clone, Copy)]
pub(super) struct SimpleBinary {
    pub left_node: u32,
    pub left: Name,
    pub right_node: u32,
    pub right: Operand,
    pub node: u32,
    pub op: Operator,
}

#[derive(Clone, Copy)]
pub(super) enum Op {
    Enter {
        node: u32,
        dependency: u8,
    },
    DepthError,
    Fail {
        key: &'static str,
    },
    Literal {
        node: u32,
        value: Value,
    },
    // Fused pairs: the second instruction stays in place for jumps/resumption.
    LiteralPush {
        node: u32,
        value: Value,
    },
    LiteralSeqPush {
        node: u32,
        value: Value,
    },
    LoadPush {
        node: u32,
        name: Name,
    },
    LoadSeqPush {
        node: u32,
        name: Name,
    },
    NoneSeqPush,
    CallBegin {
        node: u32,
        slot: u32,
        capacity: u32,
    },
    EndCall {
        slot: u32,
        node: u32,
    },
    ShortCall(u32),
    LazyLiteral {
        node: u32,
    },
    Load {
        node: u32,
        name: Name,
    },
    Push,
    SetNone,
    SeqBegin {
        slot: u32,
        capacity: u32,
    },
    SeqPush,
    SeqEnd {
        slot: u32,
    },
    Construct {
        kind: Construct,
        node: u32,
    },
    Unary {
        node: u32,
        op: u8,
    },
    AndOr {
        node: u32,
        and: bool,
        end: u32,
    },
    DotLeft {
        namespace: u32,
    },
    Namespace {
        node: u32,
        right: u32,
        member: u32,
    },
    Binary {
        node: u32,
        op: Operator,
    },
    SimpleBinary {
        expression: u32,
    },
    Compare {
        node: u32,
        start: u32,
        count: u32,
    },
    AssignRhs {
        node: u32,
    },
    AssignStore {
        rhs_node: u32,
        node: u32,
        name: Name,
        op: AssignOp,
    },
    Store {
        node: u32,
        name: Name,
        op: AssignOp,
    },
    Unpack {
        count: u32,
    },
    AssignAttribute {
        node: u32,
        member: u32,
        op: AssignOp,
    },
    AssignIndex {
        op: AssignOp,
    },
    CallTarget {
        node: u32,
    },
    CallArguments {
        node: u32,
    },
    Invoke {
        node: u32,
    },
    FunctionCheck {
        node: u32,
    },
    FunctionStart {
        node: u32,
    },
    DefaultSave {
        node: u32,
    },
    BindParameters {
        node: u32,
    },
    FunctionEnd,
    Define {
        node: u32,
        function: u32,
        name: Name,
        is_static: bool,
        text: u32,
    },
    Test {
        condition: Condition,
        charge: bool,
        then: u32,
        otherwise: u32,
    },
    Jump {
        target: u32,
    },
    LoopNext {
        node: u32,
        target: u32,
    },
    ForSetup {
        node: u32,
    },
    ForNext {
        exit: u32,
    },
    ForBodyDone {
        node: u32,
        target: u32,
    },
    Pass,
    Yield,
    Flow,
    Break {
        values: u32,
        iterators: u32,
        target: u32,
    },
    Return {
        node: u32,
    },
    UnresolvedFlow {
        node: u32,
        kind: u8,
    },
    Import {
        node: u32,
        dependency: bool,
    },
    ImportNext {
        node: u32,
        depth: u32,
    },
    RootEnd,
    Achievement {
        key: &'static str,
    },
    Blink {
        node: u32,
    },
    /// Diagnostic only; emitted exclusively for observed compilations.
    Observe {
        node: u32,
        depth: u32,
    },
}

pub(super) const NO_MEMBER: u32 = u32::MAX;

/// One function body or module root.
pub(super) struct Unit {
    pub ops: Vec<Op>,
    pub texts: Vec<std::rc::Rc<str>>,
    /// Interned namespace symbol of each text.
    pub symbols: Vec<u32>,
    /// Last namespace field position that held each symbol.
    pub hints: Vec<std::cell::Cell<u32>>,
    pub comparisons: Vec<Operator>,
    pub simple_binaries: Vec<SimpleBinary>,
    pub short_calls: Vec<ShortCall>,
    /// Entry pc for each first missing default, followed by the parameter binding.
    pub defaults: Vec<u32>,
    pub parameters: Vec<u32>,
    pub locals: Rc<[String]>,
    /// A nested definition may retain this frame's scope after it returns.
    pub captures: bool,
    pub unary: Vec<String>,
    /// Loops by code range, for flow statements that unwind through an import.
    pub loops: Vec<LoopRange>,
}

#[derive(Clone, Copy)]
pub(super) struct LoopRange {
    pub start: u32,
    pub end: u32,
    pub values: u32,
    pub iterators: u32,
    pub resume_iterators: u32,
    pub resume: u32,
    pub exit: u32,
}

/// Compiled code shared by every instance of one parsed program.
pub(super) struct Compiled {
    pub observed: bool,
    functions: crate::fxhash::FxHashMap<Id, FunctionEntry>,
    pub roots: std::cell::RefCell<crate::fxhash::FxHashMap<u32, Rc<Unit>>>,
    pub sequence_slots: Vec<u32>,
    pub cache_slots: u32,
    pub literal_slots: Vec<u32>,
    pub literal_count: u32,
}

struct FunctionEntry {
    // Outer to inner, including this function. Sorted once in parser order.
    scopes: Box<[Rc<[String]>]>,
    unit: std::cell::OnceCell<Rc<Unit>>,
}

impl FunctionEntry {
    fn locals(&self) -> &Rc<[String]> {
        self.scopes.last().expect("function has a lexical scope")
    }
}

impl Compiled {
    pub(super) fn function_locals(&self, node: Id) -> Option<&[String]> {
        self.functions
            .get(&node)
            .map(|entry| entry.locals().as_ref())
    }

    pub(super) fn function(
        &self,
        program: &Program,
        node: Id,
        heap: &mut Heap,
    ) -> Option<Rc<Unit>> {
        let entry = self.functions.get(&node)?;
        Some(
            entry
                .unit
                .get_or_init(|| Rc::new(function_unit(program, node, entry, self, heap)))
                .clone(),
        )
    }

    #[cfg(test)]
    pub(super) fn function_is_compiled(&self, node: Id) -> bool {
        self.functions
            .get(&node)
            .is_some_and(|entry| entry.unit.get().is_some())
    }
}

struct Loop {
    start: u32,
    values: u32,
    iterators: u32,
    resume_iterators: u32,
    exit_patches: Vec<usize>,
    resume_patches: Vec<usize>,
}

struct Builder<'a> {
    heap: &'a mut Heap,
    program: &'a Program,
    compiled: &'a Compiled,
    scopes: &'a [Rc<[String]>],
    text_indices: FxHashMap<u32, u32>,
    unit: Unit,
    values: u32,
    iterators: u32,
    loops: Vec<Loop>,
    function: bool,
}

pub(super) fn compile(
    program: &Program,
    heap: &mut Heap,
    observed: bool,
    defer_functions: bool,
) -> Compiled {
    let mut sequence_slots = vec![u32::MAX; program.nodes.len()];
    let mut literal_slots = vec![u32::MAX; program.nodes.len()];
    let (mut cache, mut literals) = (0, 0);
    for (id, node) in program.nodes.iter().enumerate() {
        if matches!(node.form, Form::Sequence | Form::Function(_)) {
            sequence_slots[id] = cache;
            cache += 1;
        }
        if let Form::Literal(Literal::Text(_) | Literal::Bag(_) | Literal::Resource { .. }) =
            node.form
        {
            literal_slots[id] = literals;
            literals += 1;
        }
    }
    let mut compiled = Compiled {
        observed,
        functions: Default::default(),
        roots: Default::default(),
        sequence_slots,
        cache_slots: cache,
        literal_slots,
        literal_count: literals,
    };
    let mut functions = crate::fxhash::FxHashMap::default();
    collect_functions(
        program,
        program.root,
        &mut vec![],
        &compiled,
        &mut functions,
        heap,
        defer_functions,
    );
    compiled.functions = functions;
    compiled
}

fn collect_functions(
    program: &Program,
    node: Id,
    scopes: &mut Vec<Rc<[String]>>,
    compiled: &Compiled,
    output: &mut crate::fxhash::FxHashMap<Id, FunctionEntry>,
    heap: &mut Heap,
    defer_functions: bool,
) {
    if let Form::Function(function) = program.nodes[node].form {
        let locals = &program.functions[function as usize].locals;
        let texts = locals.iter().map(|name| program.words[*name].to_owned());
        scopes.push(texts.collect());
        let entry = FunctionEntry {
            scopes: scopes.as_slice().into(),
            unit: Default::default(),
        };
        if !defer_functions {
            entry
                .unit
                .get_or_init(|| Rc::new(function_unit(program, node, &entry, compiled, heap)));
        }
        output.insert(node, entry);
        for child in program.children(&program.nodes[node]) {
            collect_functions(
                program,
                *child,
                scopes,
                compiled,
                output,
                heap,
                defer_functions,
            );
        }
        scopes.pop();
    } else {
        for child in program.children(&program.nodes[node]) {
            collect_functions(
                program,
                *child,
                scopes,
                compiled,
                output,
                heap,
                defer_functions,
            );
        }
    }
}

fn empty_unit() -> Unit {
    Unit {
        ops: vec![],
        texts: vec![],
        symbols: vec![],
        hints: vec![],
        comparisons: vec![],
        simple_binaries: vec![],
        short_calls: vec![],
        defaults: vec![],
        parameters: vec![],
        locals: Rc::from([]),
        captures: false,
        unary: vec![],
        loops: vec![],
    }
}

fn function_unit(
    program: &Program,
    node: Id,
    entry: &FunctionEntry,
    compiled: &Compiled,
    heap: &mut Heap,
) -> Unit {
    let Form::Function(function) = program.nodes[node].form else {
        unreachable!()
    };
    let function = &program.functions[function as usize];
    let mut builder = Builder {
        heap,
        program,
        compiled,
        scopes: &entry.scopes,
        text_indices: FxHashMap::default(),
        unit: empty_unit(),
        values: 0,
        iterators: 0,
        loops: vec![],
        function: true,
    };
    builder.unit.locals = entry.locals().clone();
    let slot = |name| function.locals.iter().position(|local| local == name);
    let slots = function.parameters.iter().map(slot);
    builder.unit.parameters = slots.map(|slot| slot.unwrap() as u32).collect();
    let children = program.children(&program.nodes[node]);
    if compiled.observed {
        builder.emit(Op::FunctionCheck {
            node: node.number(),
        });
        builder.emit(Op::Observe {
            node: node.number(),
            depth: 0,
        });
    }
    builder.emit(Op::FunctionStart {
        node: node.number(),
    });
    for default in &children[1..] {
        builder.unit.defaults.push(builder.pc());
        builder.expression(*default, 1);
        builder.emit(Op::DefaultSave {
            node: node.number(),
        });
    }
    builder.unit.defaults.push(builder.pc());
    builder.emit(Op::BindParameters {
        node: node.number(),
    });
    builder.statements(children[0], 1);
    builder.emit(Op::FunctionEnd);
    builder.unit.captures = contains_definition(program, children);
    if !compiled.observed {
        fuse(&mut builder.unit);
    }
    builder.unit
}

/// Superinstructions for adjacent pairs. The first op performs both and skips
/// the second, which remains for jumps into it and for resumption after yields.
fn fuse(unit: &mut Unit) {
    let ops = &mut unit.ops;
    for index in 0..ops.len().saturating_sub(1) {
        ops[index] = match (ops[index], ops[index + 1]) {
            (Op::Literal { node, value }, Op::Push) => Op::LiteralPush { node, value },
            (Op::Literal { node, value }, Op::SeqPush) => Op::LiteralSeqPush { node, value },
            (Op::Load { node, name }, Op::Push) => Op::LoadPush { node, name },
            (Op::Load { node, name }, Op::SeqPush) => Op::LoadSeqPush { node, name },
            (Op::SetNone, Op::SeqPush) => Op::NoneSeqPush,
            (Op::CallTarget { node }, Op::SeqBegin { slot, capacity }) => Op::CallBegin {
                node,
                slot,
                capacity,
            },
            (Op::SeqEnd { slot }, Op::CallArguments { node }) => Op::EndCall { slot, node },
            (Op::AssignRhs { node: rhs_node }, Op::Store { node, name, op }) => Op::AssignStore {
                rhs_node,
                node,
                name,
                op,
            },
            (op, _) => op,
        };
    }
    for index in 0..ops.len() {
        let Op::CallBegin {
            node,
            slot,
            capacity,
        } = ops[index]
        else {
            continue;
        };
        let tail = &ops[index + 2..]; // The original SeqBegin remains in place.
        let (argument, end) = match (capacity, tail) {
            (0, [end, ..]) => (CallArgument::Empty, end),
            (1, [arg, Op::SeqPush, end, ..]) => {
                let argument = match *arg {
                    Op::LiteralSeqPush { node, value } => CallArgument::Literal(node, value),
                    Op::LazyLiteral { node } => CallArgument::Lazy(node),
                    Op::LoadSeqPush { node, name } => CallArgument::Load(node, name),
                    _ => continue,
                };
                (argument, end)
            }
            _ => continue,
        };
        if matches!(*end, Op::EndCall { slot: found, node: call } if found == slot && call == node)
        {
            ops[index] = Op::ShortCall(unit.short_calls.len() as u32);
            unit.short_calls.push(ShortCall {
                node,
                slot,
                argument,
            });
        }
    }
    for index in 0..ops.len().saturating_sub(3) {
        let (
            Op::LoadPush {
                node: left_node,
                name: left,
            },
            Op::Push,
            right,
            Op::Binary { node, op },
        ) = (ops[index], ops[index + 1], ops[index + 2], ops[index + 3])
        else {
            continue;
        };
        let (right_node, right) = match right {
            Op::Literal { node, value } => (node, Operand::Literal(value)),
            Op::Load { node, name } => (node, Operand::Load(name)),
            _ => continue,
        };
        let expression = unit.simple_binaries.len() as u32;
        unit.simple_binaries.push(SimpleBinary {
            left_node,
            left,
            right_node,
            right,
            node,
            op,
        });
        ops[index] = Op::SimpleBinary { expression };
    }
}

fn contains_definition(program: &Program, nodes: &[Id]) -> bool {
    nodes.iter().any(|node| {
        let node = &program.nodes[*node];
        matches!(node.form, Form::Definition { .. })
            || contains_definition(program, program.children(node))
    })
}

pub(super) fn root_unit(
    program: &Program,
    compiled: &Compiled,
    depth: u32,
    heap: &mut Heap,
) -> Rc<Unit> {
    if let Some(unit) = compiled.roots.borrow().get(&depth) {
        return unit.clone();
    }
    let mut builder = Builder {
        heap,
        program,
        compiled,
        scopes: &[],
        text_indices: FxHashMap::default(),
        unit: empty_unit(),
        values: 0,
        iterators: 0,
        loops: vec![],
        function: false,
    };
    builder.expression(program.root, depth as usize);
    builder.emit(Op::RootEnd);
    if !compiled.observed {
        fuse(&mut builder.unit);
    }
    let unit = Rc::new(builder.unit);
    compiled.roots.borrow_mut().insert(depth, unit.clone());
    unit
}

impl<'a> Builder<'a> {
    fn pc(&self) -> u32 {
        self.unit.ops.len() as u32
    }
    fn emit(&mut self, op: Op) -> usize {
        self.unit.ops.push(op);
        self.unit.ops.len() - 1
    }
    fn patch(&mut self, at: usize, target: u32) {
        match &mut self.unit.ops[at] {
            Op::AndOr { end, .. } => *end = target,
            Op::DotLeft { namespace } => *namespace = target,
            Op::Test {
                then, otherwise, ..
            } => {
                if *then == u32::MAX {
                    *then = target
                } else {
                    *otherwise = target
                }
            }
            Op::Jump { target: slot }
            | Op::LoopNext { target: slot, .. }
            | Op::ForBodyDone { target: slot, .. }
            | Op::Break { target: slot, .. } => *slot = target,
            Op::ForNext { exit } => *exit = target,
            _ => unreachable!(),
        }
    }
    fn text(&mut self, word: Word) -> u32 {
        let text = &self.program.words[word];
        let symbol = self.heap.symbol(text);
        let next = self.unit.texts.len() as u32;
        let index = *self.text_indices.entry(symbol).or_insert(next);
        if index == next {
            self.unit.texts.push(text.into());
            self.unit.symbols.push(symbol);
            self.unit.hints.push(std::cell::Cell::new(0));
        }
        index
    }
    fn resolve(&mut self, word: Word) -> Name {
        let name = &self.program.words[word];
        for (hops, locals) in self.scopes.iter().rev().enumerate() {
            if let Ok(slot) = locals.binary_search_by(|local| local.as_str().cmp(name)) {
                return if hops == 0 {
                    Name::Local(slot as u32)
                } else {
                    Name::Outer(hops as u16, slot as u32)
                };
            }
        }
        Name::Global(self.scopes.len() as u16, self.text(word))
    }
    fn node(&self, id: Id) -> &'a ast::Node {
        &self.program.nodes[id]
    }
    fn dependency(&self, id: Id) -> u8 {
        match &self.node(id).form {
            Form::Binary { op, .. } if op != "." => 1,
            Form::Unary(_) | Form::Comparison(_) => 1,
            Form::List => 2,
            Form::Dict => 3,
            Form::Set => 4,
            Form::Assignment(_) => 5,
            Form::For { .. } => 6,
            Form::If => 7,
            Form::While => 8,
            Form::Definition { .. } => 9,
            Form::Import(import)
                if self.program.imports[*import as usize].modules != ["__builtins__"] =>
            {
                10
            }
            _ => 0,
        }
    }
    /// Original Eval of `id`: leaves its value in the accumulator.
    fn expression(&mut self, id: Id, depth: usize) {
        let node_id = id.number();
        let form = &self.node(id).form;
        let enters = !matches!(form, Form::Sequence | Form::Bracket);
        if enters && depth > 1100 {
            self.emit(Op::DepthError);
            return;
        }
        if enters && self.compiled.observed {
            self.emit(Op::Observe {
                node: node_id,
                depth: depth as u32,
            });
        }
        let children = self.program.children(self.node(id));
        match form {
            Form::Literal(literal) => {
                self.blink(id);
                match literal {
                    Literal::Number(x) => self.literal(node_id, Value::Number(x.get())),
                    Literal::Bool(x) => self.literal(node_id, Value::Bool(*x)),
                    Literal::None => self.literal(node_id, Value::None),
                    Literal::Direction(x) => self.literal(node_id, Value::Direction(*x)),
                    _ => {
                        self.emit(Op::LazyLiteral { node: node_id });
                    }
                };
            }
            Form::Name(name) => {
                self.blink(id);
                let name = self.resolve(*name);
                self.emit(Op::Load {
                    node: node_id,
                    name,
                });
            }
            Form::Sequence => {
                let slot = self.compiled.sequence_slots[id.index()];
                self.emit(Op::SeqBegin {
                    slot,
                    capacity: children.len() as u32,
                });
                self.values += 1;
                for &child in children {
                    self.expression(child, depth + 1);
                    self.emit(Op::SeqPush);
                }
                self.emit(Op::SeqEnd { slot });
                self.values -= 1;
            }
            Form::Bracket => self.expression(children[0], depth + 1),
            Form::List | Form::Tuple | Form::Dict | Form::Set => {
                self.enter(id);
                self.expression(children[0], depth + 1);
                let kind = match form {
                    Form::List => Construct::List,
                    Form::Tuple => Construct::Tuple,
                    Form::Dict => Construct::Dict,
                    _ => Construct::Set,
                };
                if !matches!(kind, Construct::Tuple) {
                    self.blink(id);
                }
                self.emit(Op::Construct {
                    kind,
                    node: id.number(),
                });
            }
            Form::Unary(op) => {
                self.enter(id);
                self.expression(children[0], depth + 1);
                let op =
                    if let Some(index) = self.unit.unary.iter().position(|known| *known == **op) {
                        index
                    } else {
                        self.unit.unary.push(op.to_string());
                        self.unit.unary.len() - 1
                    };
                self.emit(Op::Unary {
                    node: node_id,
                    op: op as u8,
                });
                self.blink(id);
            }
            Form::Binary { op, .. } => {
                self.enter(id);
                self.expression(children[0], depth + 1);
                let op = Operator::of(op);
                match op {
                    Operator::And | Operator::Or => {
                        let at = self.emit(Op::AndOr {
                            node: node_id,
                            and: op == Operator::And,
                            end: u32::MAX,
                        });
                        self.values += 1;
                        self.expression(children[1], depth + 1);
                        self.blink(id);
                        self.emit(Op::Binary { node: node_id, op });
                        self.values -= 1;
                        let end = self.pc();
                        self.patch(at, end);
                    }
                    Operator::Dot => {
                        let at = self.emit(Op::DotLeft {
                            namespace: u32::MAX,
                        });
                        self.values += 1;
                        self.expression(children[1], depth + 1);
                        self.blink(id);
                        self.emit(Op::Binary { node: node_id, op });
                        let jump = self.emit(Op::Jump { target: u32::MAX });
                        let namespace = self.pc();
                        self.patch(at, namespace);
                        let member = match self.node(children[1]).form {
                            Form::Name(name) => self.text(name),
                            _ => NO_MEMBER,
                        };
                        let right = children[1].number();
                        self.emit(Op::Namespace {
                            node: node_id,
                            right,
                            member,
                        });
                        self.values -= 1;
                        let end = self.pc();
                        self.patch(jump, end);
                    }
                    _ => {
                        self.emit(Op::Push);
                        self.values += 1;
                        self.expression(children[1], depth + 1);
                        self.blink(id);
                        self.emit(Op::Binary { node: node_id, op });
                        self.values -= 1;
                    }
                }
            }
            Form::Comparison(operators) => {
                let operators = self.program.operators(*operators);
                self.enter(id);
                for child in children {
                    self.expression(*child, depth + 1);
                    self.emit(Op::Push);
                    self.values += 1;
                }
                let start = self.unit.comparisons.len() as u32;
                self.unit
                    .comparisons
                    .extend(operators.iter().map(|op| Operator::of(op)));
                self.blink(id);
                self.emit(Op::Compare {
                    node: node_id,
                    start,
                    count: children.len() as u32,
                });
                self.values -= children.len() as u32;
            }
            Form::Assignment(op) => {
                self.enter(id);
                self.expression(children[1], depth + 1);
                self.blink(id);
                self.emit(Op::AssignRhs { node: node_id });
                self.values += 1;
                self.assign(children[0], AssignOp::of(op), depth);
                self.emit(Op::SetNone);
            }
            Form::Call => {
                // Every call target sets the current node again before any
                // error or yield, so the call's own entry is unobservable.
                if depth + 1 > 1100 {
                    self.enter(id);
                }
                self.expression(children[0], depth + 1);
                self.emit(Op::CallTarget { node: node_id });
                self.values += 2;
                self.expression(children[1], depth + 1);
                self.blink(id);
                self.emit(Op::CallArguments { node: node_id });
                self.emit(Op::Invoke { node: node_id });
                self.values -= 2;
            }
            Form::Definition { name, is_static } => {
                let target = self.resolve(*name);
                let text = self.text(*name);
                self.blink(id);
                self.emit(Op::Define {
                    node: node_id,
                    function: children[0].number(),
                    name: target,
                    is_static: *is_static,
                    text,
                });
            }
            Form::If | Form::While => {
                self.enter(id);
                let looping = matches!(form, Form::While);
                let condition = self.condition(children[0]);
                let first = self.test(condition, children[0], depth, true, id);
                let body = self.pc();
                self.patch(first, body);
                if looping {
                    self.loops.push(Loop {
                        start: self.pc(),
                        values: self.values,
                        iterators: self.iterators,
                        resume_iterators: self.iterators,
                        exit_patches: vec![],
                        resume_patches: vec![],
                    });
                }
                if looping {
                    self.expression(children[1], depth + 1);
                } else {
                    self.statements(children[1], depth + 1);
                }
                let mut exits = vec![];
                let mut falses = vec![first];
                let mut pending = None;
                if looping {
                    let next = self.emit(Op::LoopNext {
                        node: node_id,
                        target: u32::MAX,
                    });
                    let again = self.pc();
                    self.patch(next, again);
                    let repeat = self.test(condition, children[0], depth, false, id);
                    self.patch(repeat, body);
                    falses.push(repeat);
                    let mut current = self.loops.pop().unwrap();
                    for at in std::mem::take(&mut current.resume_patches) {
                        self.patch(at, next as u32);
                    }
                    exits.extend(std::mem::take(&mut current.exit_patches));
                    pending = Some((current, next as u32));
                } else {
                    self.emit(Op::SetNone);
                    exits.push(self.emit(Op::Jump { target: u32::MAX }));
                }
                let otherwise = self.pc();
                for at in falses {
                    self.patch(at, otherwise);
                }
                if children.len() > 2 {
                    self.statements(children[2], depth + 1);
                }
                self.emit(Op::SetNone);
                let end = self.pc();
                for at in exits {
                    self.patch(at, end);
                }
                if let Some((current, resume)) = pending {
                    self.record(&current, resume, otherwise, end);
                }
            }
            Form::For { pattern } => {
                self.enter(id);
                self.expression(children[0], depth + 1);
                self.emit(Op::ForSetup { node: node_id });
                self.iterators += 1;
                self.loops.push(Loop {
                    start: self.pc(),
                    values: self.values,
                    iterators: self.iterators - 1,
                    resume_iterators: self.iterators,
                    exit_patches: vec![],
                    resume_patches: vec![],
                });
                let next = self.emit(Op::ForNext { exit: u32::MAX });
                self.values += 1;
                self.assign(*pattern, AssignOp::Set, depth);
                self.blink(id);
                self.expression(children[1], depth + 1);
                let done = self.pc() as usize;
                if self.compiled.observed {
                    self.emit(Op::Observe {
                        node: node_id,
                        depth: depth as u32,
                    });
                }
                self.emit(Op::ForBodyDone {
                    node: node_id,
                    target: next as u32,
                });
                let mut current = self.loops.pop().unwrap();
                for at in std::mem::take(&mut current.resume_patches) {
                    self.patch(at, done as u32);
                }
                self.iterators -= 1;
                let end = self.pc();
                self.patch(next, end);
                for at in &current.exit_patches {
                    self.patch(*at, end);
                }
                self.record(&current, done as u32, end, end);
            }
            Form::Pass => {
                self.enter(id);
                self.blink(id);
                self.emit(Op::Pass);
            }
            Form::Global => {
                self.enter(id);
                self.emit(Op::Yield);
            }
            Form::Break | Form::Continue => {
                self.enter(id);
                self.blink(id);
                self.emit(Op::Flow);
                let resume = matches!(form, Form::Continue);
                if let Some(current) = self.loops.last() {
                    let values = current.values;
                    let iterators = if resume {
                        current.resume_iterators
                    } else {
                        current.iterators
                    };
                    let at = self.emit(Op::Break {
                        values,
                        iterators,
                        target: u32::MAX,
                    });
                    let current = self.loops.last_mut().unwrap();
                    if resume {
                        current.resume_patches.push(at);
                    } else {
                        current.exit_patches.push(at);
                    }
                } else {
                    self.emit(Op::UnresolvedFlow {
                        node: node_id,
                        kind: u8::from(resume),
                    });
                }
            }
            Form::Return => {
                self.enter(id);
                if let Some(child) = children.first() {
                    self.expression(*child, depth + 1);
                } else {
                    self.emit(Op::SetNone);
                }
                self.blink(id);
                self.emit(Op::Flow);
                if self.function {
                    self.emit(Op::Return { node: node_id });
                } else {
                    self.emit(Op::UnresolvedFlow {
                        node: node_id,
                        kind: 2,
                    });
                }
            }
            Form::Function(_) => {
                self.enter(id);
                self.emit(Op::Fail {
                    key: "unsupported_direct_function_entry",
                });
            }
            Form::Import(_) => {
                let dependency = self.dependency(id) != 0;
                self.blink(id);
                self.emit(Op::Import {
                    node: node_id,
                    dependency,
                });
                self.values += 1;
                self.emit(Op::ImportNext {
                    node: node_id,
                    depth: depth as u32,
                });
                self.values -= 1;
            }
        }
    }
    fn record(&mut self, current: &Loop, resume: u32, end: u32, exit: u32) {
        self.unit.loops.push(LoopRange {
            start: current.start,
            end,
            values: current.values,
            iterators: current.iterators,
            resume_iterators: current.resume_iterators,
            resume,
            exit,
        });
    }
    /// A block whose value the original overwrites (BranchDone or the function
    /// boundary) before any yield: its statement-value sequence is unobservable.
    fn statements(&mut self, id: Id, depth: usize) {
        if matches!(self.node(id).form, Form::Sequence) {
            for &child in self.program.children(self.node(id)) {
                self.expression(child, depth + 1);
            }
        } else {
            self.expression(id, depth);
        }
    }
    fn blink(&mut self, id: Id) {
        if self.compiled.observed {
            self.emit(Op::Blink { node: id.number() });
        }
    }
    fn literal(&mut self, node: u32, value: Value) {
        self.emit(Op::Literal { node, value });
    }
    fn enter(&mut self, id: Id) {
        let dependency = self.dependency(id);
        self.emit(Op::Enter {
            node: id.number(),
            dependency,
        });
    }
    /// Original BranchCondition: literal conditions are tested without entry.
    fn condition(&self, mut id: Id) -> Option<Condition> {
        while matches!(self.node(id).form, Form::Bracket)
            && !self.program.children(self.node(id)).is_empty()
        {
            id = self.program.children(self.node(id))[0];
        }
        let Form::Literal(literal) = &self.node(id).form else {
            return None;
        };
        Some(match literal {
            Literal::Number(x) => Condition::Literal(Value::Number(x.get())),
            Literal::Bool(x) => Condition::Literal(Value::Bool(*x)),
            Literal::None => Condition::Literal(Value::None),
            Literal::Direction(x) => Condition::Literal(Value::Direction(*x)),
            _ => Condition::Lazy(id.number()),
        })
    }
    fn test(
        &mut self,
        condition: Option<Condition>,
        child: Id,
        depth: usize,
        charge: bool,
        parent: Id,
    ) -> usize {
        let condition = condition.unwrap_or_else(|| {
            self.expression(child, depth + 1);
            Condition::Value
        });
        if self.compiled.observed && !matches!(condition, Condition::Value) {
            self.emit(Op::Achievement {
                key: "INFINITE_LOOP",
            });
        }
        self.blink(parent);
        self.emit(Op::Test {
            condition,
            charge,
            then: u32::MAX,
            otherwise: u32::MAX,
        })
    }
    /// Original Assign task: the assigned value is on top of the operand stack.
    fn assign(&mut self, id: Id, op: AssignOp, depth: usize) {
        let children = self.program.children(self.node(id));
        match &self.node(id).form {
            Form::Name(name) => {
                let name = self.resolve(*name);
                self.emit(Op::Store {
                    node: id.number(),
                    name,
                    op,
                });
                self.values -= 1;
            }
            Form::Bracket => self.assign(children[0], op, depth),
            Form::List | Form::Tuple => {
                let elements = self.program.children(self.node(children[0]));
                self.emit(Op::Unpack {
                    count: elements.len() as u32,
                });
                self.values += elements.len() as u32;
                self.values -= 1;
                for &element in elements {
                    self.assign(element, op, depth);
                }
            }
            Form::Binary { op: target, .. } => {
                self.expression(children[0], depth + 1);
                match &**target {
                    "." => {
                        let member = match self.node(children[1]).form {
                            Form::Name(name) => self.text(name),
                            _ => NO_MEMBER,
                        };
                        self.emit(Op::AssignAttribute {
                            node: id.number(),
                            member,
                            op,
                        });
                        self.values -= 1;
                    }
                    "[]" => {
                        self.emit(Op::Push);
                        self.values += 1;
                        self.expression(children[1], depth + 1);
                        self.emit(Op::AssignIndex { op });
                        self.values -= 2;
                    }
                    _ => {
                        self.emit(Op::Fail {
                            key: "error_assign_type_mismatch",
                        });
                        self.values -= 1;
                    }
                }
            }
            _ => {
                self.emit(Op::Fail {
                    key: "error_assign_type_mismatch",
                });
                self.values -= 1;
            }
        }
    }
}
