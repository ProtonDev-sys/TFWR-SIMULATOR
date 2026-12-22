//! The variables of a module or bag. Every drone has its own copy of them, so
//! what never differs between copies is kept once.
use super::Value;
use super::names::SymbolHasher;
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::rc::Rc;

/// The names in a namespace by place, and their places.
#[derive(Clone, Debug, Default)]
struct Names {
    symbols: Vec<u32>,
    places: HashMap<u32, u32, BuildHasherDefault<SymbolHasher>>,
    /// Whether `Namespace::arrange` ordered them.
    arranged: bool,
}

/// A namespace field. Its name is the interned symbol: `Heap::symbol_name`.
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub symbol: u32,
    pub value: Value,
    pub is_static: bool,
}

/// What is known of a field besides its value: whether it is static, and one
/// more than the number of the script function that the value is, if that
/// function's names resolve in this namespace. Zero when that is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags(u16);
impl Flags {
    #[inline(always)]
    pub fn new(is_static: bool, callee: u16) -> Self {
        Self(callee << 1 | u16::from(is_static))
    }
    #[inline(always)]
    pub fn is_static(self) -> bool {
        self.0 & 1 != 0
    }
    #[inline(always)]
    pub fn callee(self) -> u16 {
        self.0 >> 1
    }
    /// The number to keep for function `number`; zero when it is too large.
    pub fn callee_of(number: u32) -> u16 {
        u16::try_from(number + 1)
            .ok()
            .filter(|callee| *callee < 1 << 15)
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Namespace {
    values: Vec<Value>,
    flags: Vec<Cell<Flags>>,
    names: Rc<Names>,
    /// Counts sets, wrapping.
    pub version: u32,
}
impl Namespace {
    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }
    /// The fields in the order they were first set, unless arranged.
    pub fn fields(&self) -> impl Iterator<Item = Binding> + '_ {
        (0..self.values.len()).map(|place| self.field(place))
    }
    #[inline]
    pub(crate) fn field(&self, place: usize) -> Binding {
        Binding {
            symbol: self.names.symbols[place],
            value: self.values[place],
            is_static: self.flags[place].get().is_static(),
        }
    }
    pub(crate) fn values(&self) -> &[Value] {
        &self.values
    }
    pub(super) fn values_mut(&mut self) -> &mut Vec<Value> {
        &mut self.values
    }
    #[inline(always)]
    pub(crate) fn flags(&self, place: usize) -> &Cell<Flags> {
        &self.flags[place]
    }
    #[inline]
    pub(crate) fn find(&self, symbol: u32) -> Option<usize> {
        self.names.places.get(&symbol).map(|place| *place as usize)
    }
    /// The place of `symbol`, which is most likely `hint`.
    #[inline(always)]
    pub(crate) fn place(&self, symbol: u32, hint: usize) -> Option<usize> {
        if self.names.symbols.get(hint) == Some(&symbol) {
            return Some(hint);
        }
        self.find(symbol)
    }
    #[inline(always)]
    pub(crate) fn set(&mut self, place: usize, value: Value, flags: Flags) {
        self.values[place] = value;
        // Most sets change nothing here, and then the line stays clean.
        let known = &self.flags[place];
        if known.get() != flags {
            known.set(flags);
        }
        self.version = self.version.wrapping_add(1);
    }
    pub(crate) fn push(&mut self, symbol: u32, value: Value, flags: Flags) {
        let names = Rc::make_mut(&mut self.names);
        names.places.insert(symbol, self.values.len() as u32);
        names.symbols.push(symbol);
        self.values.push(value);
        self.flags.push(Cell::new(flags));
        self.version = self.version.wrapping_add(1);
    }
    /// Fills an empty namespace with `values` for the names of `source`, or
    /// for the first of them, as if each was set.
    pub(super) fn fill(&mut self, source: &Self, values: Vec<Value>) {
        debug_assert!(self.values.is_empty() && self.version == 0);
        let count = values.len();
        self.names = if count == source.len() {
            Rc::clone(&source.names)
        } else {
            let symbols = source.names.symbols[..count].to_vec();
            let places = (0..).zip(&symbols);
            Rc::new(Names {
                places: places.map(|(place, symbol)| (*symbol, place)).collect(),
                symbols,
                arranged: false,
            })
        };
        self.flags = source.flags[..count].to_vec();
        self.values = values;
        self.version = count as u32;
    }
    /// Fills a namespace like `source`, with nothing in place of objects.
    /// False if a value cannot be copied.
    pub(super) fn outline(&mut self, source: &Self) -> bool {
        self.values.clear();
        self.values.extend(source.values.iter().map(|value| {
            if value.object().is_some() {
                Value::Unassigned
            } else {
                *value
            }
        }));
        self.flags.clone_from(&source.flags);
        self.names = Rc::clone(&source.names);
        self.version = self.values.len() as u32;
        !self.values.contains(&Value::Null)
    }
    /// Moves the names in `order` to the front, once. Copies keep the order,
    /// so names that are used together share cache lines in every drone.
    pub(super) fn arrange(&mut self, order: &[u32]) {
        if self.names.arranged {
            return;
        }
        let known = std::mem::take(&mut self.names);
        let mut moved = vec![false; self.values.len()];
        let mut places = Vec::with_capacity(self.values.len());
        let first = order.iter().filter_map(|symbol| known.places.get(symbol));
        for &place in first {
            if !std::mem::replace(&mut moved[place as usize], true) {
                places.push(place as usize);
            }
        }
        places.extend((0..moved.len()).filter(|place| !moved[*place]));
        self.values = places.iter().map(|place| self.values[*place]).collect();
        self.flags = places
            .iter()
            .map(|place| self.flags[*place].clone())
            .collect();
        let symbols: Vec<_> = places.iter().map(|place| known.symbols[*place]).collect();
        self.names = Rc::new(Names {
            places: symbols.iter().copied().zip(0..).collect(),
            symbols,
            arranged: true,
        });
    }
}
