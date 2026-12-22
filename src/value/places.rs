//! Tables where every key has a bucket of its own.
//!
//! Most keys of scripts are positions: whole numbers that are close to each
//! other, or pairs of them. In a table with no other keys the number itself
//! can say which bucket is a key's own. Then there is no hash to work out and
//! no other key to compare with, and where there is an entry need not even be
//! looked at to know that a table has a key.
//!
//! Nothing a script can see depends on the buckets of a table: it sees entries
//! in the order of their slots, which buckets do not change.
use super::collections::{pair, pair_hash};
use super::*;

/// The first number of a table that is hashed.
pub(super) const HASHED: u16 = u16::MAX;
/// The first number of other tables is a multiple of this.
const STRIDE: u32 = 16;
/// Such tables may have this many times the buckets of hashed ones.
const SPARSE: usize = 8;

/// Which keys have which buckets: the numbers from `first * STRIDE` on, or if
/// `width` is not zero, the pairs `(first, 0)` to `(first, width - 1)`, then
/// `(first + 1, 0)`, and so on.
pub(super) struct Places {
    first: u16,
    width: u8,
    buckets: Box<[Option<Slot>]>,
}
/// Where a new key goes.
pub(super) enum Bucket {
    Hashed,
    /// To a bucket of its own.
    Own(usize),
    /// The same, after all others have moved.
    Moved(Places, usize),
    /// The table has to be hashed for it.
    Unknown,
}
/// A key that can have a bucket of its own.
#[derive(Clone, Copy)]
enum Spot {
    Number(u32),
    Pair(u32, u32),
}

#[inline(always)]
fn whole(number: f64) -> Option<u32> {
    let whole = number as i32;
    ((0..1 << 20).contains(&whole) && f64::from(whole) == number).then_some(whole as u32)
}
#[inline(always)]
fn number_place(first: u16, number: u32) -> usize {
    (number as usize).wrapping_sub(first as usize * STRIDE as usize)
}
#[inline(always)]
fn pair_place(first: u16, width: u8, x: u32, y: u32) -> Option<usize> {
    let row = (x as usize).wrapping_sub(first as usize);
    (y < u32::from(width)).then(|| row.wrapping_mul(width as usize) + y as usize)
}

impl Table {
    #[inline(always)]
    pub(super) fn is_hashed(&self) -> bool {
        self.first == HASHED
    }
    #[inline(always)]
    fn number_bucket(&self, number: f64) -> Option<usize> {
        let place = number_place(self.first, whole(number)?);
        (place < self.buckets.len()).then_some(place)
    }
    #[inline(always)]
    fn pair_bucket(&self, x: f64, y: f64) -> Option<usize> {
        let place = pair_place(self.first, self.width, whole(x)?, whole(y)?)?;
        (place < self.buckets.len()).then_some(place)
    }
    /// A copy of a table without equal keys: its entries without the room
    /// between them.
    pub(super) fn compacted(&self) -> Self {
        let mut table = Self {
            slots: Vec::with_capacity(self.count()),
            buckets: self.buckets.clone(),
            free: None,
            vacant: 0,
            ..*self
        };
        if self.is_whole() {
            table.slots.extend_from_slice(&self.slots);
        } else {
            table
                .slots
                .extend(self.entries().map(|entry| Seat::Taken(*entry)));
        }
        table.version = table.slots.len() as u32;
        if self.is_whole() {
            return table;
        }
        if self.is_hashed() {
            table.rebucket(Self::grown_capacity(table.slots.len()));
            return table;
        }
        let mut before = 0;
        let moved: Vec<_> = self
            .slots
            .iter()
            .map(|seat| {
                before += usize::from(seat.entry().is_some());
                before
            })
            .collect();
        for slot in table.buckets.iter_mut().flatten() {
            *slot = Slot::new(moved[slot.index()] - 1);
        }
        table
    }
    pub(super) fn move_to(&mut self, places: Places) {
        self.first = places.first;
        self.width = places.width;
        self.buckets = places.buckets;
        for entry in self.entries_mut() {
            entry.next = None;
        }
    }
    /// This table with the buckets of a hashed one that was filled in the
    /// order of the slots.
    pub(super) fn hashed(&self) -> Self {
        let mut table = self.clone();
        table.rebucket(Self::grown_capacity(self.slots.len()));
        table
    }
}

