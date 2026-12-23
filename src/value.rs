//! Script values have cheap handles and arena-owned mutable objects. Structural
//! equality deliberately retains the game's asymmetric sequence rules.
use crate::{
    numeric::{floor, mono_i32},
    script::{RangeIter, ScriptRange, number_compare, number_hash},
};
use std::collections::HashMap;

mod collections;
mod copy;
mod display;
mod elements;
mod gc;
mod names;
mod namespace;
mod places;
#[cfg(test)]
mod tests;
pub mod verify;
pub use copy::{CloneMap, ScopeCloner};
pub use display::ValueFormatter;
pub use elements::{Elements, Items};
pub use gc::{Collection, ScopeRoots};
pub(crate) use namespace::Flags;
pub use namespace::{Binding, Namespace};

/// Ordinal search over UTF-16 code units, including unpaired surrogates.
pub fn contains_utf16(text: &[u16], pattern: &[u16]) -> bool {
    match pattern {
        [] => return true,
        [one] => return text.contains(one),
        _ if pattern.len() > text.len() => return false,
        _ => {}
    }
    if text.len() < 256 || pattern.len() < 4 {
        return text.windows(pattern.len()).any(|window| window == pattern);
    }
    // Horspool shifts keyed on the low byte. Collisions can shorten a skip,
    // while the full UTF-16 comparison determines every actual match.
    let last = pattern.len() - 1;
    let mut skip = [pattern.len(); 256];
    for (i, unit) in pattern[..last].iter().enumerate() {
        skip[(*unit & 255) as usize] = last - i;
    }
    let mut end = last;
    while end < text.len() {
        let unit = text[end];
        if unit == pattern[last] && text[end - last..end] == pattern[..last] {
            return true;
        }
        end += skip[(unit & 255) as usize];
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObjId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StoreId(pub u32);

/// A script value in one word. Numbers are themselves; every other kind is a
/// number no arithmetic produces, a NaN whose upper bits name the kind.
///
/// `==` compares the words: it is identity, not the script's equality.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Value(u64);

/// What a `Value` is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Is {
    Null,
    None,
    Number(f64),
    Bool(bool),
    Char(u16),
    Direction(u8),
    Resource {
        category: u8,
        index: u32,
    },
    /// GroundSO's script equality/hash use its name; tuple hashing instead uses
    /// the retained managed wrapper identity. Variant 0 is the catalogue asset.
    Ground {
        index: u32,
        variant: u32,
    },
    Object(ObjId),
    Unassigned,
}

/// Values from here on are not numbers. The processor's own NaN is below.
const KINDS: u64 = 0xFFF9 << 48;
const PLAIN: u64 = 0xFFF9 << 48;
const CHAR: u64 = PLAIN | 1 << 32;
const BOOL: u64 = 0xFFFA << 48;
const NONE: u64 = 0xFFFB << 48;
const DIRECTION: u64 = 0xFFFC << 48;
const RESOURCE: u64 = 0xFFFD << 48;
const GROUND: u64 = 0xFFFE << 48;
const OBJECT: u64 = 0xFFFF << 48;

/// Constructors are named after the kinds they make.
#[allow(non_snake_case, non_upper_case_globals)]
impl Value {
    pub const Null: Self = Self(PLAIN);
    pub const None: Self = Self(NONE);
    pub const Unassigned: Self = Self(PLAIN | 1);
    /// `number` must be a result of arithmetic or go through `canonical`.
    #[inline(always)]
    pub fn Number(number: f64) -> Self {
        debug_assert!(number.to_bits() < KINDS);
        Self(number.to_bits())
    }
    #[inline(always)]
    pub fn Bool(truth: bool) -> Self {
        Self(BOOL | truth as u64)
    }
    #[inline(always)]
    pub fn Char(unit: u16) -> Self {
        Self(CHAR | unit as u64)
    }
    #[inline(always)]
    pub fn Direction(direction: u8) -> Self {
        Self(DIRECTION | direction as u64)
    }
    #[inline(always)]
    pub fn Resource(category: u8, index: u32) -> Self {
        Self(RESOURCE | (category as u64) << 32 | index as u64)
    }
    #[inline(always)]
    pub fn Object(id: ObjId) -> Self {
        Self(OBJECT | id.0 as u64)
    }
    /// A ground. Scripts hash it by its name: see `Heap::ground`.
    fn Ground(index: u32, variant: u32) -> Self {
        assert!(index < 1 << 16, "ground index");
        Self(GROUND | (index as u64) << 32 | variant as u64)
    }
}

impl Value {
    /// Reduces a number from outside to one `Number` accepts. Only NaNs that
    /// no arithmetic makes from others change.
    pub fn canonical(number: f64) -> f64 {
        if number.to_bits() >= KINDS {
            f64::NAN.copysign(number)
        } else {
            number
        }
    }
    #[inline(always)]
    pub fn kind(self) -> Is {
        if self.0 < KINDS {
            return Is::Number(f64::from_bits(self.0));
        }
        match self.0 & KINDS_MASK {
            BOOL => Is::Bool(self.0 & 1 != 0),
            NONE => Is::None,
            DIRECTION => Is::Direction(self.0 as u8),
            RESOURCE => Is::Resource {
                category: (self.0 >> 32) as u8,
                index: self.0 as u32,
            },
            GROUND => Is::Ground {
                index: (self.0 >> 32) as u32 & 0xFFFF,
                variant: self.0 as u32,
            },
            OBJECT => Is::Object(ObjId(self.0 as u32)),
            _ => match self {
                Self::Null => Is::Null,
                Self::Unassigned => Is::Unassigned,
                _ => Is::Char(self.0 as u16),
            },
        }
    }
    /// The number, if this is one. A bool is not.
    #[inline(always)]
    pub fn plain_number(self) -> Option<f64> {
        if self.0 < KINDS {
            Some(f64::from_bits(self.0))
        } else {
            None
        }
    }
    /// Whether two values are equal to a script when that is certain without
    /// a heap: identity decides unless one is an object, a character, a
    /// ground or unassigned, or they mix a number and a bool. Such a
    /// comparison is one step. Numbers must be compared as such.
    #[inline(always)]
    pub(crate) fn plain_equals(self, other: Self) -> Option<bool> {
        let fixed = |value: Self| (NONE..GROUND).contains(&value.0);
        let simple = |value: Self| value.0 < KINDS || (BOOL..GROUND).contains(&value.0);
        let bools = (BOOL..NONE).contains(&self.0) && (BOOL..NONE).contains(&other.0);
        if fixed(other) && simple(self) || fixed(self) && simple(other) || bools {
            Some(self == other)
        } else {
            None
        }
    }
    /// The word itself, which tells values apart.
    pub(crate) fn word(self) -> u64 {
        self.0
    }
    #[inline]
    pub fn resource(self) -> Option<(u8, u32)> {
        match self.kind() {
            Is::Resource { category, index } => Some((category, index)),
            Is::Ground { index, .. } => Some((2, index)),
            _ => None,
        }
    }
    #[inline(always)]
    pub fn number(self) -> Option<f64> {
        match self.kind() {
            Is::Number(x) => Some(x),
            Is::Bool(x) => Some(f64::from(x)),
            _ => None,
        }
    }
    #[inline(always)]
    pub fn object(self) -> Option<ObjId> {
        if self.0 >= OBJECT {
            Some(ObjId(self.0 as u32))
        } else {
            None
        }
    }
}
const KINDS_MASK: u64 = 0xFFFF << 48;
impl std::fmt::Debug for Value {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind().fmt(formatter)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueError {
    pub key: &'static str,
    pub start: i32,
    pub end: i32,
}
impl ValueError {
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            start: -1,
            end: -1,
        }
    }
}
pub type Result<T> = std::result::Result<T, ValueError>;

#[derive(Clone, Copy, Debug)]
pub struct Costed {
    pub value: Value,
    pub steps: i32,
}

#[derive(Clone, Debug)]
pub enum Implementation {
    Script { module: u32, node: u32 },
    Builtin { index: u16 },
}
#[derive(Clone, Debug)]
pub struct Function {
    /// Shared by every copy of the function.
    pub name: std::rc::Rc<str>,
    pub implementation: Implementation,
    pub lexical_scope: Option<u32>,
    pub method_object: Option<Value>,
    pub is_free: bool,
}
#[derive(Clone, Debug)]
pub struct Module {
    pub name: String,
    pub fields: StoreId,
    pub fully_initialized: bool,
}
#[derive(Clone, Debug)]
pub struct DroneHandle {
    pub id: i32,
    pub generation: i32,
    pub return_value: Option<Value>,
}

