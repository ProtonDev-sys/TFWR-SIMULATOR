use crate::lexer::Kind;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
};

pub type Id = usize;
/// An operator as the source spells it: `not in` may have more white space.
pub type Op = Cow<'static, str>;

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Number(f64),
    Text(Vec<u16>),
    Bool(bool),
    None,
    Direction(u8),
    Bag(String),
    Resource { bag: String, name: String },
}

#[derive(Clone, Debug)]
pub enum Form {
    Sequence,
    Literal(Literal),
    Name(String),
    Binary {
        op: Op,
        category: Kind,
    },
    Unary(Op),
    Comparison(Vec<Op>),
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
        name: String,
        is_static: bool,
    },
    Function {
        name: String,
        parameters: Vec<String>,
        locals: BTreeSet<String>,
    },
    Import {
        modules: Vec<String>,
        unpack: bool,
        unpack_all: bool,
        variables: Vec<String>,
        is_static: bool,
    },
    Global,
    Pass,
    Break,
    Continue,
    Return,
    Call,
}

/// The children of a node. Most have at most two, which need no memory.
#[derive(Clone)]
pub enum Children {
    None,
    One(Id),
    Two([Id; 2]),
    Many(Vec<Id>),
}
impl Deref for Children {
    type Target = [Id];
    #[inline]
    fn deref(&self) -> &[Id] {
        match self {
            Self::None => &[],
            Self::One(id) => std::slice::from_ref(id),
            Self::Two(ids) => ids,
            Self::Many(ids) => ids,
        }
    }
}
impl From<Vec<Id>> for Children {
    fn from(ids: Vec<Id>) -> Self {
        match ids[..] {
            [] => Self::None,
            [id] => Self::One(id),
            [first, second] => Self::Two([first, second]),
            _ => Self::Many(ids),
        }
    }
}
impl From<[Id; 1]> for Children {
    fn from([id]: [Id; 1]) -> Self {
        Self::One(id)
    }
}
impl From<[Id; 2]> for Children {
    fn from(ids: [Id; 2]) -> Self {
        Self::Two(ids)
    }
}
impl<'a> IntoIterator for &'a Children {
    type Item = &'a Id;
    type IntoIter = std::slice::Iter<'a, Id>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl std::fmt::Debug for Children {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub form: Form,
    pub start: i32,
    pub end: i32,
    pub children: Children,
}

#[derive(Clone, Debug)]
pub struct Program {
    pub nodes: Vec<Node>,
    pub root: Id,
    pub globals: BTreeSet<String>,
    pub variables: BTreeSet<String>,
    pub wildcard_modules: BTreeSet<String>,
    pub functions: BTreeMap<String, Id>,
    /// Nodes visited by a walk of `children` from the root, counted once per
    /// visit: the size a leaderboard charges against its code budget.
    pub tree_size: usize,
}

#[derive(Default)]
pub struct Environment {
    pub members: BTreeMap<String, BTreeMap<String, Literal>>,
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

pub fn constant(name: &str) -> Option<Literal> {
    Some(match name {
        "True" => Literal::Bool(true),
        "False" => Literal::Bool(false),
        "None" => Literal::None,
        "North" => Literal::Direction(0),
        "East" => Literal::Direction(1),
        "South" => Literal::Direction(2),
        "West" => Literal::Direction(3),
        bag if BAGS.contains(&bag) => Literal::Bag(bag.into()),
        _ => return None,
    })
}