impl Heap {
    /// `look_up` in a table where keys have buckets of their own.
    #[inline]
    pub(super) fn look_up_own(
        &self,
        table: &Table,
        key: Value,
    ) -> Option<(Option<usize>, i32, i32)> {
        let slot = |bucket: Option<usize>| table.buckets[bucket?].map(Slot::index);
        if table.width == 0 {
            if let Some(number) = key.number() {
                let hash = number_hash(number) & i32::MAX;
                return Some((slot(table.number_bucket(number)), 1, hash));
            }
        } else if let Some(Object::Tuple(elements)) = self.get(key)
            && let Some((x, y)) = pair(elements)
        {
            let hash = pair_hash(x, y) & i32::MAX;
            return Some((slot(table.pair_bucket(x, y)), 2, hash));
        }
        let slot = slot(self.own_bucket(table, key));
        let (hash, size) = self.measured(key)?;
        Some((slot, size, hash & i32::MAX))
    }
    /// The bucket a key has for its own in a table where all have one.
    pub(super) fn own_bucket(&self, table: &Table, key: Value) -> Option<usize> {
        if table.is_hashed() {
            return None;
        }
        if table.width == 0 {
            return table.number_bucket(key.number()?);
        }
        let Some(Object::Tuple(elements)) = self.get(key) else {
            return None;
        };
        let [x, y] = elements[..] else {
            return None;
        };
        table.pair_bucket(x.number()?, y.number()?)
    }
    fn spot(&self, key: Value) -> Option<Spot> {
        if let Some(number) = key.plain_number() {
            return whole(number).map(Spot::Number);
        }
        let Some(Object::Tuple(elements)) = self.get(key) else {
            return None;
        };
        let (x, y) = pair(elements)?;
        Some(Spot::Pair(whole(x)?, whole(y)?))
    }
    /// Where a key goes that `table` does not have.
    #[inline]
    pub(super) fn new_bucket(&self, table: &Table, key: Value) -> Bucket {
        if table.is_hashed() {
            let full = table.slots.len() == table.buckets.len() && table.is_whole();
            if !full || table.slots.len() < 3 {
                return Bucket::Hashed;
            }
        } else if self.spot(key).is_some()
            && let Some(bucket) = self.own_bucket(table, key)
        {
            return Bucket::Own(bucket);
        }
        self.moved_bucket(table, key)
    }
    #[cold]
    fn moved_bucket(&self, table: &Table, key: Value) -> Bucket {
        let spot = self.spot(key);
        if let Some(spot) = spot
            && let Some(places) = self.places(table, Some(spot))
        {
            let bucket = match spot {
                Spot::Number(number) => Some(number_place(places.first, number)),
                Spot::Pair(x, y) => pair_place(places.first, places.width, x, y),
            };
            if let Some(bucket) = bucket {
                return Bucket::Moved(places, bucket);
            }
        }
        if table.is_hashed() {
            Bucket::Hashed
        } else {
            Bucket::Unknown
        }
    }
    /// Gives the keys of a table that is complete buckets of their own, if
    /// they can have them.
    pub(super) fn settle(&mut self, container: Value) {
        let Ok(table) = self.table(container) else {
            return;
        };
        if table.is_hashed()
            && table.slots.len() > 3
            && let Some(places) = self.places(table, None)
            && let Ok(table) = self.table_mut(container)
        {
            table.move_to(places);
        }
    }
    /// Buckets for the keys of `table` and for `new`, unless there are other
    /// keys among them or they are too far apart.
    fn places(&self, table: &Table, new: Option<Spot>) -> Option<Places> {
        let keys = || {
            let known = table.entries();
            known.map(|entry| self.spot(entry.key)).chain(new.map(Some))
        };
        let (mut least, mut most, mut widest) = (u32::MAX, 0, None);
        let mut kinds = [false; 2];
        for key in keys() {
            let row = match key? {
                Spot::Number(number) => {
                    kinds[0] = true;
                    number
                }
                Spot::Pair(x, y) => {
                    kinds[1] = true;
                    widest = widest.max(Some(y));
                    x
                }
            };
            (least, most) = (least.min(row), most.max(row));
        }
        let (unit, width) = match (kinds, widest) {
            ([true, false], _) => (STRIDE, 0),
            ([false, true], Some(widest)) => {
                let width = (widest + 1).next_power_of_two();
                (1, u8::try_from(width).ok()?)
            }
            _ => return None,
        };
        // The buckets of one row or stride, and how many of those there are.
        let each = if width == 0 {
            STRIDE as usize
        } else {
            width as usize
        };
        let mut first = least / unit;
        let mut rows = (most / unit - first + 1) as usize;
        let limit = SPARSE * table.next_capacity() / each;
        // Room for more on the side where the new key is, so that not every
        // key moves all others.
        if let Some(Spot::Number(row) | Spot::Pair(row, _)) = new {
            let more = (rows / 2 + 1).min(limit.checked_sub(rows)?);
            // Going through the slots must be worth it: a table that had many
            // more keys once still has all of them.
            if more <= rows / 8 || table.slots.len() > 16 * more * each {
                return None;
            }
            rows += more;
            if row == least && row != most {
                first = first.saturating_sub(more as u32);
            }
        } else if rows > limit {
            return None;
        }
        let first = u16::try_from(first).ok().filter(|first| *first != HASHED)?;
        let mut buckets = Table::empty_buckets(rows * each);
        for (index, seat) in table.slots.iter().enumerate() {
            let Seat::Taken(entry) = seat else {
                continue;
            };
            let place = match self.spot(entry.key)? {
                Spot::Number(number) => number_place(first, number),
                Spot::Pair(x, y) => pair_place(first, width, x, y)?,
            };
            let bucket = buckets.get_mut(place)?;
            // An imported table may have equal keys.
            if bucket.replace(Slot::new(index)).is_some() {
                return None;
            }
        }
        Some(Places {
            first,
            width,
            buckets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a table does with its slots.
    #[derive(Default)]
    struct Model {
        entries: Vec<Option<(Value, Value)>>,
        free: Vec<usize>,
    }
    impl Model {
        fn slot(&self, heap: &Heap, key: Value) -> Option<usize> {
            self.entries.iter().position(|entry| {
                entry.is_some_and(|(known, _)| heap.py_equals(known, key, &mut -1).unwrap())
            })
        }
        fn put(&mut self, heap: &Heap, key: Value, value: Value) {
            if let Some(slot) = self.slot(heap, key) {
                self.entries[slot].as_mut().unwrap().1 = value;
            } else if let Some(slot) = self.free.pop() {
                self.entries[slot] = Some((key, value));
            } else {
                self.entries.push(Some((key, value)));
            }
        }
        fn remove(&mut self, heap: &Heap, key: Value, set: bool) -> bool {
            let Some(slot) = self.slot(heap, key) else {
                return false;
            };
            self.entries[slot] = None;
            if set && self.entries.len() - self.free.len() == 1 {
                // The entry just removed still counts here.
                *self = Self::default();
            } else {
                self.free.push(slot);
            }
            true
        }
    }

    #[test]
    fn buckets_change_nothing_but_the_buckets() {
        let mut random = 7_u32;
        let mut next = |bound: u32| {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 8) % bound
        };
        let mut own = 0;
        for round in 0..600 {
            let mut heap = Heap::new();
            let set = round % 2 == 1;
            let table = if set { heap.set() } else { heap.dict() };
            let mut model = Model::default();
            let kind = round / 2 % 6;
            let (least, range) = [(0, 12), (990, 90), (0, 2000), (1_048_500, 200)][round % 4];
            for step in 0..next(400) {
                let mut number = f64::from(least + next(range));
                if kind == 1 && next(60) == 0 {
                    number = [0.5, -1.0, -0.0, f64::NAN, 1e300, 4e9][next(6) as usize];
                }
                let mut key = Value::Number(number);
                if kind >= 3 {
                    let mut elements = [key, Value::Number(f64::from(next(40)))];
                    if kind == 4 && next(80) == 0 {
                        elements[next(2) as usize] = Value::Bool(next(2) == 0);
                    }
                    key = heap.pair(elements);
                }
                if kind % 3 == 2 && next(80) == 0 {
                    key = [Value::Bool(true), Value::None, heap.tuple(vec![])][next(3) as usize];
                }
                let is_nan = matches!(key.plain_number(), Some(number) if number.is_nan());
                match next(4) {
                    0 => {
                        let removed = heap.table_remove(table, key).unwrap().is_some();
                        assert_eq!(removed, model.remove(&heap, key, set));
                    }
                    1 => {
                        let slot = model.slot(&heap, key);
                        assert_eq!(heap.table_slot(table, key).unwrap(), slot);
                        assert_eq!(
                            heap.holds(table, key).unwrap(),
                            (slot.is_some(), heap.size(key).unwrap())
                        );
                    }
                    _ if is_nan => {}
                    _ => {
                        let value = if set {
                            Value::None
                        } else {
                            Value::Number(f64::from(step))
                        };
                        if set {
                            heap.set_insert(table, key).unwrap();
                        } else {
                            heap.dict_set(table, key, value).unwrap();
                        }
                        model.put(&heap, key, value);
                    }
                }
                let known = heap.table(table).unwrap();
                own += usize::from(!known.is_hashed());
                assert_eq!(known.count(), model.entries.iter().flatten().count());
            }
            let live: Vec<_> = model.entries.iter().flatten().copied().collect();
            assert_eq!(heap.table_entries(table).unwrap(), live);
            for (slot, entry) in model.entries.iter().enumerate() {
                if let Some((key, _)) = entry {
                    assert_eq!(heap.table_slot(table, *key).unwrap(), Some(slot));
                }
            }
            // Copies and settled tables find the same keys.
            let copy = heap.table(table).unwrap().compacted();
            let copy = heap.alloc(if set {
                Object::Set(copy)
            } else {
                Object::Dict(copy)
            });
            for _ in 0..2 {
                assert_eq!(heap.table_entries(copy).unwrap(), live);
                for (slot, (key, _)) in live.iter().enumerate() {
                    assert_eq!(heap.table_slot(copy, *key).unwrap(), Some(slot));
                }
                heap.settle(copy);
            }
        }
        assert!(own > 20_000, "{own}");
    }
}
