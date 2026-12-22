//! The variables of a module or bag. Every drone has its own copy of them, so
//! what never differs between copies is kept once.
use super::Value;
use super::names::SymbolHasher;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;
use std::rc::Rc;

/// The names in a namespace by place, and their places.
#[derive(Clone, Debug, Default)]
struct Names {
    /// `NOBODY` in the places that `arrange` left for names to come.
    symbols: Vec<Cell<u32>>,
    places: RefCell<HashMap<u32, u32, BuildHasherDefault<SymbolHasher>>>,
    /// Whether `Namespace::arrange` ordered them. Then a name that one of the
    /// namespaces with these names adds has its place in all of them, and
    /// those without the field have a gap there.
    arranged: bool,
}
const NOBODY: u32 = u32::MAX;
impl Names {
    fn new(symbols: impl Iterator<Item = u32>, arranged: bool) -> Self {
        let symbols: Vec<_> = symbols.map(Cell::new).collect();
        Self {
            places: RefCell::new(symbols.iter().map(Cell::get).zip(0..).collect()),
            symbols,
            arranged,
        }
    }
    /// The same names with places for some more.
    fn with_room(&self) -> Self {
        let mut names = self.clone();
        let known = names.symbols.len();
        let room = known + known / 4 + 64;
        names.symbols.resize(room, Cell::new(NOBODY));
        names
    }
}

/// A namespace field. Its name is the interned symbol: `Heap::symbol_name`.
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub symbol: u32,
    pub value: Value,
    pub is_static: bool,
}

