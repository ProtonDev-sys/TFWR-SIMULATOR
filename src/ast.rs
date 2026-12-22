use crate::lexer::Kind;
use std::{
    collections::BTreeSet,
    fmt,
    ops::{Deref, Index, IndexMut},
    sync::RwLock,
};

/// The number of a node in its program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Id(u32);
impl Id {
    #[inline]
    pub(crate) fn new(index: usize) -> Self {
        Self(index as u32)
    }
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
    #[inline]
    pub fn number(self) -> u32 {
        self.0
    }
}
impl From<u32> for Id {
    #[inline]
    fn from(number: u32) -> Self {
        Self(number)
    }
}
impl Index<Id> for Vec<Node> {
    type Output = Node;
    #[inline]
    fn index(&self, id: Id) -> &Node {
        &self[id.index()]
    }
}
impl IndexMut<Id> for Vec<Node> {
    #[inline]
    fn index_mut(&mut self, id: Id) -> &mut Node {
        &mut self[id.index()]
    }
}

/// A name in a program, as its number in the program's `Words`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Word(u32);
impl Word {
    pub(crate) fn new(number: u32) -> Self {
        Self(number)
    }
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
    /// The builtin function of this name, as its place in `BUILTINS`.
    #[inline]
    pub fn builtin(self) -> Option<u16> {
        (self.index() < BUILTINS.len()).then_some(self.0 as u16)
    }
    /// The value of a name that always has the same one.
    #[inline]
    pub fn constant(self) -> Option<Literal> {
        let index = self.index().checked_sub(BUILTINS.len())?;
        Some(match index {
            0 => Literal::Bool(true),
            1 => Literal::Bool(false),
            2 => Literal::None,
            3..=6 => Literal::Direction(index as u8 - 3),
            7..=12 => Literal::Bag(index as u8 - 7),
            _ => return None,
        })
    }
}
/// The names with a value of their own, before those of `BAGS`.
const CONSTANTS: &[&str] = &["True", "False", "None", "North", "East", "South", "West"];

/// The names of a program, each once. Every program has the builtin functions
/// and the constants, and they come first.
#[derive(Clone, Debug)]
pub struct Words {
    text: String,
    /// Where each name ends.
    ends: Vec<u32>,
}
impl Default for Words {
    fn default() -> Self {
        let mut words = Self {
            text: String::with_capacity(1 << 12),
            ends: Vec::with_capacity(1 << 8),
        };
        for name in Self::known() {
            words.text.push_str(name);
            words.end();
        }
        words
    }
}
impl Words {
    /// The names every program has.
    pub fn known() -> impl Iterator<Item = &'static str> {
        [BUILTINS, CONSTANTS, BAGS].into_iter().flatten().copied()
    }
    /// Adds a name in UTF-16 that is not among them yet.
    pub fn add(&mut self, name: &[u16]) -> Word {
        if name.iter().all(|unit| *unit < 128) {
            let ascii = name.iter().map(|unit| char::from(*unit as u8));
            self.text.extend(ascii);
        } else {
            self.text.push_str(&String::from_utf16_lossy(name));
        }
        self.end()
    }
    fn end(&mut self) -> Word {
        self.ends.push(self.text.len() as u32);
        Word(self.ends.len() as u32 - 1)
    }
    /// How many there are.
    pub fn count(&self) -> usize {
        self.ends.len()
    }
}
impl Index<Word> for Words {
    type Output = str;
    #[inline]
    fn index(&self, word: Word) -> &str {
        let start = match word.index() {
            0 => 0,
            index => self.ends[index - 1] as usize,
        };
        &self.text[start..self.ends[word.index()] as usize]
    }
}