/// A table slot index stored as index + 1, so a link fits in 4 bytes:
/// `Option<Slot>` where `Option<usize>` takes 16.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot(std::num::NonZeroU32);
impl Slot {
    #[inline]
    fn new(index: usize) -> Self {
        Self(
            u32::try_from(index + 1)
                .ok()
                .and_then(std::num::NonZeroU32::new)
                .expect("table slot"),
        )
    }
    #[inline]
    fn index(self) -> usize {
        (self.0.get() - 1) as usize
    }
}
/// The hash of a key, which is not negative, stored as hash + 1, so an entry
/// that may be free takes no more room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyHash(std::num::NonZeroU32);
impl KeyHash {
    #[inline(always)]
    fn new(hash: i32) -> Self {
        debug_assert!(hash >= 0);
        Self(std::num::NonZeroU32::MIN.saturating_add(hash as u32))
    }
    #[inline(always)]
    fn get(self) -> i32 {
        (self.0.get() - 1) as i32
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub key: Value,
    pub value: Value,
    hash: KeyHash,
    next: Option<Slot>,
}
/// What a slot of a table has: an entry, or the slot that was free before it
/// if it is free.
#[derive(Clone, Copy, Debug)]
enum Seat {
    Taken(Entry),
    Free(Option<Slot>),
}
impl Seat {
    #[inline]
    fn entry(&self) -> Option<&Entry> {
        match self {
            Self::Taken(entry) => Some(entry),
            Self::Free(_) => None,
        }
    }
    #[inline]
    fn entry_mut(&mut self) -> Option<&mut Entry> {
        match self {
            Self::Taken(entry) => Some(entry),
            Self::Free(_) => None,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Table {
    slots: Vec<Seat>,
    buckets: Box<[Option<Slot>]>,
    /// The slot that became free last, and how many are free.
    free: Option<Slot>,
    vacant: u32,
    pub version: u32,
    /// `HASHED`, or what says which bucket is a key's own (see `places`).
    first: u16,
    width: u8,
    is_set: bool,
}

impl Table {
    /// How many words its slots and buckets take.
    fn extent(&self) -> usize {
        3 * self.slots.len() + self.buckets.len() / 2
    }
}

/// Owned, versioned table state. Indices are engine slots, never pointers.
/// `buckets.len()` is the semantic capacity; Vec allocator capacity is not.
#[derive(Clone, Debug)]
pub struct TableSnapshotV1 {
    pub format_version: u32,
    pub entries: Vec<Option<TableEntryV1>>,
    pub buckets: Vec<Option<usize>>,
    /// Stack order, with the next reusable slot last.
    pub free: Vec<usize>,
    pub count: usize,
    pub version: u32,
    pub is_set: bool,
}
#[derive(Clone, Debug)]
pub struct TableEntryV1 {
    pub key: Value,
    pub value: Value,
    pub hash: i32,
    pub next: Option<usize>,
}
#[derive(Clone, Debug)]
pub struct NamespaceSnapshotV1 {
    pub format_version: u32,
    pub fields: Vec<(String, Value, bool)>,
    pub version: u32,
}

impl Heap {
    pub fn is_live_store(&self, id: StoreId) -> bool {
        self.stores.get(id.0 as usize).is_some_and(Option::is_some)
    }
    pub fn is_live_value(&self, value: Value) -> bool {
        value.object().is_none_or(|id| {
            let slot = self.slots.get(id.0 as usize);
            slot.is_some_and(|slot| *slot != Room::Free)
        })
    }
    pub fn table_snapshot_v1(&self, value: Value) -> Result<TableSnapshotV1> {
        let Some(Object::Dict(table) | Object::Set(table)) = self.get(value) else {
            return Err(ValueError::new("invalid_table_snapshot"));
        };
        let hashed;
        let table = if table.is_hashed() {
            table
        } else {
            hashed = table.hashed();
            &hashed
        };
        Ok(TableSnapshotV1 {
            format_version: 1,
            entries: table
                .slots
                .iter()
                .map(|seat| {
                    seat.entry().map(|e| TableEntryV1 {
                        key: e.key,
                        value: e.value,
                        hash: e.hash.get(),
                        next: e.next.map(Slot::index),
                    })
                })
                .collect(),
            buckets: table.buckets.iter().map(|b| b.map(Slot::index)).collect(),
            free: table.free_slots(),
            count: table.count(),
            version: table.version,
            is_set: table.is_set,
        })
    }
    /// Two-pass graph hydration: allocate all objects/stores first, then replace
    /// a dict/set placeholder with this exact state. Does not hash/reinsert keys,
    /// draw RNG, execute code or change version. Invalid input leaves it intact.
    /// The codec must separately validate legal hashable graph shapes and bind
    /// native resource hashes before exposing the completed graph to the VM.
    pub fn import_table_v1(&mut self, target: Value, state: TableSnapshotV1) -> Result<()> {
        let invalid = || ValueError::new("invalid_table_snapshot");
        let Some(Object::Dict(destination) | Object::Set(destination)) = self.get(target) else {
            return Err(invalid());
        };
        if state.format_version != 1
            || state.is_set != destination.is_set
            || state.entries.len() > state.buckets.len()
            || state.count > state.entries.len()
            || state.free.len() != state.entries.len() - state.count
        {
            return Err(invalid());
        }
        let mut seen = vec![false; state.entries.len()];
        let mut count = 0;
        for (bucket, head) in state.buckets.iter().enumerate() {
            let mut next = *head;
            while let Some(index) = next {
                let entry = state
                    .entries
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or_else(invalid)?;
                if seen[index]
                    || entry.hash < 0
                    || entry.hash as usize % state.buckets.len() != bucket
                    || !self.is_live_value(entry.key)
                    || !self.is_live_value(entry.value)
                    || (!state.is_set && entry.key == Value::Null)
                {
                    return Err(invalid());
                }
                seen[index] = true;
                count += 1;
                next = entry.next;
            }
        }
        if count != state.count {
            return Err(invalid());
        }
        for index in &state.free {
            if *index >= seen.len() || seen[*index] || state.entries[*index].is_some() {
                return Err(invalid());
            }
            seen[*index] = true;
        }
        if seen.iter().any(|seen| !seen) {
            return Err(invalid());
        }
        let Some(Object::Dict(destination) | Object::Set(destination)) = self.get_mut(target)
        else {
            return Err(invalid());
        };
        let mut slots: Vec<_> = state
            .entries
            .into_iter()
            .map(|e| match e {
                Some(e) => Seat::Taken(Entry {
                    key: e.key,
                    value: e.value,
                    hash: KeyHash::new(e.hash),
                    next: e.next.map(Slot::new),
                }),
                None => Seat::Free(None),
            })
            .collect();
        let mut free = None;
        for &index in &state.free {
            slots[index] = Seat::Free(free.replace(Slot::new(index)));
        }
        *destination = Table {
            slots,
            buckets: state
                .buckets
                .into_iter()
                .map(|b| b.map(Slot::new))
                .collect(),
            free,
            vacant: state.free.len() as u32,
            version: state.version,
            first: places::HASHED,
            width: 0,
            is_set: state.is_set,
        };
        Ok(())
    }
    pub fn namespace_snapshot_v1(&self, id: StoreId) -> Result<NamespaceSnapshotV1> {
        if !self.is_live_store(id) {
            return Err(ValueError::new("invalid_namespace_snapshot"));
        }
        let store = self.store(id);
        Ok(NamespaceSnapshotV1 {
            format_version: 1,
            version: store.version,
            fields: store
                .fields()
                .map(|b| (self.symbol_name(b.symbol).to_owned(), b.value, b.is_static))
                .collect(),
        })
    }
    /// Restores namespace order/static bits/version without replaying assignments.
    pub fn import_namespace_v1(&mut self, id: StoreId, state: NamespaceSnapshotV1) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        if state.format_version != 1
            || !self.is_live_store(id)
            || state
                .fields
                .iter()
                .any(|(name, value, _)| !names.insert(name.as_str()) || !self.is_live_value(*value))
        {
            return Err(ValueError::new("invalid_namespace_snapshot"));
        }
        let mut store = Namespace::default();
        for (name, value, is_static) in state.fields {
            let symbol = self.symbol(&name);
            store.add(symbol, 0, value, Flags::new(is_static, 0));
        }
        store.version = state.version;
        self.stores[id.0 as usize] = Some(store);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum Object {
    Text(Vec<u16>),
    List(Items),
    Tuple(Elements),
    Sequence(Vec<Value>),
    Range(ScriptRange),
    Dict(Table),
    Set(Table),
    Bag {
        name: String,
        fields: StoreId,
        hidden: Option<StoreId>,
    },
    Function(Function),
    Module(Module),
    Drone(DroneHandle),
}
impl Object {
    /// The elements of a list, a tuple or an internal sequence.
    #[inline]
    pub fn elements(&self) -> Option<&[Value]> {
        match self {
            Self::List(elements) => Some(elements),
            Self::Sequence(elements) => Some(elements),
            Self::Tuple(elements) => Some(elements),
            _ => None,
        }
    }
    /// Roughly how many words of memory of its own it has, apart from names.
    #[inline]
    fn extent(&self) -> usize {
        match self {
            Self::List(Items::Many(elements)) | Self::Sequence(elements) => elements.len(),
            Self::Tuple(elements) if elements.apart() => elements.len(),
            Self::Dict(table) | Self::Set(table) => table.extent(),
            Self::Text(units) => units.len() / 4,
            _ => 0,
        }
    }
}

/// Resource identity is session-local; ground variants retain wrapper identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceHashKey {
    pub category: u8,
    pub index: u32,
    pub variant: u32,
}
impl ResourceHashKey {
    pub fn of(value: Value) -> Option<Self> {
        match value.kind() {
            Is::Resource { category, index } => Some(Self {
                category,
                index,
                variant: 0,
            }),
            Is::Ground { index, variant } => Some(Self {
                category: 2,
                index,
                variant,
            }),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct ResourceHashes {
    pub script: i32,
    pub clr: i32,
}

#[cfg(test)]
mod native_hash_tests {
    use super::*;
    #[test]
    fn exact_table_hydration_keeps_collisions_capacity_and_free_stack() {
        let mut heap = Heap::new();
        let dict = heap.dict_with_capacity(17);
        let keys: Vec<_> = (0..4).map(|index| Value::Resource(1, index)).collect();
        for key in &keys {
            heap.set_resource_hashes(
                ResourceHashKey::of(*key).unwrap(),
                ResourceHashes { script: 1, clr: 1 },
            )
            .unwrap();
            heap.dict_insert(dict, *key, Value::Number(7.0)).unwrap();
        }
        heap.table_remove(dict, keys[1]).unwrap();
        heap.table_remove(dict, keys[2]).unwrap();
        let snapshot = heap.table_snapshot_v1(dict).unwrap();
        assert_eq!(snapshot.free, [1, 2]);
        assert_eq!(snapshot.buckets.len(), 17);
        let copy = heap.dict();
        heap.import_table_v1(copy, snapshot.clone()).unwrap();
        heap.dict_insert(dict, keys[1], Value::Number(9.0)).unwrap();
        heap.dict_insert(copy, keys[1], Value::Number(9.0)).unwrap();
        assert_eq!(heap.table_slot(copy, keys[1]).unwrap(), Some(2));
        assert_eq!(
            format!("{:?}", heap.table_snapshot_v1(dict).unwrap()),
            format!("{:?}", heap.table_snapshot_v1(copy).unwrap())
        );
        let mut bad = snapshot;
        bad.entries[0].as_mut().unwrap().next = Some(0);
        let before = format!("{:?}", heap.table_snapshot_v1(copy).unwrap());
        assert!(heap.import_table_v1(copy, bad).is_err());
        assert_eq!(
            before,
            format!("{:?}", heap.table_snapshot_v1(copy).unwrap())
        );
        let set = heap.set_with_capacity(7);
        heap.set_insert(set, Value::Null).unwrap();
        let set_copy = heap.set();
        heap.import_table_v1(set_copy, heap.table_snapshot_v1(set).unwrap())
            .unwrap();
        assert_eq!(heap.table_slot(set_copy, Value::Null).unwrap(), Some(0));
        assert!(
            heap.import_table_v1(copy, heap.table_snapshot_v1(set).unwrap())
                .is_err()
        );
    }
    #[test]
    fn namespace_hydration_preserves_identity_order_static_bits_and_version() {
        let mut heap = Heap::new();
        let store = heap.new_store();
        let module = heap.module(Module {
            name: "m".into(),
            fields: store,
            fully_initialized: false,
        });
        heap.import_namespace_v1(
            store,
            NamespaceSnapshotV1 {
                format_version: 1,
                version: 39,
                fields: vec![
                    ("self".into(), module, true),
                    ("last".into(), Value::None, false),
                ],
            },
        )
        .unwrap();
        let state = heap.namespace_snapshot_v1(store).unwrap();
        assert_eq!(state.version, 39);
        assert_eq!(heap.store_get(store, "self"), Some((module, true)));
        assert_eq!(heap.symbol_name(heap.store(store).field(1).symbol), "last");
        let mut bad = state.clone();
        bad.fields.push(bad.fields[0].clone());
        assert!(heap.import_namespace_v1(store, bad).is_err());
        assert_eq!(heap.namespace_snapshot_v1(store).unwrap().version, 39);
    }
    #[test]
    fn native_resource_hashes_cover_kinds_variants_and_tuple_collisions() {
        let mut heap = Heap::new();
        for category in 0..6 {
            let value = Value::Resource(category, 5);
            heap.set_resource_hashes(
                ResourceHashKey::of(value).unwrap(),
                ResourceHashes {
                    script: 73,
                    clr: -91,
                },
            )
            .unwrap();
            assert_eq!(heap.hash(value).unwrap(), 73);
            assert_eq!(heap.clr_hash(value).unwrap(), -91);
        }
        let a = heap.ground(8, 1, "stone");
        let b = heap.ground(8, 2, "stone");
        for value in [a, b] {
            heap.set_resource_hashes(
                ResourceHashKey::of(value).unwrap(),
                ResourceHashes {
                    script: 42,
                    clr: 19,
                },
            )
            .unwrap();
        }
        let ta = heap.tuple(vec![a]);
        let tb = heap.tuple(vec![b]);
        assert_eq!(heap.hash(ta).unwrap(), heap.hash(tb).unwrap());
        let dict = heap.dict();
        heap.dict_insert(dict, ta, Value::Number(1.0)).unwrap();
        heap.dict_insert(dict, tb, Value::Number(2.0)).unwrap();
        assert_eq!(heap.size(dict).unwrap(), 1);
        assert!(
            heap.set_resource_hashes(
                ResourceHashKey::of(a).unwrap(),
                ResourceHashes { script: 9, clr: 19 }
            )
            .is_err()
        );
        assert_eq!(heap.hash(a).unwrap(), 42);
        let other = Value::Resource(0, 6);
        assert_eq!(heap.hash(other).unwrap(), 6);
    }
}

#[derive(Debug)]
enum HeapObject {
    Owned(Object),
    /// Shared by copies that are leaves (see `Heap::is_leaf`).
    Shared(std::rc::Rc<Object>),
    /// Shared by handle (see `Sharing`), and written to since.
    Split(Box<Split>),
}
/// A frozen object that some drones have written to. Those see their own
/// version of it, by `Heap::space`; all others see what was frozen.
#[derive(Debug)]
struct Split {
    /// The first writer and its version.
    space: u32,
    own: Object,
    base: Object,
    /// Those of other writers, ordered by space.
    more: Vec<(u32, Object)>,
}
impl Split {
    #[inline]
    fn view(&self, space: u32) -> &Object {
        if self.space == space {
            &self.own
        } else {
            self.find(space).unwrap_or(&self.base)
        }
    }
    #[cold]
    fn find(&self, space: u32) -> Option<&Object> {
        self.place(space).ok().map(|place| &self.more[place].1)
    }
    fn place(&self, space: u32) -> std::result::Result<usize, usize> {
        self.more.binary_search_by_key(&space, |(owner, _)| *owner)
    }
    fn spaces(&self) -> impl Iterator<Item = u32> + '_ {
        [self.space]
            .into_iter()
            .chain(self.more.iter().map(|(space, _)| *space))
    }
    fn is_owned(&self, space: u32) -> bool {
        self.space == space || self.find(space).is_some()
    }
}

// An object is no more than a cache line, and an entry of a table is small.
const _: () = assert!(size_of::<Option<HeapObject>>() == 64);
const _: () = assert!(size_of::<Seat>() == 24);

/// Whether a slot holds an object, and whether that has memory of its own. A
/// dead object that has none stays where it is until the slot is used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
    Free,
    Plain,
    Owner,
}
#[inline(always)]
fn room(object: &Object) -> Room {
    match object {
        Object::List(Items::Few(_)) | Object::Range(_) | Object::Drone(_) => Room::Plain,
        Object::Tuple(elements) if !elements.apart() => Room::Plain,
        _ => Room::Owner,
    }
}
impl HeapObject {
    #[inline(always)]
    fn room(&self) -> Room {
        match self {
            Self::Owned(object) => room(object),
            _ => Room::Owner,
        }
    }
}

#[derive(Default, Debug)]
pub struct Heap {
    objects: Vec<Option<HeapObject>>,
    slots: Vec<Room>,
    /// Whether there are copies of tuples that do not have all elements yet.
    partial: bool,
    stores: Vec<Option<Namespace>>,
    object_generations: Vec<u32>,
    store_generations: Vec<u32>,
    free_objects: Vec<ObjId>,
    free_stores: Vec<StoreId>,
    allocations_since_collection: usize,
    /// Words of the containers and texts among them, when they were made.
    words_since_collection: usize,
    // Keep the default heap footprint to one optional pointer.
    #[allow(clippy::box_collection)]
    resource_hashes: Option<Box<HashMap<ResourceHashKey, ResourceHashes>>>,
    symbols: Symbols,
    sharing: Option<Box<Sharing>>,
    /// The drone whose objects are being used, for `HeapObject::Split`.
    pub(crate) space: u32,
    /// The spaces of all running drones, for the collector. While there are
    /// none it keeps every version of an object.
    pub(crate) living: Vec<u32>,
}

/// Optimistic sharing for deep copies.
///
/// A deep copy of a container that nothing ever writes to again cannot be
/// told apart from the container itself: equality, hashing, printing and
/// iteration read only contents, and no script can compare list, tuple, dict
/// or set handles. So while sharing is on, a copy returns such a container
/// itself and marks it frozen. Every write reaches an object through
/// `Heap::get_mut`, which notices one to a frozen object.
///
/// Where the heap knows whose objects are being used (`split`), the writer
/// gets its own version of the object (`HeapObject::Split`). Otherwise the
/// write is a violation: the run is no longer exact, and the caller discards
/// it and runs the seed again. Either way the object's allocation site is
/// banned: later copies of what is allocated there are real.
#[derive(Debug, Default)]
pub struct Sharing {
    /// Allocation sites whose objects are never shared.
    pub banned: crate::fxhash::FxHashSet<u32>,
    /// The allocation site of the first frozen object written to.
    pub violation: Option<u32>,
    /// The site recorded for objects allocated from now on, shifted left
    /// past the flags.
    site: u32,
    /// Per object: its allocation site, shifted left past the flags.
    marks: Vec<u32>,
    split: bool,
    /// Per object: two frozen containers that hold it, or `NOBODY`. The
    /// others are in `more`.
    holders: Vec<[ObjId; 2]>,
    more: crate::fxhash::FxHashMap<ObjId, Vec<ObjId>>,
    /// Per `TWIN` object: the frozen object that its copies refer to, or
    /// `NOBODY` when that is gone.
    twins: Vec<ObjId>,
    /// The objects that have one.
    twinned: Vec<ObjId>,
    /// Copies are for a drone that may hold some of the objects already, so
    /// it must get others.
    real: bool,
    /// Results that drones left behind, and the spaces that share them.
    given: crate::fxhash::FxHashSet<(ObjId, u32)>,
    /// What is shared for each result of a space's drone; `NOBODY` when
    /// nothing can be.
    results: crate::fxhash::FxHashMap<(ObjId, u32), ObjId>,
    /// The shared counterparts of the parts of such a result.
    parts: copy::ObjectCopies,
    /// The number of the current group of copies. It starts again at some
    /// point, which only makes a count too low.
    group: u8,
    /// Per `QUIET` object: how many groups have a real copy of it, and the
    /// last of them.
    groups: Vec<(u8, u8)>,
    /// Containers in the containers being looked at, and their places.
    nested: Vec<(u32, ObjId)>,
    /// Whether there may be objects that are `TRACED`.
    traced: bool,
    /// The space that `views` is about.
    viewer: Option<u32>,
    /// `TOUCHED` objects: themselves if that space sees all they reach as it
    /// was frozen, or `NOBODY`.
    views: copy::ObjectCopies,
}
const NOBODY: ObjId = ObjId(u32::MAX);
const FROZEN: u32 = 1;
/// Written to after it was made, or known not to be shareable. Copies are
/// real, the first at least.
const PRIVATE: u32 = 2;
/// Copies refer to this frozen object's twin, if there still is one: the
/// object cannot be shared itself, or would be laid out differently.
const TWIN: u32 = 4;
/// This frozen object, or one it reaches, has versions of its own for some
/// spaces.
const TOUCHED: u32 = 8;
/// Held by more than two frozen containers.
const HELD: u32 = 16;
/// Part of a drone's result. Others share it with the whole result only, so
/// none ever gets it twice.
const RESULT: u32 = 32;
/// A tuple that reaches nothing a script can write to. Copies are the tuple
/// itself: unlike a list, not even printing it tells them apart.
const CONSTANT: u32 = 64;
/// Not written to since a group of copies had a real one of it.
const QUIET: u32 = 128;
/// Holds nothing but values that copies return unchanged, and is laid out as
/// a copy would be. Nobody has to look into it to copy or share it.
const LEAF: u32 = 512;
/// A leaf without any object in it.
const BARE: u32 = 1024;
/// So many of these groups that an object is unlikely to be written to again,
/// nor its copies: more than there are drones that begin together.
const ENOUGH_GROUPS: u8 = 40;
/// So many of these groups that a part of a result gets a twin.
const FEW_GROUPS: u8 = 4;
/// A real copy of an object that was `PRIVATE`, and not written to yet.
const COPY: u32 = 256;
/// A tuple that reaches something a script can write to: never a `CONSTANT`.
const VARIABLE: u32 = 2048;
/// A `RESULT` whose holders are known, and those of all it reaches.
const TRACED: u32 = 4096;
const SITE_SHIFT: u32 = 13;

impl Sharing {
    pub fn new(banned: crate::fxhash::FxHashSet<u32>) -> Self {
        Self {
            banned,
            ..Self::default()
        }
    }
    /// Records `site` (any number; 0 is "unknown") for the objects that are
    /// allocated next. Sites are kept to 19 bits, which only merges sites.
    #[inline]
    pub fn set_site(&mut self, site: u32) {
        self.site = site << SITE_SHIFT;
    }
    #[inline]
    fn born(&mut self, object: ObjId) {
        // Only containers built from literals are shared. Others, such as a
        // builtin's result, are often written right after they are made.
        let mark = if self.site == 0 { PRIVATE } else { self.site };
        self.mark_new(object, mark);
    }
    #[inline]
    fn mark_new(&mut self, object: ObjId, mark: u32) {
        let index = object.0 as usize;
        if let Some(known) = self.marks.get_mut(index) {
            *known = mark;
        } else {
            let len = (index + 1).max(self.marks.len() * 2);
            self.marks.resize(len, PRIVATE);
            self.holders.resize(len, [NOBODY; 2]);
            self.marks[index] = mark;
        }
    }
    /// The mark of a new object that counts as allocated where the one with
    /// `mark` was.
    #[inline]
    fn mark_like(&self, mark: u32) -> u32 {
        let site = if self.split {
            mark >> SITE_SHIFT << SITE_SHIFT
        } else {
            self.site
        };
        if site == 0 {
            PRIVATE
        } else if self.split && mark & PRIVATE != 0 {
            site | COPY
        } else {
            site
        }
    }
    /// The twin of a frozen object, if it still has one.
    #[inline]
    fn twin(&self, object: ObjId) -> Option<ObjId> {
        let index = object.0 as usize;
        if self.marks[index] & TWIN == 0 {
            return None;
        }
        Some(self.twins[index]).filter(|twin| *twin != NOBODY)
    }
    fn set_twin(&mut self, object: ObjId, twin: ObjId) {
        let index = object.0 as usize;
        if index >= self.twins.len() {
            self.twins.resize(self.marks.len(), NOBODY);
        }
        self.twins[index] = twin;
        self.twinned.push(object);
        self.marks[index] |= TWIN;
    }
    /// What copies refer to in place of an object, if a look at its marks is
    /// enough to tell.
    #[inline]
    fn stand_in(&self, object: ObjId) -> Option<ObjId> {
        let mark = self.marks[object.0 as usize];
        if mark & CONSTANT != 0 {
            return Some(object);
        }
        // Whoever has touched it may see something else in it.
        if self.real || mark & (FROZEN | TOUCHED) != FROZEN {
            return None;
        }
        match mark & (TWIN | RESULT) {
            0 => Some(object),
            RESULT => None,
            _ => self.twin(object),
        }
    }
    /// Whether an object is one that was written to, or a part of a result,
    /// and has not been copied often enough since for others to share it.
    /// Notes that it is copied.
    #[inline]
    fn is_new(&mut self, object: ObjId) -> bool {
        let index = object.0 as usize;
        let mark = self.marks[index];
        let enough = match mark & (RESULT | PRIVATE) {
            0 => return false,
            // What was written to while it was made may never be again.
            PRIVATE => ENOUGH_GROUPS,
            // Most are not passed on often enough for a twin to be worth it.
            _ => FEW_GROUPS,
        };
        if index >= self.groups.len() {
            self.groups.resize(self.marks.len(), (0, 0));
        }
        let groups = &mut self.groups[index];
        // The answer must not change within a group.
        let before = match *groups {
            _ if mark & QUIET == 0 => 0,
            (count, last) => count - u8::from(last == self.group),
        };
        if before >= enough {
            return false;
        }
        if self.split {
            *groups = (before + 1, self.group);
            self.marks[index] = mark | QUIET;
        }
        true
    }
    /// Makes an object a part of a result. Results are only shared whole, so
    /// nobody asks what holds a part.
    fn share(&mut self, object: ObjId) {
        self.freeze(object);
        let mark = &mut self.marks[object.0 as usize];
        *mark = (*mark | RESULT) & !PRIVATE;
    }
    /// The same for a leaf with this mark that nobody has yet.
    #[inline]
    fn share_leaf(&mut self, leaf: ObjId, mark: u32) {
        self.parts.insert(leaf, leaf);
        self.marks[leaf.0 as usize] = mark & !(HELD | PRIVATE) | FROZEN | RESULT;
        self.holders[leaf.0 as usize] = [NOBODY; 2];
    }
    /// Marks an object as `FROZEN`. Nothing holds it if it was not before.
    fn freeze(&mut self, object: ObjId) {
        let mark = &mut self.marks[object.0 as usize];
        if *mark & FROZEN == 0 {
            *mark = (*mark & !HELD) | FROZEN;
            self.holders[object.0 as usize] = [NOBODY; 2];
        }
    }
    /// Notes that frozen `container` holds frozen `object`.
    fn hold(&mut self, object: ObjId, container: ObjId) {
        let index = object.0 as usize;
        let holders = &mut self.holders[index];
        if !holders.contains(&container) {
            if let Some(free) = holders.iter_mut().find(|holder| **holder == NOBODY) {
                *free = container;
            } else {
                let more = self.more.entry(object).or_default();
                if self.marks[index] & HELD == 0 {
                    // They held what was in this slot before.
                    more.clear();
                    self.marks[index] |= HELD;
                }
                if more.last() != Some(&container) {
                    more.push(container);
                }
            }
        }
        if self.marks[index] & TOUCHED != 0 {
            self.touch(container);
        }
    }
    #[inline]
    fn is_touched(&self, object: ObjId) -> bool {
        self.marks[object.0 as usize] & (FROZEN | TOUCHED) == FROZEN | TOUCHED
    }
    /// Marks an object and everything that reaches it as `TOUCHED`.
    fn touch(&mut self, object: ObjId) {
        // Mostly nothing holds it.
        let (mut next, mut pending) = (Some(object), vec![]);
        while let Some(object) = next {
            let mark = &mut self.marks[object.0 as usize];
            if *mark & TOUCHED == 0 {
                *mark |= TOUCHED;
                let holders = self.holders[object.0 as usize];
                pending.extend(holders.iter().filter(|holder| **holder != NOBODY));
                if *mark & HELD != 0
                    && let Some(more) = self.more.get(&object)
                {
                    pending.extend(more);
                }
            }
            next = pending.pop();
        }
    }
    /// Notes a write. True when the writer needs its own version.
    #[inline]
    fn write(&mut self, index: usize) -> bool {
        if let Some(mark) = self.marks.get_mut(index) {
            if *mark & FROZEN != 0 {
                if self.split {
                    return true;
                }
                self.violation.get_or_insert(*mark >> SITE_SHIFT);
            }
            let copy = *mark & COPY != 0;
            *mark = (*mark & !(FROZEN | QUIET | COPY | LEAF | BARE)) | PRIVATE;
            if copy {
                self.ban(index);
            }
        }
        false
    }
    /// Copies of what is allocated where this object was are likely to be
    /// written to.
    #[cold]
    fn ban(&mut self, index: usize) {
        let site = self.marks[index] >> SITE_SHIFT;
        if site != 0 {
            self.banned.insert(site);
        }
    }
}

/// Interned namespace names. Numbers are internal keys only: namespaces keep
/// fields in insertion order and no number is ever observable by a script.
#[derive(Default, Debug)]
pub struct Symbols {
    numbers: HashMap<String, u32, std::hash::BuildHasherDefault<names::NameHasher>>,
    names: Vec<std::rc::Rc<str>>,
    /// Script hashes of ground names by ground index. They are kept with the
    /// names, because code that later runs use again has grounds in it.
    ground_hashes: Vec<i32>,
}

pub enum Utf16<'a> {
    Unit([u16; 1]),
    Slice(&'a [u16]),
}
impl Utf16<'_> {
    pub fn as_slice(&self) -> &[u16] {
        match self {
            Self::Unit(unit) => unit,
            Self::Slice(units) => units,
        }
    }
}

pub trait Collation {
    fn compare(&self, left: &[u16], right: &[u16]) -> Result<i32>;
}
pub struct MissingCollation;
impl Collation for MissingCollation {
    fn compare(&self, _: &[u16], _: &[u16]) -> Result<i32> {
        Err(ValueError::new("unsupported_mono_collation"))
    }
}

pub enum IterKind {
    Sequence,
    Table { version: u32 },
    Namespace { store: StoreId, version: u32 },
    Range(RangeIter),
}
pub struct ValueIterator {
    source: Value,
    index: i32,
    kind: IterKind,
    pub start: i32,
    pub end: i32,
}

impl ValueIterator {
    /// Iterates over a range that has no object.
    #[inline]
    pub(crate) fn range(start: f64, end: f64, step: f64) -> Result<Self> {
        let range = ScriptRange::new(start, end, step)
            .map_err(|_| ValueError::new("error_zero_step_size"))?;
        Ok(Self {
            source: Value::Null,
            index: -1,
            kind: IterKind::Range(range.iter()),
            start: -1,
            end: -1,
        })
    }
    /// The next number of a range iterator; None for any other iterator.
    #[inline(always)]
    pub(crate) fn next_in_range(&mut self) -> Option<Option<f64>> {
        match &mut self.kind {
            IterKind::Range(range) => Some(range.next()),
            _ => None,
        }
    }
}

impl Heap {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn alloc(&mut self, object: Object) -> Value {
        self.alloc_slot(HeapObject::Owned(object))
    }
    fn alloc_slot(&mut self, object: HeapObject) -> Value {
        self.allocations_since_collection += 1;
        let slot = object.room();
        if slot == Room::Owner
            && let HeapObject::Owned(object) = &object
        {
            self.words_since_collection += object.extent();
        }
        let id = self.give_slot(object, slot);
        if let Some(sharing) = &mut self.sharing {
            sharing.born(id);
        }
        Value::Object(id)
    }
    /// Gives an object a slot. `slot` says what it is.
    #[inline]
    fn give_slot(&mut self, object: HeapObject, slot: Room) -> ObjId {
        let Some(id) = self.free_objects.pop() else {
            let id = ObjId(self.objects.len() as u32);
            self.objects.push(Some(object));
            self.slots.push(slot);
            self.object_generations.push(0);
            return id;
        };
        // Nothing to drop: what is still there has no memory of its own.
        // Asking it would mean to wait for a slot that is seldom at hand.
        let dead = self.objects[id.0 as usize].replace(object);
        debug_assert!(dead.as_ref().is_none_or(|dead| dead.room() == Room::Plain));
        std::mem::forget(dead);
        self.slots[id.0 as usize] = slot;
        id
    }
    /// The value of a ground.
    pub fn ground(&mut self, index: u32, variant: u32, name: &str) -> Value {
        let slot = index as usize;
        let hashes = &mut self.symbols.ground_hashes;
        if hashes.get(slot).is_none_or(|hash| *hash == 0) {
            if hashes.len() <= slot {
                hashes.resize(slot + 1, 0);
            }
            hashes[slot] = string_hash_units(name.encode_utf16());
        }
        Value::Ground(index, variant)
    }
    /// Turns optimistic sharing on for a new run (see `Sharing`).
    pub fn enable_sharing(&mut self, mut sharing: Sharing) {
        // Objects that already exist are never shared.
        sharing.marks = vec![PRIVATE; self.objects.len()];
        sharing.holders = vec![[NOBODY; 2]; self.objects.len()];
        self.sharing = Some(Box::new(sharing));
    }
    pub fn sharing(&self) -> Option<&Sharing> {
        self.sharing.as_deref()
    }
    /// Lets drones write to frozen objects. `space` must then always be right.
    pub(crate) fn split_sharing(&mut self) {
        if let Some(sharing) = &mut self.sharing {
            sharing.split = true;
        }
    }
    /// Makes the copies that follow real, or stops doing that.
    pub(crate) fn share_nothing(&mut self, real: bool) {
        if let Some(sharing) = &mut self.sharing {
            sharing.real = real;
        }
    }
    pub fn sharing_mut(&mut self) -> Option<&mut Sharing> {
        self.sharing.as_deref_mut()
    }
    pub fn take_sharing(&mut self) -> Option<Sharing> {
        self.sharing.take().map(|sharing| *sharing)
    }
    /// Whether a frozen object has been written to: the run is not exact.
    #[inline]
    pub fn sharing_violated(&self) -> bool {
        self.sharing
            .as_ref()
            .is_some_and(|sharing| sharing.violation.is_some())
    }
    /// Forgets the construction writes of a container just built from a
    /// literal, so it can be shared. Only a heuristic: sharing stays exact
    /// whatever this says.
    #[inline]
    pub fn constructed(&mut self, value: Value) {
        if let (Some(sharing), Some(id)) = (&mut self.sharing, value.object())
            && let Some(mark) = sharing.marks.get_mut(id.0 as usize)
            && *mark >> SITE_SHIFT != 0
        {
            *mark &= !PRIVATE;
        }
    }
    pub fn object_identity_v1(&self, id: ObjId) -> Result<u64> {
        if !self.is_live_value(Value::Object(id)) {
            return Err(ValueError::new("invalid_object_identity"));
        }
        Ok((u64::from(self.object_generations[id.0 as usize]) << 32) | (u64::from(id.0) + 1))
    }
    pub fn store_identity_v1(&self, id: StoreId) -> Result<u64> {
        if !self.is_live_store(id) {
            return Err(ValueError::new("invalid_store_identity"));
        }
        Ok((u64::from(self.store_generations[id.0 as usize]) << 32) | (u64::from(id.0) + 1))
    }
    pub fn get(&self, value: Value) -> Option<&Object> {
        debug_assert!(self.is_live_value(value), "a dead object is used");
        value
            .object()
            .and_then(|id| self.objects.get(id.0 as usize))
            .and_then(Option::as_ref)
            .map(|slot| match slot {
                HeapObject::Owned(object) => object,
                HeapObject::Shared(object) => object.as_ref(),
                HeapObject::Split(split) => split.view(self.space),
            })
    }
    pub fn get_mut(&mut self, value: Value) -> Option<&mut Object> {
        let index = value.object()?.0 as usize;
        if let Some(sharing) = &mut self.sharing
            && sharing.write(index)
        {
            return Some(self.own(index));
        }
        let slot = self.objects.get_mut(index)?;
        match slot {
            Some(HeapObject::Owned(object)) => Some(object),
            Some(HeapObject::Shared(_)) => {
                let object = Self::detach(slot);
                self.words_since_collection += object.extent();
                Some(object)
            }
            Some(HeapObject::Split(_)) | None => None,
        }
    }
    /// The current space's own version of a frozen object.
    fn own(&mut self, index: usize) -> &mut Object {
        let space = self.space;
        if !matches!(&self.objects[index], Some(HeapObject::Split(split)) if split.is_owned(space))
        {
            self.split(index);
        }
        let Some(HeapObject::Split(split)) = &mut self.objects[index] else {
            unreachable!()
        };
        if split.space == space {
            return &mut split.own;
        }
        let place = split.place(space).expect("own version");
        &mut split.more[place].1
    }
    #[cold]
    fn split(&mut self, index: usize) {
        let sharing = self.sharing.as_mut().expect("sharing");
        sharing.ban(index);
        sharing.touch(ObjId(index as u32));
        sharing.viewer = None;
        sharing.marks[index] &= !(LEAF | BARE);
        self.slots[index] = Room::Owner;
        self.allocations_since_collection += 1;
        let (space, slot) = (self.space, &mut self.objects[index]);
        let base = match slot.take().expect("live value") {
            HeapObject::Owned(object) => object,
            HeapObject::Shared(object) => std::rc::Rc::unwrap_or_clone(object),
            HeapObject::Split(mut split) => {
                self.words_since_collection += split.base.extent();
                if let Err(place) = split.place(space) {
                    split.more.insert(place, (space, split.base.clone()));
                }
                *slot = Some(HeapObject::Split(split));
                return;
            }
        };
        self.words_since_collection += base.extent();
        *slot = Some(HeapObject::Split(Box::new(Split {
            space,
            own: base.clone(),
            base,
            more: vec![],
        })));
    }
    /// The values of an internal sequence. Sequences are never frozen for
    /// sharing, so their writes need no sharing mark.
    #[inline]
    pub fn sequence_mut(&mut self, value: Value) -> Option<&mut Vec<Value>> {
        let index = value.object()?.0 as usize;
        if !matches!(
            self.objects.get(index),
            Some(Some(HeapObject::Owned(Object::Sequence(_))))
        ) {
            return match self.get_mut(value)? {
                Object::Sequence(values) => Some(values),
                _ => None,
            };
        }
        let Some(HeapObject::Owned(Object::Sequence(values))) = &mut self.objects[index] else {
            unreachable!()
        };
        Some(values)
    }
    // A write may introduce GC edges, even when the last sibling has
    // already died. Always restore the ordinary tracing path.
    #[cold]
    fn detach(slot: &mut Option<HeapObject>) -> &mut Object {
        let Some(HeapObject::Shared(shared)) = slot.take() else {
            unreachable!()
        };
        let value = slot.insert(HeapObject::Owned(std::rc::Rc::unwrap_or_clone(shared)));
        let HeapObject::Owned(object) = value else {
            unreachable!()
        };
        object
    }
    pub fn text(&mut self, units: Vec<u16>) -> Value {
        self.alloc(Object::Text(units))
    }
    pub fn string(&mut self, text: &str) -> Value {
        self.text(text.encode_utf16().collect())
    }
    pub fn list(&mut self, elements: Vec<Value>) -> Value {
        self.alloc(Object::List(elements.into()))
    }
    pub(crate) fn list_of(&mut self, elements: &[Value]) -> Value {
        self.alloc(Object::List(elements.into()))
    }
    pub(crate) fn tuple_of(&mut self, elements: &[Value]) -> Value {
        self.alloc(Object::Tuple(elements.into()))
    }
    pub fn tuple(&mut self, elements: Vec<Value>) -> Value {
        self.alloc(Object::Tuple(elements.into()))
    }
    #[inline]
    pub(crate) fn pair(&mut self, elements: [Value; 2]) -> Value {
        self.alloc(Object::Tuple(elements.into()))
    }
    pub fn range(&mut self, start: f64, end: f64, step: f64) -> Result<Value> {
        let range = ScriptRange::new(start, end, step)
            .map_err(|_| ValueError::new("error_zero_step_size"))?;
        Ok(self.alloc(Object::Range(range)))
    }
    pub fn count_allocation(&mut self) {
        self.allocations_since_collection += 1;
    }
    pub fn new_store(&mut self) -> StoreId {
        self.add_store(Namespace::default())
    }
    fn add_store(&mut self, store: Namespace) -> StoreId {
        self.allocations_since_collection += 1;
        if let Some(id) = self.free_stores.pop() {
            self.store_generations[id.0 as usize] = self.store_generations[id.0 as usize]
                .checked_add(1)
                .expect("store identity exhausted");
            self.stores[id.0 as usize] = Some(store);
            id
        } else {
            let id = StoreId(self.stores.len() as u32);
            self.stores.push(Some(store));
            self.store_generations.push(0);
            id
        }
    }
    pub fn store(&self, id: StoreId) -> &Namespace {
        self.stores[id.0 as usize].as_ref().expect("live namespace")
    }
    /// Namespace names are interned once; lookups then hash only a number.
    pub fn symbol(&mut self, name: &str) -> u32 {
        if let Some(symbol) = self.symbols.numbers.get(name) {
            return *symbol;
        }
        let symbol = self.symbols.names.len() as u32;
        self.symbols.numbers.insert(name.to_owned(), symbol);
        self.symbols.names.push(name.into());
        symbol
    }
    /// The name a symbol was interned from.
    pub fn symbol_name(&self, symbol: u32) -> &str {
        &self.symbols.names[symbol as usize]
    }
    pub(crate) fn shared_name(&self, symbol: u32) -> std::rc::Rc<str> {
        self.symbols.names[symbol as usize].clone()
    }
    /// Hands the interner on, e.g. to the next run on this thread.
    pub fn take_symbols(&mut self) -> Symbols {
        std::mem::take(&mut self.symbols)
    }
    /// Adopts an earlier interner. Refused once this heap has interned names.
    pub fn adopt_symbols(&mut self, symbols: Symbols) -> bool {
        if !self.symbols.names.is_empty() {
            return false;
        }
        self.symbols = symbols;
        true
    }
    pub fn store_get(&self, id: StoreId, name: &str) -> Option<(Value, bool)> {
        self.store_get_symbol(id, *self.symbols.numbers.get(name)?)
    }
    #[inline]
    pub fn store_get_symbol(&self, id: StoreId, symbol: u32) -> Option<(Value, bool)> {
        let store = self.store(id);
        store.find(symbol).map(|place| {
            let field = store.field(place);
            (field.value, field.is_static)
        })
    }
    pub fn store_set(&mut self, id: StoreId, name: String, value: Value, is_static: bool) {
        let symbol = self.symbol(&name);
        self.store_set_symbol(id, symbol, value, is_static);
    }
    /// Assign an AST-owned name without allocating it on the usual update path.
    pub fn store_set_ref(&mut self, id: StoreId, name: &str, value: Value, is_static: bool) {
        let symbol = self.symbol(name);
        self.store_set_symbol(id, symbol, value, is_static);
    }
    /// Field position of a symbol. Copies keep field order, so a position
    /// learned from one namespace usually holds for its copies as well.
    #[inline]
    pub fn store_position(&self, id: StoreId, symbol: u32, hint: usize) -> Option<usize> {
        self.store(id).place(symbol, hint)
    }
    #[inline]
    pub fn store_binding(&self, id: StoreId, position: usize) -> Binding {
        self.store(id).field(position)
    }
    #[inline]
    pub fn store_update(&mut self, id: StoreId, position: usize, value: Value, is_static: bool) {
        let store = self.stores[id.0 as usize].as_mut().expect("live namespace");
        store.set(position, value, Flags::new(is_static, 0));
    }
    /// The namespace that has `symbol` and its place in it, found through a
    /// position hint that later lookups at the same place reuse.
    #[inline(always)]
    pub(crate) fn field(
        &self,
        id: StoreId,
        symbol: u32,
        hint: &std::cell::Cell<u32>,
    ) -> Option<(&Namespace, usize)> {
        let store = self.stores[id.0 as usize].as_ref()?;
        let known = hint.get();
        let place = store.place(symbol, known as usize)?;
        if place as u32 != known {
            hint.set(place as u32);
        }
        Some((store, place))
    }
    /// Sets the field of `symbol`, looked up like `field`.
    #[inline(always)]
    pub(crate) fn set_field(
        &mut self,
        id: StoreId,
        symbol: u32,
        hint: &std::cell::Cell<u32>,
        value: Value,
        flags: Flags,
    ) {
        let store = self.stores[id.0 as usize].as_mut().expect("live namespace");
        let known = hint.get();
        match store.place(symbol, known as usize) {
            Some(place) => {
                if place as u32 != known {
                    hint.set(place as u32);
                }
                store.set(place, value, flags);
            }
            None => {
                let place = store.add(symbol, known as usize, value, flags);
                hint.set(place as u32);
            }
        }
    }
    /// A new store with the same fields as `template`.
    pub(crate) fn new_store_like(&mut self, template: StoreId) -> StoreId {
        self.add_store(self.store(template).clone())
    }
    pub fn store_set_symbol(&mut self, id: StoreId, symbol: u32, value: Value, is_static: bool) {
        let store = self.stores[id.0 as usize].as_mut().expect("live namespace");
        let flags = Flags::new(is_static, 0);
        match store.find(symbol) {
            Some(place) => store.set(place, value, flags),
            None => {
                store.add(symbol, 0, value, flags);
            }
        }
    }
    pub fn namespace_lookup_symbol(
        &self,
        value: Value,
        symbol: u32,
        name: &str,
    ) -> Result<(Value, bool)> {
        match self.get(value) {
            Some(Object::Module(module)) => self
                .store_get_symbol(module.fields, symbol)
                .ok_or_else(|| ValueError::new("error_invalid_const")),
            _ => self.namespace_lookup(value, name),
        }
    }
    pub fn namespace_lookup(&self, value: Value, name: &str) -> Result<(Value, bool)> {
        match self.get(value) {
            Some(Object::Module(module)) => self
                .store_get(module.fields, name)
                .ok_or_else(|| ValueError::new("error_invalid_const")),
            Some(Object::Bag { fields, hidden, .. }) => self
                .store_get(
                    *fields,
                    &crate::case::lower(name, crate::case::Culture::Invariant),
                )
                .or_else(|| {
                    hidden.and_then(|store| {
                        self.store_get(
                            store,
                            &crate::case::lower(name, crate::case::Culture::Invariant),
                        )
                    })
                })
                .map(|(value, _)| (value, true))
                .ok_or_else(|| ValueError::new("error_invalid_const")),
            _ => Err(ValueError::new("error_invalid_const2")),
        }
    }
    pub fn namespace_set(&mut self, value: Value, name: String, new_value: Value) -> Result<()> {
        let Some(Object::Module(module)) = self.get(value) else {
            return Err(ValueError::new("error_attribute_on_non_module"));
        };
        self.store_set(module.fields, name, new_value, false);
        Ok(())
    }
    fn text_units(&self, value: Value) -> Option<Vec<u16>> {
        self.string_view(value).map(|view| view.as_slice().to_vec())
    }
    pub fn string_view(&self, value: Value) -> Option<Utf16<'_>> {
        match value.kind() {
            Is::Char(unit) => Some(Utf16::Unit([unit])),
            _ => match self.get(value) {
                Some(Object::Text(units)) => Some(Utf16::Slice(units)),
                _ => None,
            },
        }
    }
    pub fn string_units(&self, value: Value) -> Option<Vec<u16>> {
        self.text_units(value)
    }
    pub fn type_name(&self, value: Value) -> &'static str {
        match value.kind() {
            Is::Null => "null",
            Is::None => "PyNone",
            Is::Number(_) => "PyNumber",
            Is::Bool(_) => "PyBool",
            Is::Char(_) => "PyString",
            Is::Direction(_) => "PyGridDirection",
            Is::Ground { .. } => "GroundSO",
            Is::Resource { category, .. } => match category {
                0 => "ItemSO",
                1 => "EntitySO",
                2 => "GroundSO",
                3 => "UnlockSO",
                4 => "LeaderboardSO",
                5 => "HatSO",
                _ => "UnknownResource",
            },
            Is::Unassigned => "PyUnassigned",
            Is::Object(_) => match self.get(value).expect("live value") {
                Object::Text(_) => "PyString",
                Object::List(_) => "PyList",
                Object::Tuple(_) => "PyTuple",
                Object::Sequence(_) => "InternalPySequence",
                Object::Range(_) => "PyRange",
                Object::Dict(_) => "PyDict",
                Object::Set(_) => "PySet",
                Object::Bag { .. } => "PyConstBag",
                Object::Function(_) => "PyFunction",
                Object::Module(_) => "PyModule",
                Object::Drone(_) => "PyDroneHandle",
            },
        }
    }
    pub fn is_string(&self, value: Value) -> bool {
        matches!(value.kind(), Is::Char(_)) || matches!(self.get(value), Some(Object::Text(_)))
    }
    pub fn is_sequence(&self, value: Value) -> bool {
        matches!(value.kind(), Is::Char(_))
            || matches!(
                self.get(value),
                Some(
                    Object::Text(_)
                        | Object::List(_)
                        | Object::Tuple(_)
                        | Object::Sequence(_)
                        | Object::Range(_)
                )
            )
    }
    pub fn sequence_count(&self, value: Value) -> Result<i32> {
        Ok(match value.kind() {
            Is::Char(_) => 1,
            _ => match self.get(value) {
                Some(Object::Text(x)) => x.len() as i32,
                Some(Object::List(x)) => x.len() as i32,
                Some(Object::Sequence(x)) => x.len() as i32,
                Some(Object::Tuple(x)) => x.len() as i32,
                Some(Object::Range(x)) => x.count(),
                _ => return Err(ValueError::new("error_index_on_non_indexable")),
            },
        })
    }
    pub fn sequence_at(&self, value: Value, index: i32) -> Result<Value> {
        if index < 0 || index >= self.sequence_count(value)? {
            return Err(ValueError::new("IndexOutOfRangeException"));
        }
        Ok(match value.kind() {
            Is::Char(_) => value,
            _ => match self.get(value) {
                Some(Object::Text(x)) => Value::Char(x[index as usize]),
                Some(Object::List(x)) => x[index as usize],
                Some(Object::Sequence(x)) => x[index as usize],
                Some(Object::Tuple(x)) => x[index as usize],
                Some(Object::Range(x)) => Value::Number(
                    x.index(index)
                        .map_err(|_| ValueError::new("IndexOutOfRangeException"))?,
                ),
                _ => unreachable!(),
            },
        })
    }
    pub fn count(&self, value: Value) -> Result<i32> {
        if self.is_sequence(value) {
            self.sequence_count(value)
        } else {
            match self.get(value) {
                Some(Object::Dict(t) | Object::Set(t)) => Ok(t.count() as i32),
                _ => Err(ValueError::new("error_wrong_args")),
            }
        }
    }
    pub fn truth(&self, value: Value) -> Result<bool> {
        self.truth_with(value, false)
    }
    pub fn truth_with(&self, value: Value, error_forgot_call: bool) -> Result<bool> {
        if matches!(value, Value::None) {
            return Ok(false);
        }
        if let Some(number) = value.number() {
            return Ok(number != 0.0);
        }
        if matches!(self.get(value), Some(Object::Function(_))) && error_forgot_call {
            return Err(ValueError::new("error_function_as_condition"));
        }
        match self.iterator(value) {
            Ok(mut iterator) => Ok(self.next(&mut iterator)?.is_some()),
            Err(_) => Ok(true),
        }
    }
    fn charge_comparison(steps: &mut i32) -> Result<()> {
        if *steps > 1000 {
            return Err(ValueError::new("error_max_comparison_depth"));
        }
        if *steps >= 0 {
            *steps = steps.wrapping_add(1);
        }
        Ok(())
    }
    fn elements(&self, value: Value) -> Option<&[Value]> {
        self.get(value)?.elements()
    }
    fn sequence_equals(&self, left: Value, right: Value, steps: &mut i32) -> Result<bool> {
        if let (Some(left), Some(right)) = (self.elements(left), self.elements(right)) {
            if left.len() != right.len() {
                return Ok(false);
            }
            for (left, right) in left.iter().zip(right) {
                if let (Some(left), Some(right)) = (left.plain_number(), right.plain_number()) {
                    Self::charge_comparison(steps)?;
                    if left != right {
                        return Ok(false);
                    }
                } else if !self.py_equals(*left, *right, steps)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let count = self.sequence_count(left)?;
        if count != self.sequence_count(right)? {
            return Ok(false);
        }
        for index in 0..count {
            if !self.py_equals(
                self.sequence_at(left, index)?,
                self.sequence_at(right, index)?,
                steps,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn py_equals(&self, left: Value, right: Value, steps: &mut i32) -> Result<bool> {
        if matches!(left, Value::Null) {
            return Err(ValueError::new("NullReferenceException"));
        }
        Self::charge_comparison(steps)?;
        if let Some(left) = left.number() {
            return Ok(right.number().is_some_and(|right| left == right));
        }
        if self.is_string(left) {
            if self.is_string(right) {
                return Ok(self.string_view(left).unwrap().as_slice()
                    == self.string_view(right).unwrap().as_slice());
            }
            return if self.is_sequence(right) {
                self.sequence_equals(left, right, steps)
            } else {
                Ok(false)
            };
        }
        Ok(match left.kind() {
            Is::None | Is::Direction(_) => left == right,
            Is::Unassigned => false,
            Is::Resource {
                category: a,
                index: b,
            } => right.resource().is_some_and(|(c, d)| a == c && b == d),
            Is::Ground { index, .. } => right.resource() == Some((2, index)),
            Is::Object(id) => match self.get(left).unwrap() {
                Object::List(_) | Object::Sequence(_) => {
                    return if self.is_sequence(right) {
                        self.sequence_equals(left, right, steps)
                    } else {
                        Ok(false)
                    };
                }
                Object::Tuple(_) => {
                    return if matches!(self.get(right), Some(Object::Tuple(_))) {
                        self.sequence_equals(left, right, steps)
                    } else {
                        Ok(false)
                    };
                }
                Object::Range(a) => {
                    if let Some(Object::Range(b)) = self.get(right) {
                        let count = a.count();
                        if count != b.count() {
                            false
                        } else if count == 0 {
                            true
                        } else {
                            a.index(0)
                                .map_err(|_| ValueError::new("IndexOutOfRangeException"))?
                                == b.index(0)
                                    .map_err(|_| ValueError::new("IndexOutOfRangeException"))?
                                && a.index(count - 1)
                                    .map_err(|_| ValueError::new("IndexOutOfRangeException"))?
                                    == b.index(count - 1)
                                        .map_err(|_| ValueError::new("IndexOutOfRangeException"))?
                        }
                    } else if self.is_sequence(right) {
                        return self.sequence_equals(left, right, steps);
                    } else {
                        false
                    }
                }
                Object::Dict(a) => {
                    let Some(Object::Dict(b)) = self.get(right) else {
                        return Ok(false);
                    };
                    if a.count() != b.count() {
                        return Ok(false);
                    }
                    for entry in a.entries() {
                        let Some(other) = self.table_slot(right, entry.key)? else {
                            return Ok(false);
                        };
                        let own = self
                            .table_slot(left, entry.key)?
                            .ok_or_else(|| ValueError::new("KeyNotFoundException"))?;
                        if !self.py_equals(
                            a.entry(own).unwrap().value,
                            b.entry(other).unwrap().value,
                            steps,
                        )? {
                            return Ok(false);
                        }
                    }
                    true
                }
                Object::Set(a) => {
                    let Some(Object::Set(b)) = self.get(right) else {
                        return Ok(false);
                    };
                    if a.count() != b.count() {
                        return Ok(false);
                    }
                    for entry in a.entries() {
                        if self.table_slot(right, entry.key)?.is_none() {
                            return Ok(false);
                        }
                    }
                    true
                }
                Object::Bag { name, .. } => {
                    matches!(self.get(right),Some(Object::Bag{name:other,..})if name==other)
                }
                Object::Drone(a) => {
                    matches!(self.get(right),Some(Object::Drone(b))if a.generation==b.generation)
                }
                Object::Function(_) | Object::Module(_) => right == Value::Object(id),
                Object::Text(_) => unreachable!(),
            },
            Is::Null | Is::Number(_) | Is::Bool(_) | Is::Char(_) => unreachable!(),
        })
    }
    pub fn compare(&self, left: Value, right: Value, steps: &mut i32) -> Result<i32> {
        self.compare_with(left, right, steps, &MissingCollation)
    }
    pub fn compare_with(
        &self,
        left: Value,
        right: Value,
        steps: &mut i32,
        collation: &impl Collation,
    ) -> Result<i32> {
        if matches!((left, right), (Value::None, Value::None)) {
            return Ok(0);
        }
        if *steps > 1000 {
            return Err(ValueError::new("error_max_comparison_depth"));
        }
        *steps = steps.wrapping_add(1);
        if matches!(left, Value::None) || matches!(right, Value::None) {
            return Err(ValueError::new("error_bad_bin_operator"));
        }
        if matches!(left, Value::Null) || matches!(right, Value::Null) {
            return Err(ValueError::new("NullReferenceException"));
        }
        if let (Some(a), Some(b)) = (left.number(), right.number()) {
            return Ok(number_compare(a, b));
        }
        if self.is_string(left) && self.is_string(right) {
            let a = self.string_view(left).unwrap();
            let b = self.string_view(right).unwrap();
            return if a.as_slice() == b.as_slice() {
                Ok(0)
            } else {
                collation.compare(a.as_slice(), b.as_slice())
            };
        }
        if self.is_sequence(left) && self.is_sequence(right) {
            let a = self.sequence_count(left)?;
            let b = self.sequence_count(right)?;
            for index in 0..a.min(b) {
                let x = self.sequence_at(left, index)?;
                let y = self.sequence_at(right, index)?;
                if !self.py_equals(x, y, steps)? {
                    return self.compare_with(x, y, steps, collation);
                }
            }
            return Ok(a.cmp(&b) as i32);
        }
        Err(ValueError::new("error_bad_bin_operator"))
    }
    /// Register before the resource enters a hashed collection. Bind every
    /// native identity (including cached variants), and keep hashes immutable
    /// for the session. Empty standalone heaps retain their historical hashes.
    pub fn set_resource_hashes(
        &mut self,
        key: ResourceHashKey,
        hashes: ResourceHashes,
    ) -> Result<()> {
        let table = self.resource_hashes.get_or_insert_with(Default::default);
        if let Some(old) = table.get(&key)
            && (old.script != hashes.script || old.clr != hashes.clr)
        {
            return Err(ValueError::new("resource_hash_already_bound"));
        }
        table.insert(key, hashes);
        Ok(())
    }
    #[inline(always)]
    fn resource_hash_override(&self, value: Value) -> Option<ResourceHashes> {
        self.resource_hashes.as_ref()?;
        self.bound_hashes(value)
    }
    #[cold]
    fn bound_hashes(&self, value: Value) -> Option<ResourceHashes> {
        let table = self.resource_hashes.as_ref()?;
        table.get(&ResourceHashKey::of(value)?).copied()
    }
    /// The hash and the size of a usual key: a plain value, a text, or a
    /// tuple of usual keys. Both are what `hash` and `size` say.
    #[inline]
    pub(crate) fn measured(&self, key: Value) -> Option<(i32, i32)> {
        match key.plain_number() {
            Some(number) => Some((number_hash(number), 1)),
            None => self.measured_any(key),
        }
    }
    fn measured_any(&self, key: Value) -> Option<(i32, i32)> {
        if let Some(Object::Tuple(elements)) = self.get(key) {
            let digest = self.digest(elements)?;
            return Some((digest.hash(), digest.size()));
        }
        self.measured_plain(key)
    }
    /// `measured` for what is neither a number nor a tuple.
    fn measured_plain(&self, key: Value) -> Option<(i32, i32)> {
        if self.resource_hashes.is_some() {
            return None;
        }
        Some(match key.kind() {
            Is::Resource { category, index } => (((u32::from(category) << 24) ^ index) as i32, 1),
            Is::Direction(direction) => (i32::from(direction), 1),
            Is::Object(_) => match self.get(key)? {
                Object::Text(units) => (string_hash(units), 1.max(units.len() as i32 / 8)),
                _ => return None,
            },
            Is::Null | Is::Unassigned => return None,
            _ => (self.hash_any(key).ok()?, 1),
        })
    }
    /// `measured` for a tuple.
    #[inline]
    fn digest(&self, elements: &Elements) -> Option<elements::Digest> {
        if self.resource_hashes.is_some() {
            return None;
        }
        elements.digest().or_else(|| self.new_digest(elements))
    }
    fn new_digest(&self, elements: &Elements) -> Option<elements::Digest> {
        let (mut hash, mut size, mut equal) = (1430287_i32, 0_i32, true);
        for child in elements.iter() {
            let (own, count) = match child.plain_number() {
                Some(number) => {
                    equal &= !number.is_nan();
                    (number_hash(number), 1)
                }
                None => match self.get(*child) {
                    Some(Object::Tuple(elements)) => {
                        let digest = self.digest(elements)?;
                        equal &= digest.equals_itself();
                        (digest.hash(), digest.size())
                    }
                    // Tuples hash a ground by its identity.
                    None if matches!(child.kind(), Is::Ground { .. }) => return None,
                    _ => self.measured_plain(*child)?,
                },
            };
            hash = hash.wrapping_mul(7302013) ^ own;
            size = size.checked_add(count)?;
        }
        let digest = elements::Digest::new(hash, size, equal)?;
        if !self.partial {
            elements.set_digest(digest);
        }
        Some(digest)
    }
    /// Whether two usual keys are equal to `py_equals`, which decides where
    /// this does not.
    #[inline]
    fn usual_equals(&self, left: Value, right: Value) -> Option<bool> {
        if let (Some(left), Some(right)) = (left.plain_number(), right.plain_number()) {
            return Some(left == right);
        }
        if let Some(equal) = left.plain_equals(right) {
            return Some(equal);
        }
        let Object::Tuple(elements) = self.get(right)? else {
            return None;
        };
        self.tuples_equal(left, right, elements)
    }
    /// The same for what may be a tuple, and a tuple and its elements.
    fn tuples_equal(&self, left: Value, right: Value, elements: &Elements) -> Option<bool> {
        if left == right
            && elements
                .digest()
                .is_some_and(|digest| digest.equals_itself())
        {
            return Some(true);
        }
        let Object::Tuple(left) = self.get(left)? else {
            return None;
        };
        if left.len() != elements.len() {
            return Some(false);
        }
        for (left, right) in left.iter().zip(elements.iter()) {
            if let Some(equal) = left.plain_equals(*right) {
                if !equal {
                    return Some(false);
                }
                continue;
            }
            if let (Some(left), Some(right)) = (left.plain_number(), right.plain_number()) {
                if left != right {
                    return Some(false);
                }
                continue;
            }
            let Object::Tuple(elements) = self.get(*right)? else {
                return None;
            };
            if !self.tuples_equal(*left, *right, elements)? {
                return Some(false);
            }
        }
        Some(true)
    }
    #[inline]
    pub fn hash(&self, value: Value) -> Result<i32> {
        match value.plain_number() {
            Some(number) => Ok(number_hash(number)),
            None => self.hash_any(value),
        }
    }
    fn hash_any(&self, value: Value) -> Result<i32> {
        if let Some(hashes) = self.resource_hash_override(value) {
            return Ok(hashes.script);
        }
        if matches!(value, Value::Null) {
            return Err(ValueError::new("NullReferenceException"));
        }
        if let Some(number) = value.number() {
            return Ok(number_hash(number));
        }
        if self.is_string(value) {
            return Ok(string_hash(self.string_view(value).unwrap().as_slice()));
        }
        Ok(match value.kind() {
            Is::None => 12903874,
            Is::Unassigned => 12903875,
            Is::Direction(x) => i32::from(x),
            Is::Resource { category, index } => ((u32::from(category) << 24) ^ index) as i32,
            Is::Ground { index, .. } => self.symbols.ground_hashes[index as usize],
            Is::Object(id) => match self.get(value).unwrap() {
                Object::Tuple(elements) => {
                    let mut hash = 1430287_i32;
                    for child in elements.iter() {
                        if let Some(number) = child.plain_number() {
                            hash = hash.wrapping_mul(7302013) ^ number_hash(number);
                            continue;
                        }
                        self.ensure_key(*child)?;
                        hash = hash.wrapping_mul(7302013) ^ self.clr_hash(*child)?;
                    }
                    hash
                }
                Object::Range(range) => {
                    let count = range.count();
                    let mut hash = 1430287_i32.wrapping_mul(7302013) ^ count;
                    if count > 0 {
                        hash = hash.wrapping_mul(7302013) ^ number_hash(range.index(0).unwrap());
                        hash = hash.wrapping_mul(7302013)
                            ^ number_hash(range.index(count - 1).unwrap());
                    }
                    hash
                }
                Object::Bag { name, .. } => string_hash(&name.encode_utf16().collect::<Vec<_>>()),
                Object::Drone(drone) => drone.generation,
                _ => id.0 as i32,
            },
            Is::Null | Is::Number(_) | Is::Bool(_) | Is::Char(_) => unreachable!(),
        })
    }
    /// PyTuple calls each element's CLR GetHashCode, rather than PyGetHashCode.
    /// Pinned Unity Object uses a process-specific managed identity hash. A
    /// stable disjoint wrapper namespace preserves reuse and distinct variants;
    /// rare native identity-hash collisions remain an environment boundary.
    pub fn clr_hash(&self, value: Value) -> Result<i32> {
        if let Some(hashes) = self.resource_hash_override(value) {
            return Ok(hashes.clr);
        }
        if let Is::Ground { index, variant } = value.kind() {
            Ok(0x2000_0000_i32
                .wrapping_add((index as i32).wrapping_mul(0x20000))
                .wrapping_add(variant as i32))
        } else {
            self.hash(value)
        }
    }
    pub fn ensure_key(&self, value: Value) -> Result<()> {
        if matches!(
            self.get(value),
            Some(Object::List(_) | Object::Dict(_) | Object::Set(_) | Object::Module(_))
        ) {
            Err(ValueError::new("error_bad_key"))
        } else {
            Ok(())
        }
    }
    pub fn size(&self, value: Value) -> Result<i32> {
        if matches!(value, Value::Null) {
            return Err(ValueError::new("NullReferenceException"));
        }
        let mut total = 0_i32;
        match self.get(value) {
            Some(Object::Text(units)) => return Ok(1.max(units.len() as i32 / 8)),
            Some(object @ (Object::List(_) | Object::Tuple(_))) => {
                let values = object.elements().unwrap_or_default();
                for value in values {
                    if value.object().is_none() && *value != Value::Null {
                        total = total.wrapping_add(1);
                        continue;
                    }
                    total = total
                        .checked_add(self.size(*value)?)
                        .ok_or_else(|| ValueError::new("OverflowException"))?;
                }
            }
            Some(Object::Dict(table) | Object::Set(table)) => {
                for entry in table.entries() {
                    total = total
                        .checked_add(self.size(entry.key)?)
                        .ok_or_else(|| ValueError::new("OverflowException"))?;
                }
            }
            Some(Object::Module(module)) => {
                return Ok(self.store(module.fields).len() as i32);
            }
            Some(Object::Sequence(_)) => return Err(ValueError::new("NotImplementedException")),
            _ => return Ok(1),
        };
        Ok(total)
    }
}

pub fn string_hash(units: &[u16]) -> i32 {
    string_hash_units(units.iter().copied())
}
fn string_hash_units(units: impl IntoIterator<Item = u16>) -> i32 {
    let (mut first, mut second) = (5381_i32, 5381_i32);
    let mut units = units.into_iter().take_while(|unit| *unit != 0);
    while let Some(unit) = units.next() {
        first = first.wrapping_mul(33) ^ i32::from(unit);
        let Some(unit) = units.next() else { break };
        second = second.wrapping_mul(33) ^ i32::from(unit);
    }
    first.wrapping_add(second.wrapping_mul(1566083941))
}