/// What is known of a field besides its value: whether it is static, whether
/// the namespace does not have it at all, and one more than the number of the
/// script function that the value is, if that function's names resolve in this
/// namespace. Zero when that is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags(u16);
impl Flags {
    const GAP: Self = Self(2);
    #[inline(always)]
    pub fn new(is_static: bool, callee: u16) -> Self {
        Self(callee << 2 | u16::from(is_static))
    }
    #[inline(always)]
    pub fn is_static(self) -> bool {
        self.0 & 1 != 0
    }
    #[inline(always)]
    pub fn callee(self) -> u16 {
        self.0 >> 2
    }
    /// The number to keep for function `number`; zero when it is too large.
    pub fn callee_of(number: u32) -> u16 {
        u16::try_from(number + 1)
            .ok()
            .filter(|callee| *callee < 1 << 14)
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Namespace {
    /// `Unassigned` in gaps, too.
    values: Vec<Value>,
    flags: Vec<Cell<Flags>>,
    names: Rc<Names>,
    /// How many of them are gaps.
    gaps: usize,
    /// Counts sets, wrapping.
    pub version: u32,
}
impl Namespace {
    pub(crate) fn len(&self) -> usize {
        self.values.len() - self.gaps
    }
    /// The fields in the order they were first set, unless arranged.
    pub fn fields(&self) -> impl Iterator<Item = Binding> + '_ {
        (0..self.values.len())
            .filter(|place| self.has(*place))
            .map(|place| self.field(place))
    }
    /// The field at a place that is not a gap.
    #[inline]
    pub(crate) fn field(&self, place: usize) -> Binding {
        Binding {
            symbol: self.names.symbols[place].get(),
            value: self.values[place],
            is_static: self.flags[place].get().is_static(),
        }
    }
    /// The values by place, with `Unassigned` in gaps.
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
    #[inline(always)]
    fn has(&self, place: usize) -> bool {
        let known = self.values.get(place);
        known.is_some_and(|value| {
            *value != Value::Unassigned || self.flags[place].get() != Flags::GAP
        })
    }
    #[inline]
    pub(crate) fn find(&self, symbol: u32) -> Option<usize> {
        let place = *self.names.places.borrow().get(&symbol)? as usize;
        self.has(place).then_some(place)
    }
    #[inline(always)]
    fn is_at(&self, symbol: u32, place: usize) -> bool {
        let known = self.names.symbols.get(place);
        known.is_some_and(|known| known.get() == symbol)
    }
    /// The place of `symbol`, which is most likely `hint`.
    #[inline(always)]
    pub(crate) fn place(&self, symbol: u32, hint: usize) -> Option<usize> {
        if self.is_at(symbol, hint) {
            return self.has(hint).then_some(hint);
        }
        self.find(symbol)
    }
    #[inline(always)]
    pub(crate) fn set(&mut self, place: usize, value: Value, flags: Flags) {
        self.values[place] = value;
        // Most sets change nothing here, and then the line stays clean.
        let known = &self.flags[place];
        if known.get() != flags {
            debug_assert!(known.get() != Flags::GAP);
            known.set(flags);
        }
        self.version = self.version.wrapping_add(1);
    }
    /// Adds a field, whose place is most likely `hint` if others have it, and
    /// returns its place.
    pub(crate) fn add(&mut self, symbol: u32, hint: usize, value: Value, flags: Flags) -> usize {
        let place = if self.is_at(symbol, hint) {
            hint
        } else {
            self.new_place(symbol)
        };
        if place < self.values.len() {
            self.gaps -= 1;
        } else {
            self.gaps += place - self.values.len();
            self.values.resize(place + 1, Value::Unassigned);
            self.flags.resize(place + 1, Cell::new(Flags::GAP));
        }
        self.values[place] = value;
        self.flags[place].set(flags);
        self.version = self.version.wrapping_add(1);
        place
    }
    /// The place of a name, which may be new to all with the same names.
    #[inline(never)]
    fn new_place(&mut self, symbol: u32) -> usize {
        let known = self.names.places.borrow().get(&symbol).copied();
        if let Some(place) = known {
            return place as usize;
        }
        let place = self.names.places.borrow().len();
        if !self.names.arranged {
            let names = Rc::make_mut(&mut self.names);
            names.symbols.push(Cell::new(symbol));
        } else {
            if place == self.names.symbols.len() {
                self.names = Rc::new(self.names.with_room());
            }
            self.names.symbols[place].set(symbol);
        }
        let mut places = self.names.places.borrow_mut();
        places.insert(symbol, place as u32);
        place
    }
    /// Fills an empty namespace with `values` for the names of `source`, or
    /// for the first of them, as if each was set.
    pub(super) fn fill(&mut self, source: &Self, values: Vec<Value>) {
        debug_assert!(self.values.is_empty() && self.version == 0);
        let count = values.len();
        self.names = if count == source.values.len() {
            Rc::clone(&source.names)
        } else {
            let symbols = source.names.symbols[..count].iter().map(Cell::get);
            Rc::new(Names::new(symbols, source.names.arranged))
        };
        self.flags = source.flags[..count].to_vec();
        self.values = values;
        let gap = |flags: &&Cell<Flags>| flags.get() == Flags::GAP;
        self.gaps = self.flags.iter().filter(gap).count();
        self.version = self.len() as u32;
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
        self.gaps = source.gaps;
        self.version = self.len() as u32;
        !self.values.contains(&Value::Null)
    }
    /// Moves the names in `order` to the front, once, with gaps for those that
    /// are not set yet. Copies keep the order, so names that are used together
    /// share cache lines in every drone.
    pub(super) fn arrange(&mut self, order: &[u32]) {
        if self.names.arranged {
            return;
        }
        let known = std::mem::take(&mut self.names);
        let first = order.iter().copied();
        let mut symbols: Vec<u32> = Vec::with_capacity(known.symbols.len() + order.len());
        let mut placed = HashSet::<_, BuildHasherDefault<SymbolHasher>>::default();
        for symbol in first.chain(known.symbols.iter().map(Cell::get)) {
            if placed.insert(symbol) {
                symbols.push(symbol);
            }
        }
        let places = known.places.borrow();
        let before = |symbol| places.get(symbol).map(|place| *place as usize);
        let value = |place: Option<usize>| place.map_or(Value::Unassigned, |at| self.values[at]);
        let flags = |place: Option<usize>| place.map_or(Flags::GAP, |at| self.flags[at].get());
        let values = symbols.iter().map(|symbol| value(before(symbol))).collect();
        let flags = symbols.iter().map(|symbol| flags(before(symbol)));
        let flags = flags.map(Cell::new).collect();
        self.gaps = symbols.len() - places.len();
        (self.values, self.flags) = (values, flags);
        self.names = Rc::new(Names::new(symbols.into_iter(), true).with_room());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn listed(names: &Namespace) -> Vec<(u32, Value)> {
        names.fields().map(|own| (own.symbol, own.value)).collect()
    }
    #[test]
    fn copies_add_names_in_shared_places() {
        let number = |number: u32| Value::Number(f64::from(number));
        let mut first = Namespace::default();
        for symbol in 0..5 {
            first.add(symbol, 0, number(symbol), Flags::new(symbol == 3, 0));
        }
        first.arrange(&[4, 9, 2, 4]);
        assert_eq!(first.len(), 5);
        let order = [4, 2, 0, 1, 3].map(|symbol| (symbol, number(symbol)));
        assert_eq!(listed(&first), order);
        assert_eq!((first.find(9), first.place(9, 1)), (None, None));
        let mut copies = [0; 3].map(|_| {
            let mut copy = Namespace::default();
            assert!(copy.outline(&first));
            copy
        });
        // Far more names than there is room for, in another order each.
        for (own, copy) in (1..).zip(&mut copies) {
            for index in 0..500 {
                let symbol = 9 + index * own % 503;
                assert_eq!(copy.place(symbol, 7), None);
                let place = copy.add(symbol, 7, number(symbol), Flags::default());
                assert_eq!(copy.place(symbol, 7), Some(place));
                copy.set(place, number(symbol + 1), Flags::new(true, 3));
            }
            assert_eq!(copy.len(), 505);
        }
        assert_eq!(first.len(), 5);
        for (own, copy) in (1..).zip(&copies) {
            let mut fields = listed(copy);
            fields.sort_by_key(|(symbol, _)| *symbol);
            let mut expected: Vec<_> = (0..5).map(|symbol| (symbol, number(symbol))).collect();
            let added = (0..500).map(|index| 9 + index * own % 503);
            expected.extend(added.map(|symbol| (symbol, number(symbol + 1))));
            expected.sort_by_key(|(symbol, _)| *symbol);
            assert_eq!(fields, expected);
            let mut full = Namespace::default();
            full.fill(copy, copy.values().to_vec());
            assert_eq!((full.len(), listed(&full)), (copy.len(), listed(copy)));
            let mut part = Namespace::default();
            part.fill(copy, copy.values()[..100].to_vec());
            assert!(part.find(9).is_some() && listed(copy).starts_with(&listed(&part)));
        }
    }
}