/// An operator as the source spells it: `not in` may have more white space.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Op(u16);
const OPERATORS: &[&str] = &[
    "[]", ".", "=", "==", "+", "-", "+=", "-=", "and", "or", "not", "<", ">", "<=", ">=", "!=",
    "in", "not in", "*", "/", "//", "%", "**", "*=", "/=", "//=", "%=",
];
/// Other spellings, in the order they were first seen.
static SPELLINGS: RwLock<Vec<&str>> = RwLock::new(Vec::new());
impl Op {
    pub const INDEX: Self = Self(0);
    pub const DOT: Self = Self(1);
    pub const MINUS: Self = Self(5);

    pub fn new(text: &[u16]) -> Self {
        let same = |name: &&str| {
            name.len() == text.len() && name.bytes().map(u16::from).eq(text.iter().copied())
        };
        if let Some(index) = OPERATORS.iter().position(same) {
            return Self(index as u16);
        }
        let text = String::from_utf16_lossy(text);
        let mut spellings = SPELLINGS.write().expect("operators");
        let known = spellings.iter().position(|name| **name == text);
        let index = known.unwrap_or_else(|| {
            assert!(OPERATORS.len() + spellings.len() < usize::from(u16::MAX));
            spellings.push(Box::leak(text.into()));
            spellings.len() - 1
        });
        Self((OPERATORS.len() + index) as u16)
    }
}
impl Deref for Op {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        let index = usize::from(self.0);
        match OPERATORS.get(index) {
            Some(text) => text,
            None => SPELLINGS.read().expect("operators")[index - OPERATORS.len()],
        }
    }
}
impl PartialEq<str> for Op {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        **self == *other
    }
}
impl PartialEq<&str> for Op {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        **self == **other
    }
}
impl fmt::Debug for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}
impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

/// A number that needs no more alignment than what else is in a node.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(Rust, packed(4))]
pub struct Number(f64);
impl Number {
    #[inline]
    pub fn get(self) -> f64 {
        self.0
    }
}
impl From<f64> for Number {
    fn from(number: f64) -> Self {
        Self(number)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Literal {
    Number(Number),
    /// One of the program's `texts`.
    Text(u32),
    Bool(bool),
    None,
    Direction(u8),
    /// One of `BAGS`.
    Bag(u8),
    Resource {
        bag: u8,
        name: Word,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Form {
    Sequence,
    Literal(Literal),
    Name(Word),
    Binary {
        op: Op,
        category: Kind,
    },
    Unary(Op),
    Comparison(Operators),
    Bracket,
    List,
    Tuple,
    Dict,
    Set,
    Assignment(Op),
    If,
    While,
    For {
        pattern: Id,
    },
    Definition {
        name: Word,
        is_static: bool,
    },
    /// One of the program's `functions`.
    Function(u32),
    /// One of the program's `imports`.
    Import(u32),
    Global,
    Pass,
    Break,
    Continue,
    Return,
    Call,
}

/// The operators of a comparison, among the program's `operators`.
#[derive(Clone, Copy, Debug)]
pub struct Operators {
    pub first: u32,
    pub count: u32,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub node: Id,
    pub name: Word,
    pub parameters: Box<[Word]>,
    /// Sorted by their text.
    pub locals: Box<[Word]>,
    /// The function it is defined in.
    pub parent: Option<u32>,
    /// Whether it defines functions itself.
    pub nests: bool,
    /// Whether its own statements import something.
    pub imports: bool,
    /// Whether it is defined at the top level of the module.
    pub global: bool,
}

#[derive(Clone, Debug)]
pub struct Import {
    pub modules: Vec<String>,
    pub unpack: bool,
    pub unpack_all: bool,
    pub variables: Vec<String>,
    pub is_static: bool,
    /// The names it binds, unless it binds all that the module has.
    pub bound: Box<[Word]>,
}

/// The children of a node: see `Program::children`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Children {
    count: u32,
    /// If there are more, the first is the place of all in `Program::lists`.
    ids: [Id; 2],
}
impl From<Id> for Children {
    fn from(id: Id) -> Self {
        Self {
            count: 1,
            ids: [id, Id::default()],
        }
    }
}
impl From<[Id; 2]> for Children {
    fn from(ids: [Id; 2]) -> Self {
        Self { count: 2, ids }
    }
}

/// Programs have very many, and they are the first that is written to memory
/// the process gets.
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub form: Form,
    pub start: i32,
    pub end: i32,
    pub children: Children,
}

const _: () = assert!(size_of::<Node>() == 32);

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub nodes: Vec<Node>,
    /// The children of all nodes with more than two.
    pub lists: Vec<Id>,
    pub root: Id,
    pub words: Words,
    pub texts: Vec<Vec<u16>>,
    pub operators: Vec<Op>,
    /// In the order of the source.
    pub functions: Vec<Function>,
    pub imports: Vec<Import>,
    pub globals: Vec<Word>,
    pub variables: Vec<Word>,
    pub wildcard_modules: BTreeSet<String>,
    /// Nodes visited by a walk of `children` from the root, counted once per
    /// visit: the size a leaderboard charges against its code budget.
    pub tree_size: usize,
    /// Whether some node has a flaw that `parse::validate` reports.
    pub flawed: bool,
    /// Whether so many brackets are in each other that only the reference
    /// interpreter knows whether they are too deep.
    pub deep: bool,
}
impl Program {
    #[inline]
    pub fn children<'a>(&'a self, node: &'a Node) -> &'a [Id] {
        let Children { count, ids } = &node.children;
        let count = *count as usize;
        match ids.get(..count) {
            Some(ids) => ids,
            None => &self.lists[ids[0].index()..][..count],
        }
    }
    /// Children for a new node.
    #[inline]
    pub fn list(&mut self, ids: &[Id]) -> Children {
        match *ids {
            [] => Children::default(),
            [id] => id.into(),
            [first, second] => [first, second].into(),
            _ => {
                let place = Id::new(self.lists.len());
                self.lists.extend_from_slice(ids);
                Children {
                    count: ids.len() as u32,
                    ids: [place, Id::default()],
                }
            }
        }
    }
    pub fn operators(&self, operators: Operators) -> &[Op] {
        let first = operators.first as usize;
        &self.operators[first..first + operators.count as usize]
    }
    /// The name of the function whose node this is.
    pub fn function_name(&self, node: Id) -> &str {
        match self.nodes[node].form {
            Form::Function(number) => &self.words[self.functions[number as usize].name],
            _ => "",
        }
    }
    /// Where a name is among the locals of a function.
    pub fn local(&self, function: u32, name: Word) -> Option<usize> {
        let locals = &self.functions[function as usize].locals;
        if locals.len() <= 32 {
            return locals.iter().position(|local| *local == name);
        }
        let text = &self.words[name];
        locals
            .binary_search_by(|local| self.words[*local].cmp(text))
            .ok()
    }
    /// The last function of this name defined at the top level.
    pub fn function(&self, name: &str) -> Option<&Function> {
        let named = |function: &&Function| function.global && self.words[function.name] == *name;
        self.functions.iter().rev().find(named)
    }
}

/// The members each of `BAGS` has.
#[derive(Default)]
pub struct Environment {
    pub members: [BTreeSet<String>; BAGS.len()],
}

pub const BAGS: &[&str] = &[
    "Items",
    "Entities",
    "Grounds",
    "Unlocks",
    "Leaderboards",
    "Hats",
];
pub const BUILTINS: &[&str] = &[
    "harvest",
    "can_harvest",
    "swap",
    "range",
    "plant",
    "move",
    "can_move",
    "till",
    "get_pos_x",
    "get_pos_y",
    "get_pos_z",
    "get_world_size",
    "get_entity_type",
    "get_ground_type",
    "get_time",
    "get_tick_count",
    "use_item",
    "place",
    "get_water",
    "do_a_flip",
    "change_hat",
    "print",
    "quick_print",
    "len",
    "num_items",
    "get_cost",
    "clear",
    "get_companion",
    "unlock",
    "num_unlocked",
    "leaderboard_run",
    "measure",
    "min",
    "max",
    "abs",
    "str",
    "random",
    "simulate",
    "list",
    "set",
    "dict",
    "set_execution_speed",
    "set_world_size",
    "spawn_drone",
    "num_drones",
    "max_drones",
    "wait_for",
    "has_finished",
    "pet_the_piggy",
    "tap",
    "dig",
    "get_hardness",
    "get_stability",
    "prospect_iron",
    "prospect_quartz",
    "push",
    "can_push",
    "jump",
    "hover",
    "get_hover",
    "append",
    "add",
    "remove",
    "pop",
    "insert",
];

/// Indices into `BUILTINS`, for dispatch without comparing names.
pub mod builtin {
    pub const HARVEST: u16 = 0;
    pub const CAN_HARVEST: u16 = 1;
    pub const SWAP: u16 = 2;
    pub const RANGE: u16 = 3;
    pub const PLANT: u16 = 4;
    pub const MOVE: u16 = 5;
    pub const CAN_MOVE: u16 = 6;
    pub const TILL: u16 = 7;
    pub const GET_POS_X: u16 = 8;
    pub const GET_POS_Y: u16 = 9;
    pub const GET_POS_Z: u16 = 10;
    pub const GET_WORLD_SIZE: u16 = 11;
    pub const GET_ENTITY_TYPE: u16 = 12;
    pub const GET_GROUND_TYPE: u16 = 13;
    pub const GET_TIME: u16 = 14;
    pub const GET_TICK_COUNT: u16 = 15;
    pub const USE_ITEM: u16 = 16;
    pub const PLACE: u16 = 17;
    pub const GET_WATER: u16 = 18;
    pub const DO_A_FLIP: u16 = 19;
    pub const CHANGE_HAT: u16 = 20;
    pub const PRINT: u16 = 21;
    pub const QUICK_PRINT: u16 = 22;
    pub const LEN: u16 = 23;
    pub const NUM_ITEMS: u16 = 24;
    pub const GET_COST: u16 = 25;
    pub const CLEAR: u16 = 26;
    pub const GET_COMPANION: u16 = 27;
    pub const UNLOCK: u16 = 28;
    pub const NUM_UNLOCKED: u16 = 29;
    pub const LEADERBOARD_RUN: u16 = 30;
    pub const MEASURE: u16 = 31;
    pub const MIN: u16 = 32;
    pub const MAX: u16 = 33;
    pub const ABS: u16 = 34;
    pub const STR: u16 = 35;
    pub const RANDOM: u16 = 36;
    pub const SIMULATE: u16 = 37;
    pub const LIST: u16 = 38;
    pub const SET: u16 = 39;
    pub const DICT: u16 = 40;
    pub const SET_EXECUTION_SPEED: u16 = 41;
    pub const SET_WORLD_SIZE: u16 = 42;
    pub const SPAWN_DRONE: u16 = 43;
    pub const NUM_DRONES: u16 = 44;
    pub const MAX_DRONES: u16 = 45;
    pub const WAIT_FOR: u16 = 46;
    pub const HAS_FINISHED: u16 = 47;
    pub const PET_THE_PIGGY: u16 = 48;
    pub const TAP: u16 = 49;
    pub const DIG: u16 = 50;
    pub const GET_HARDNESS: u16 = 51;
    pub const GET_STABILITY: u16 = 52;
    pub const PROSPECT_IRON: u16 = 53;
    pub const PROSPECT_QUARTZ: u16 = 54;
    pub const PUSH: u16 = 55;
    pub const CAN_PUSH: u16 = 56;
    pub const JUMP: u16 = 57;
    pub const HOVER: u16 = 58;
    pub const GET_HOVER: u16 = 59;
    pub const APPEND: u16 = 60;
    pub const ADD: u16 = 61;
    pub const REMOVE: u16 = 62;
    pub const POP: u16 = 63;
    pub const INSERT: u16 = 64;
    /// Scheduler requests that are not script builtins.
    pub const TERMINATED: u16 = 1000;
    pub const ERROR: u16 = 1001;
}
