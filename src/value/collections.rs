use super::places::{Bucket, HASHED};
use super::*;

fn prime(minimum: usize) -> usize {
    const PRIMES: &[usize] = &[
        3, 7, 11, 17, 23, 29, 37, 47, 59, 71, 89, 107, 131, 163, 197, 239, 293, 353, 431, 521, 631,
        761, 919, 1103, 1327, 1597, 1931, 2333, 2801, 3371, 4049, 4861, 5839, 7013, 8419, 10103,
        12143, 14591, 17519, 21023, 25229, 30293, 36353, 43627, 52361, 62851, 75431, 90523, 108631,
        130363, 156437, 187751, 225307, 270371, 324449, 389357, 467237, 560689, 672827, 807403,
        968897, 1162687, 1395263, 1674319, 2009191, 2411033, 2893249, 3471899, 4166287, 4999559,
        5999471, 7199369,
    ];
    if let Some(prime) = PRIMES.iter().copied().find(|prime| *prime >= minimum) {
        return prime;
    }
    let mut candidate = minimum | 1;
    loop {
        let mut divisor = 3;
        let mut valid = true;
        while divisor <= candidate / divisor {
            if candidate.is_multiple_of(divisor) {
                valid = false;
                break;
            }
            divisor += 2;
        }
        if valid && !(candidate - 1).is_multiple_of(101) {
            return candidate;
        }
        candidate += 2;
    }
}

/// The bucket of a hash, which is not negative, among fewer than 2^32.
#[inline(always)]
pub(super) fn bucket_of(hash: i32, buckets: usize) -> usize {
    (hash as u32 % buckets as u32) as usize
}

impl Table {
    pub(super) fn new(is_set: bool, capacity: usize) -> Self {
        Self {
            slots: vec![],
            buckets: Self::empty_buckets(if capacity == 0 { 0 } else { prime(capacity) }),
            free: None,
            vacant: 0,
            version: 0,
            first: HASHED,
            width: 0,
            is_set,
        }
    }
    pub(super) fn empty_buckets(count: usize) -> Box<[Option<Slot>]> {
        vec![None; count].into_boxed_slice()
    }
    /// How many keys it has.
    #[inline]
    pub fn count(&self) -> usize {
        self.slots.len() - self.vacant as usize
    }
    /// Its entries, in the order of their slots.
    #[inline]
    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.slots.iter().filter_map(Seat::entry)
    }
    #[inline]
    pub(super) fn entries_mut(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.slots.iter_mut().filter_map(Seat::entry_mut)
    }
    #[inline]
    pub(super) fn entry(&self, slot: usize) -> Option<&Entry> {
        self.slots.get(slot)?.entry()
    }
    #[inline]
    pub(super) fn entry_mut(&mut self, slot: usize) -> Option<&mut Entry> {
        self.slots.get_mut(slot)?.entry_mut()
    }
    /// The free slots. The last one is used first.
    pub(super) fn free_slots(&self) -> Vec<usize> {
        let mut slots = vec![];
        let mut next = self.free;
        while let Some(slot) = next {
            slots.push(slot.index());
            let Seat::Free(before) = self.slots[slot.index()] else {
                unreachable!()
            };
            next = before;
        }
        slots.reverse();
        slots
    }
    pub(super) fn resize(&mut self) {
        self.rebucket(self.next_capacity());
    }
    /// The bucket count of a table that is full and has to grow.
    pub(super) fn next_capacity(&self) -> usize {
        prime(if self.buckets.is_empty() {
            3
        } else {
            self.slots.len() * 2
        })
    }
    /// The bucket count after `entries` inserts into a new table with no
    /// removals: `insert_new` grows when the entries fill the buckets.
    pub(super) fn grown_capacity(entries: usize) -> usize {
        if entries == 0 {
            return 0;
        }
        let mut capacity = prime(3);
        while entries > capacity {
            capacity = prime(capacity * 2);
        }
        capacity
    }
    /// Chains every entry, in slot order, into `capacity` new buckets.
    pub(super) fn rebucket(&mut self, capacity: usize) {
        self.first = HASHED;
        self.buckets = Self::empty_buckets(capacity);
        for (index, seat) in self.slots.iter_mut().enumerate() {
            if let Seat::Taken(entry) = seat {
                let bucket = bucket_of(entry.hash.get(), capacity);
                entry.next = self.buckets[bucket];
                self.buckets[bucket] = Some(Slot::new(index));
            }
        }
    }
    /// The marks `known` of this table that adding an entry keeps, if that is
    /// of the same kind. A free entry may have taken the place of another.
    fn leaf_marks(&self, known: u32) -> u32 {
        if self.vacant != 0 {
            0
        } else if self.slots.is_empty() {
            LEAF | BARE
        } else {
            known
        }
    }
    /// Whether there is nothing between its entries.
    pub(super) fn is_whole(&self) -> bool {
        self.vacant == 0
    }
    /// Whether this table holds only scalars and a deep copy would rebuild its
    /// layout exactly, apart from merging keys that are equal (which
    /// `Heap::distinct_keys` rules out). A copy inserts the live entries in slot order into
    /// `grown_capacity(count)` buckets, with one version step per entry: so
    /// the table has no free slots, that bucket count, the chains of inserts
    /// in slot order, and a version equal to its count. Hashes are fixed for
    /// the session, so the stored ones are the ones a copy would compute.
    pub(super) fn canonical(&self) -> bool {
        let count = self.count();
        if count == 0 || self.version as usize != count || self.slots.len() != count {
            return false;
        }
        if !self.is_hashed() {
            return self.hashed().canonical();
        }
        if self.buckets.len() != Self::grown_capacity(count) {
            return false;
        }
        let capacity = self.buckets.len();
        let mut stack_last = [u32::MAX; 64];
        let mut heap_last: Vec<u32>;
        let last: &mut [u32] = if capacity <= stack_last.len() {
            &mut stack_last[..capacity]
        } else {
            heap_last = vec![u32::MAX; capacity];
            &mut heap_last
        };
        for (index, seat) in self.slots.iter().enumerate() {
            let Seat::Taken(entry) = seat else {
                return false;
            };
            let scalar = |value: Value| !matches!(value.kind(), Is::Object(_) | Is::Null);
            let value_copies = if self.is_set {
                matches!(entry.value, Value::None)
            } else {
                scalar(entry.value)
            };
            if !scalar(entry.key) || !value_copies {
                return false;
            }
            let bucket = bucket_of(entry.hash.get(), capacity);
            let expected = match entry.next {
                Some(slot) => slot.index() as u32,
                None => u32::MAX,
            };
            if expected != last[bucket] {
                return false;
            }
            last[bucket] = index as u32;
        }
        last.iter()
            .zip(&self.buckets[..])
            .all(|(&last, bucket)| last == bucket.map_or(u32::MAX, |s| s.index() as u32))
    }
    /// Appends an entry without growing. The caller has sized the buckets
    /// and the table has no free slots.
    pub(super) fn push_entry(&mut self, key: Value, value: Value, hash: i32) {
        let index = self.slots.len();
        let bucket = bucket_of(hash, self.buckets.len());
        self.slots.push(Seat::Taken(Entry {
            key,
            value,
            hash: KeyHash::new(hash),
            next: self.buckets[bucket],
        }));
        self.buckets[bucket] = Some(Slot::new(index));
    }
    /// Adds an entry where `bucket` says.
    fn insert_new(&mut self, key: Value, value: Value, hash: i32, bucket: Bucket) {
        let own = match bucket {
            Bucket::Own(bucket) => Some(bucket),
            Bucket::Hashed => None,
            Bucket::Moved(places, bucket) => {
                self.move_to(places);
                Some(bucket)
            }
            Bucket::Unknown => {
                self.rebucket(Self::grown_capacity(self.slots.len() + 1));
                None
            }
        };
        let index = match self.free {
            Some(slot) => {
                let Seat::Free(before) = self.slots[slot.index()] else {
                    unreachable!()
                };
                self.free = before;
                self.vacant -= 1;
                slot.index()
            }
            None => {
                if own.is_none() && self.slots.len() == self.buckets.len() {
                    self.resize();
                }
                self.slots.push(Seat::Free(None));
                self.slots.len() - 1
            }
        };
        let bucket = own.unwrap_or_else(|| bucket_of(hash, self.buckets.len()));
        self.slots[index] = Seat::Taken(Entry {
            key,
            value,
            hash: KeyHash::new(hash),
            next: self.buckets[bucket],
        });
        self.buckets[bucket] = Some(Slot::new(index));
    }
    /// Removes an entry, whose bucket is `own` unless that depends on its hash.
    fn remove_slot(&mut self, index: usize, own: Option<usize>) -> Value {
        let entry = *self.entry(index).unwrap();
        let bucket = own.unwrap_or_else(|| bucket_of(entry.hash.get(), self.buckets.len()));
        let link = Some(Slot::new(index));
        if self.buckets[bucket] == link {
            self.buckets[bucket] = entry.next;
        } else {
            let mut previous = self.buckets[bucket].unwrap().index();
            while self.entry(previous).unwrap().next != link {
                previous = self.entry(previous).unwrap().next.unwrap().index();
            }
            self.entry_mut(previous).unwrap().next = entry.next;
        }
        self.version = self.version.wrapping_add(1);
        self.slots[index] = Seat::Free(self.free);
        self.free = link;
        self.vacant += 1;
        if self.is_set && self.count() == 0 {
            self.slots.clear();
            self.free = None;
            self.vacant = 0;
            self.buckets.fill(None);
        }
        entry.value
    }
}

/// Two numbers.
#[inline(always)]
pub(super) fn pair(elements: &Elements) -> Option<(f64, f64)> {
    let Elements::Pair([x, y]) = elements else {
        return None;
    };
    Some((x.plain_number()?, y.plain_number()?))
}
/// What `Heap::hash` says of a tuple of two numbers.
#[inline(always)]
pub(super) fn pair_hash(x: f64, y: f64) -> i32 {
    let hash = 1430287_i32.wrapping_mul(7302013) ^ number_hash(x);
    hash.wrapping_mul(7302013) ^ number_hash(y)
}

impl Heap {
    pub fn dict(&mut self) -> Value {
        self.alloc(Object::Dict(Table::new(false, 0)))
    }
    pub fn dict_with_capacity(&mut self, capacity: usize) -> Value {
        self.alloc(Object::Dict(Table::new(false, capacity)))
    }
    pub fn set(&mut self) -> Value {
        self.alloc(Object::Set(Table::new(true, 0)))
    }
    pub fn set_with_capacity(&mut self, capacity: usize) -> Value {
        self.alloc(Object::Set(Table::new(true, capacity)))
    }
    pub fn function(&mut self, function: Function) -> Value {
        self.alloc(Object::Function(function))
    }
    pub fn module(&mut self, module: Module) -> Value {
        self.alloc(Object::Module(module))
    }
    /// Notes that a list has more elements, which may be in memory of its own
    /// now.
    fn longer(&mut self, list: Value, count: usize) {
        if let Some(id) = list.object()
            && count > elements::FEW
        {
            self.slots[id.0 as usize] = Room::Owner;
        }
    }
    /// The marks of a container among `LEAF` and `BARE`.
    #[inline]
    fn leaf_marks(&self, container: Value) -> u32 {
        match (&self.sharing, container.object()) {
            (Some(sharing), Some(id)) => sharing.marks[id.0 as usize] & (LEAF | BARE),
            _ => 0,
        }
    }
    /// Gives a container back the marks it had before `added` was put in it,
    /// as far as they still hold.
    #[inline]
    fn stays_leaf(&mut self, container: Value, mut known: u32, added: [Value; 2]) {
        for value in added {
            if known != 0 {
                known &= self.leafness(value);
            }
        }
        if known != 0
            && let (Some(sharing), Some(id)) = (&mut self.sharing, container.object())
        {
            let mark = &mut sharing.marks[id.0 as usize];
            // The mark of a frozen object is not about what one drone sees.
            if *mark & FROZEN == 0 {
                *mark |= known;
            }
        }
    }
    pub fn table_entries(&self, value: Value) -> Result<Vec<(Value, Value)>> {
        Ok(self
            .table(value)?
            .entries()
            .map(|entry| (entry.key, entry.value))
            .collect())
    }
    pub(super) fn table(&self, value: Value) -> Result<&Table> {
        match self.get(value) {
            Some(Object::Dict(table) | Object::Set(table)) => Ok(table),
            _ => Err(ValueError::new("error_wrong_args")),
        }
    }
    pub(super) fn table_mut(&mut self, value: Value) -> Result<&mut Table> {
        match self.get_mut(value) {
            Some(Object::Dict(table) | Object::Set(table)) => Ok(table),
            _ => Err(ValueError::new("error_wrong_args")),
        }
    }
    pub fn table_slot(&self, container: Value, key: Value) -> Result<Option<usize>> {
        let table = self.table(container)?;
        if matches!(key, Value::Null) && !table.is_set {
            return Err(ValueError::new("ArgumentNullException"));
        }
        if table.buckets.is_empty() {
            return Ok(None);
        }
        match self.look_up(table, key)? {
            Some((slot, ..)) => Ok(slot),
            None => self.slot_of(table, key, self.unusual_hash(key)?),
        }
    }
    /// The slot of `key`, whose hash is `hash`.
    #[inline]
    fn slot_of(&self, table: &Table, key: Value, hash: i32) -> Result<Option<usize>> {
        self.find(table, hash, |known| self.same_key(known, key))
    }
    /// Whether a table's key is equal to one with the same hash.
    fn same_key(&self, known: Value, key: Value) -> Result<bool> {
        if known == Value::Null {
            return Ok(key == Value::Null);
        }
        match self.usual_equals(known, key) {
            Some(equal) => Ok(equal),
            None => self.py_equals(known, key, &mut -1),
        }
    }
    /// The slot whose key `is_it`, if a table has it. Asks for keys with the
    /// same hash, the newest first.
    #[inline(always)]
    fn find(
        &self,
        table: &Table,
        hash: i32,
        is_it: impl Fn(Value) -> Result<bool>,
    ) -> Result<Option<usize>> {
        // Where keys have buckets of their own, others equal none of them.
        if table.buckets.is_empty() || !table.is_hashed() {
            return Ok(None);
        }
        let mut slot = table.buckets[bucket_of(hash, table.buckets.len())];
        let hash = KeyHash::new(hash);
        while let Some(link) = slot {
            let index = link.index();
            let Seat::Taken(entry) = &table.slots[index] else {
                unreachable!()
            };
            if entry.hash == hash && is_it(entry.key)? {
                return Ok(Some(index));
            }
            slot = entry.next;
        }
        Ok(None)
    }
    /// The slot of a usual key, its size and its hash as tables keep it.
    #[inline]
    fn look_up(&self, table: &Table, key: Value) -> Result<Option<(Option<usize>, i32, i32)>> {
        if !table.is_hashed() {
            return Ok(self.look_up_own(table, key));
        }
        if let Some(number) = key.plain_number() {
            let hash = number_hash(number) & i32::MAX;
            let slot = self.find(table, hash, |known| match known.plain_number() {
                Some(known) => Ok(known == number),
                None => self.same_key(known, key),
            })?;
            return Ok(Some((slot, 1, hash)));
        }
        if let Some(Object::Tuple(elements)) = self.get(key) {
            // Mostly positions.
            if let Some((x, y)) = pair(elements)
                && self.resource_hashes.is_none()
            {
                let hash = pair_hash(x, y) & i32::MAX;
                let slot = self.find(table, hash, |known| {
                    if let Some(Object::Tuple(known)) = self.get(known)
                        && let Some(known) = pair(known)
                    {
                        return Ok(known == (x, y));
                    }
                    self.same_key(known, key)
                })?;
                return Ok(Some((slot, 2, hash)));
            }
            let Some((hash, size)) = self.measured_tuple(elements) else {
                return Ok(None);
            };
            let hash = hash & i32::MAX;
            let slot = self.find(table, hash, |known| {
                match self.tuples_equal(known, elements) {
                    Some(equal) => Ok(equal),
                    None => self.same_key(known, key),
                }
            })?;
            return Ok(Some((slot, size, hash)));
        }
        let Some((hash, size)) = self.measured(key) else {
            return Ok(None);
        };
        let hash = hash & i32::MAX;
        Ok(Some((self.slot_of(table, key, hash)?, size, hash)))
    }
    /// Where a table has a key or would put it: its slot, its size if that is
    /// known, and its hash as tables keep it.
    fn place(&self, container: Value, key: Value) -> Result<(Option<usize>, Option<i32>, i32)> {
        if let Ok(table) = self.table(container)
            && let Some((slot, size, hash)) = self.look_up(table, key)?
        {
            return Ok((slot, Some(size), hash));
        }
        let hash = self.unusual_hash(key)?;
        self.ensure_key(key)?;
        let slot = self.slot_of(self.table(container)?, key, hash)?;
        Ok((slot, None, hash))
    }
    /// A key's hash as tables keep it.
    fn unusual_hash(&self, key: Value) -> Result<i32> {
        if key == Value::Null {
            return Ok(0);
        }
        Ok(self.hash(key)? & i32::MAX)
    }
    /// Whether a dict or set has `key`, and the size of the key.
    #[inline]
    pub(crate) fn holds(&self, container: Value, key: Value) -> Result<(bool, i32)> {
        let table = self.table(container)?;
        if let Some((slot, size, _)) = self.look_up(table, key)? {
            return Ok((slot.is_some(), size));
        }
        let found = self.table_slot(container, key)?.is_some();
        Ok((found, self.size(key)?))
    }
    /// `container[key]` read with one key, for the common successful cases:
    /// a present dict key, or an in-range number on a list or tuple. Returns
    /// the value and its step count exactly as `index` would. Anything else,
    /// including every error, returns `None` so `index` runs and reports it.
    pub fn subscript(&self, container: Value, key: Value) -> Option<(Value, i32)> {
        match self.get(container)? {
            Object::Dict(table) => {
                let (slot, size, _) = self.look_up(table, key).ok()??;
                Some((table.entry(slot?)?.value, size.max(1)))
            }
            object @ (Object::List(_) | Object::Tuple(_)) => {
                let values = object.elements()?;
                let mut start = key.number()?;
                let count = values.len() as i32;
                if start < 0.0 {
                    start += f64::from(count);
                }
                if !(start >= 0.0 && start < f64::from(count)) {
                    return None;
                }
                Some((*values.get(mono_i32(start) as usize)?, 1))
            }
            _ => None,
        }
    }
    pub fn dict_get(&self, dict: Value, key: Value) -> Result<Option<Value>> {
        Ok(self
            .table_slot(dict, key)?
            .map(|index| self.table(dict).unwrap().entry(index).unwrap().value))
    }
    /// Existing PyObjectBox values change without invalidating dictionary iterators.
    pub fn dict_set(&mut self, dict: Value, key: Value, value: Value) -> Result<()> {
        self.put(dict, key, value, false)
    }
    /// Raw dictionary indexer used by dict literals/copies; overwrites invalidate.
    pub fn dict_insert(&mut self, dict: Value, key: Value, value: Value) -> Result<()> {
        self.put(dict, key, value, true)
    }
    /// Sets a key of a dict. A new one always invalidates iterators.
    fn put(&mut self, dict: Value, key: Value, value: Value, invalidate: bool) -> Result<()> {
        if key == Value::Null {
            return Err(ValueError::new("ArgumentNullException"));
        }
        let (slot, _, hash) = self.place(dict, key)?;
        let bucket = if slot.is_none() {
            self.new_bucket(self.table(dict)?, key)
        } else {
            Bucket::Hashed
        };
        let known = self.leaf_marks(dict);
        let table = self.table_mut(dict)?;
        let known = table.leaf_marks(known);
        if invalidate || slot.is_none() {
            table.version = table.version.wrapping_add(1);
        }
        match slot {
            Some(index) => table.entry_mut(index).unwrap().value = value,
            None => table.insert_new(key, value, hash, bucket),
        }
        self.stays_leaf(dict, known, [key, value]);
        Ok(())
    }
    pub fn set_insert(&mut self, set: Value, key: Value) -> Result<bool> {
        Ok(self.set_put(set, key)?.0)
    }
    /// Puts a key in a set. Returns whether it is new, and its size if known.
    fn set_put(&mut self, set: Value, key: Value) -> Result<(bool, Option<i32>)> {
        let (slot, size, hash) = self.place(set, key)?;
        if slot.is_some() {
            return Ok((false, size));
        }
        let bucket = self.new_bucket(self.table(set)?, key);
        let known = self.leaf_marks(set);
        let table = self.table_mut(set)?;
        let known = table.leaf_marks(known);
        table.insert_new(key, Value::None, hash, bucket);
        table.version = table.version.wrapping_add(1);
        self.stays_leaf(set, known, [key, Value::None]);
        Ok((true, size))
    }
    pub fn table_remove(&mut self, table: Value, key: Value) -> Result<Option<Value>> {
        let Some(index) = self.table_slot(table, key)? else {
            return Ok(None);
        };
        let own = self.own_bucket(self.table(table)?, key);
        Ok(Some(self.table_mut(table)?.remove_slot(index, own)))
    }
    pub fn contains(&self, container: Value, needle: Value, steps: &mut i32) -> Result<bool> {
        if self.is_string(container) {
            *steps = steps.wrapping_add(self.sequence_count(container)?);
            let Some(needle) = self.text_units(needle) else {
                return Err(ValueError::new("error_in_string"));
            };
            let haystack = self.text_units(container).unwrap();
            return Ok(super::contains_utf16(&haystack, &needle));
        }
        match self.get(container) {
            Some(Object::Range(range)) => {
                if let Some(number) = needle.number() {
                    Ok(range.contains_number(number, steps))
                } else {
                    *steps = steps.wrapping_add(8);
                    Ok(false)
                }
            }
            Some(Object::Dict(_) | Object::Set(_)) => {
                Ok(self.table_slot(container, needle)?.is_some())
            }
            Some(object @ (Object::List(_) | Object::Tuple(_) | Object::Sequence(_))) => {
                for element in object.elements().unwrap_or_default() {
                    if self.py_equals(needle, *element, steps)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Err(ValueError::new("error_bad_unary_operator")),
        }
    }
    pub fn iterator(&self, value: Value) -> Result<ValueIterator> {
        let kind = match self.get(value) {
            Some(Object::List(_) | Object::Tuple(_) | Object::Sequence(_) | Object::Text(_)) => {
                IterKind::Sequence
            }
            None if matches!(value.kind(), Is::Char(_)) => IterKind::Sequence,
            Some(Object::Range(range)) => IterKind::Range(range.iter()),
            Some(Object::Dict(table) | Object::Set(table)) => IterKind::Table {
                version: table.version,
            },
            Some(Object::Bag { fields, .. }) => IterKind::Namespace {
                store: *fields,
                version: self.store(*fields).version,
            },
            _ => return Err(ValueError::new("error_for_requires_iterable")),
        };
        Ok(ValueIterator {
            source: value,
            index: -1,
            kind,
            start: -1,
            end: -1,
        })
    }
    pub fn next(&self, iterator: &mut ValueIterator) -> Result<Option<Value>> {
        match &mut iterator.kind {
            IterKind::Range(range) => Ok(range.next().map(Value::Number)),
            IterKind::Sequence => {
                iterator.index = iterator.index.wrapping_add(1);
                if let Some(elements) = self.elements(iterator.source) {
                    return Ok(elements.get(iterator.index as usize).copied());
                }
                if iterator.index < self.sequence_count(iterator.source)? {
                    Ok(Some(self.sequence_at(iterator.source, iterator.index)?))
                } else {
                    Ok(None)
                }
            }
            IterKind::Table { version } => {
                let table = self.table(iterator.source)?;
                if table.version != *version {
                    return Err(ValueError {
                        key: "error_collection_changed_size_during_iteration",
                        start: iterator.start,
                        end: iterator.end,
                    });
                }
                loop {
                    iterator.index = iterator.index.wrapping_add(1);
                    let Some(seat) = table.slots.get(iterator.index as usize) else {
                        return Ok(None);
                    };
                    if let Seat::Taken(entry) = seat {
                        return Ok(Some(entry.key));
                    }
                }
            }
            IterKind::Namespace { store, version } => {
                let store = self.store(*store);
                if store.version != *version {
                    return Err(ValueError {
                        key: "error_collection_changed_size_during_iteration",
                        start: iterator.start,
                        end: iterator.end,
                    });
                }
                iterator.index = iterator.index.wrapping_add(1);
                Ok(store.values().get(iterator.index as usize).copied())
            }
        }
    }
    pub fn materialize(&self, value: Value) -> Result<Vec<Value>> {
        if let Some(elements) = self.elements(value) {
            return Ok(elements.to_vec());
        }
        let mut iterator = self.iterator(value)?;
        let mut values = Vec::with_capacity(self.table(value).map_or(0, Table::count));
        while let Some(value) = self.next(&mut iterator)? {
            values.push(value);
        }
        Ok(values)
    }
    fn index_number(
        &self,
        value: Value,
        count: i32,
        indices: &[Value],
        start: bool,
    ) -> Result<f64> {
        let mut number = if matches!(value, Value::None) {
            let negative = indices.len() == 3
                && mono_i32(
                    indices[2]
                        .number()
                        .ok_or_else(|| ValueError::new("InvalidCastException"))?,
                ) < 0;
            if negative == start {
                f64::from(count)
            } else {
                -1.0
            }
        } else {
            value
                .number()
                .ok_or_else(|| ValueError::new("InvalidCastException"))?
        };
        if number < 0.0 && !matches!(value, Value::None) {
            number += f64::from(count);
        }
        Ok(number)
    }
    pub fn index(
        &mut self,
        container: Value,
        indices: &[Value],
        steps: &mut i32,
        set: Option<Value>,
    ) -> Result<Value> {
        let set = set.filter(|value| !matches!(*value, Value::Null));
        if matches!(self.get(container), Some(Object::Dict(_))) {
            if indices.len() != 1 {
                return Err(ValueError::new("error_slice_dict"));
            }
            let key = indices[0];
            self.ensure_key(key)?;
            if self.table_slot(container, key)?.is_none() && set.is_none() {
                return Err(ValueError::new("error_key"));
            }
            *steps = 1.max(self.size(key)?);
            if let Some(value) = set {
                self.dict_set(container, key, value)?;
            }
            return self
                .dict_get(container, key)?
                .ok_or_else(|| ValueError::new("KeyNotFoundException"));
        }
        if !self.is_sequence(container) {
            return Err(ValueError::new("error_index_on_non_indexable"));
        }
        if indices.is_empty() {
            return Err(ValueError::new("error_index_out_of_bounds2"));
        }
        if !indices
            .iter()
            .all(|value| value.number().is_some() || matches!(*value, Value::None))
            && (indices.len() < 3 || !matches!(indices[2], Value::None))
        {
            return Err(ValueError::new("error_index"));
        }
        let count = self.sequence_count(container)?;
        let mut start = self.index_number(indices[0], count, indices, true)?;
        if indices.len() == 1 {
            if matches!(indices[0], Value::None) {
                return Err(ValueError::new("error_index"));
            }
            if start < 0.0 || start >= f64::from(count) || start.is_nan() {
                return Err(ValueError::new("error_index_out_of_bounds"));
            }
            *steps = 1;
            let index = mono_i32(start);
            if let Some(value) = set {
                let known = self.leaf_marks(container);
                match self.get_mut(container) {
                    Some(Object::List(elements)) => elements[index as usize] = value,
                    Some(Object::Tuple(_)) => return Err(ValueError::new("error_index_on_tuple")),
                    _ => return Err(ValueError::new("error_index")),
                }
                self.stays_leaf(container, known, [value, Value::None]);
            }
            return self
                .sequence_at(container, index)
                .map_err(|_| ValueError::new("error_index_out_of_bounds2"));
        }
        let mut stop = self.index_number(indices[1], count, indices, false)?;
        let step = if indices.len() == 3 {
            indices[2]
                .number()
                .ok_or_else(|| ValueError::new("InvalidCastException"))?
        } else {
            1.0
        };
        if step == 0.0 {
            return Err(ValueError::new("error_zero_step"));
        }
        if step > 0.0 {
            start = mono_max(start, 0.0);
            stop = mono_min(stop, f64::from(count));
        } else {
            stop = mono_max(stop, -1.0);
            start = mono_min(start, f64::from(count - 1));
        }
        let mut elements = vec![];
        let mut index = start;
        while index >= 0.0
            && index < f64::from(count)
            && ((step >= 0.0 && index < stop) || (step < 0.0 && index > stop))
        {
            elements.push(
                self.sequence_at(container, mono_i32(index))
                    .map_err(|_| ValueError::new("error_index_out_of_bounds2"))?,
            );
            index += step;
        }
        *steps = 1.max(elements.len() as i32);
        Ok(if matches!(self.get(container), Some(Object::Tuple(_))) {
            self.tuple(elements)
        } else if self.is_string(container) {
            let mut text = vec![];
            for value in elements {
                text.extend(self.text_units(value).unwrap());
            }
            self.text(text)
        } else {
            self.list(elements)
        })
    }
    pub fn append(&mut self, list: Value, item: Value) -> Result<Costed> {
        if matches!(item, Value::Null) {
            return Err(ValueError::new("error_wrong_args"));
        }
        let known = self.leaf_marks(list);
        let Some(Object::List(elements)) = self.get_mut(list) else {
            return Err(ValueError::new("error_wrong_args"));
        };
        let known = if elements.is_empty() {
            LEAF | BARE
        } else {
            known
        };
        elements.push(item);
        let count = elements.len();
        self.longer(list, count);
        self.stays_leaf(list, known, [item, Value::None]);
        Ok(Costed {
            value: Value::None,
            steps: 1,
        })
    }
    pub fn add(&mut self, set: Value, item: Value) -> Result<Costed> {
        if !matches!(self.get(set), Some(Object::Set(_))) || matches!(item, Value::Null) {
            return Err(ValueError::new("error_wrong_args"));
        }
        let steps = match self.set_put(set, item)?.1 {
            Some(size) => size,
            None => self.size(item)?,
        };
        Ok(Costed {
            value: Value::None,
            steps,
        })
    }
    pub fn remove(&mut self, container: Value, item: Value) -> Result<Costed> {
        if matches!(self.get(container), Some(Object::List(_) | Object::Set(_)))
            && matches!(item, Value::Null)
        {
            return Err(ValueError::new("error_wrong_args"));
        }
        match self.get(container) {
            Some(Object::List(elements)) => {
                let mut steps = 0;
                let mut found = None;
                for (index, value) in elements.iter().enumerate() {
                    if self.py_equals(*value, item, &mut steps)? {
                        found = Some(index);
                        break;
                    }
                }
                let index = found.ok_or_else(|| ValueError::new("error_list_element_not_found"))?;
                let Some(Object::List(elements)) = self.get_mut(container) else {
                    unreachable!()
                };
                elements.remove(index);
                steps = steps.wrapping_add((elements.len() - index) as i32);
                Ok(Costed {
                    value: Value::None,
                    steps,
                })
            }
            Some(Object::Set(_)) => {
                if self.table_remove(container, item)?.is_none() {
                    return Err(ValueError::new("error_set_element_not_found"));
                }
                Ok(Costed {
                    value: Value::None,
                    steps: self.size(item)?,
                })
            }
            _ => Err(ValueError::new("error_remove_on_non_list_or_set")),
        }
    }
    pub fn pop(&mut self, container: Value, index: Option<Value>) -> Result<Costed> {
        match self.get(container) {
            Some(Object::List(elements)) => {
                let mut position = if let Some(value) = index {
                    let number = value.number();
                    mono_i32(floor(
                        number.ok_or_else(|| ValueError::new("error_wrong_args"))?,
                    ))
                } else {
                    -1
                };
                let count = elements.len() as i32;
                if position < 0 {
                    position = position.wrapping_add(count);
                }
                if position < 0 || position >= count {
                    return Err(ValueError::new("error_index_out_of_bounds"));
                }
                let known = self.leaf_marks(container);
                let Some(Object::List(elements)) = self.get_mut(container) else {
                    unreachable!()
                };
                let value = elements.remove(position as usize);
                self.stays_leaf(container, known, [Value::None; 2]);
                Ok(Costed {
                    value,
                    steps: count - position,
                })
            }
            Some(Object::Dict(_)) => {
                let key = index.ok_or_else(|| ValueError::new("error_wrong_number_args"))?;
                if matches!(key, Value::Null) {
                    return Err(ValueError::new("error_wrong_args"));
                }
                let value = self
                    .table_remove(container, key)?
                    .ok_or_else(|| ValueError::new("error_set_element_not_found"))?;
                Ok(Costed {
                    value,
                    steps: self.size(key)?,
                })
            }
            _ => Err(ValueError::new("error_pop_on_non_dict_or_list")),
        }
    }
    pub fn insert(&mut self, list: Value, index: f64, item: Value) -> Result<Costed> {
        if matches!(item, Value::Null) {
            return Err(ValueError::new("error_wrong_args"));
        }
        let Some(Object::List(elements)) = self.get_mut(list) else {
            return Err(ValueError::new("error_wrong_args"));
        };
        let count = elements.len() as i32;
        let mut position = mono_i32(floor(index));
        if position < 0 {
            position = position.wrapping_add(count);
        }
        if position < 0 || position > count {
            return Err(ValueError::new("error_index_out_of_bounds"));
        }
        let steps = count - position + 1;
        elements.insert(position as usize, item);
        let count = elements.len();
        self.longer(list, count);
        Ok(Costed {
            value: Value::None,
            steps,
        })
    }
    pub fn concat(&mut self, left: Value, right: Value) -> Result<Costed> {
        if self.is_string(left) && self.is_string(right) {
            let mut units = self.text_units(left).unwrap();
            units.extend(self.text_units(right).unwrap());
            let steps = 1.max(units.len() as i32);
            return Ok(Costed {
                value: self.text(units),
                steps,
            });
        }
        let tuple = matches!(self.get(left), Some(Object::Tuple(_)));
        if tuple && !matches!(self.get(right), Some(Object::Tuple(_))) {
            return Err(ValueError::new("error_bad_bin_operator"));
        }
        if !tuple && !matches!(self.get(left), Some(Object::List(_))) {
            return Err(ValueError::new("error_bad_bin_operator"));
        }
        if !self.is_sequence(right) {
            return Err(ValueError::new("error_bad_bin_operator"));
        }
        let mut elements = self.materialize(left)?;
        elements.extend(self.materialize(right)?);
        let steps = 1.max(elements.len() as i32);
        Ok(Costed {
            value: if tuple {
                self.tuple(elements)
            } else {
                self.list(elements)
            },
            steps,
        })
    }
    pub fn inplace_add(&mut self, left: Value, right: Value) -> Result<Costed> {
        if let (Some(left), Some(right)) = (left.number(), right.number()) {
            return Ok(Costed {
                value: Value::Number(left + right),
                steps: 1,
            });
        }
        if matches!(self.get(left), Some(Object::List(_))) {
            if self.iterator(right).is_err() {
                return Err(ValueError::new("error_bad_bin_operator"));
            }
            let extra = self.materialize(right)?;
            let steps = extra.len() as i32;
            let Some(Object::List(elements)) = self.get_mut(left) else {
                unreachable!()
            };
            elements.extend(&extra);
            let count = elements.len();
            self.longer(left, count);
            return Ok(Costed { value: left, steps });
        }
        let mut result = self.concat(left, right)?;
        result.steps = self.sequence_count(result.value)?;
        Ok(result)
    }
    pub fn list_constructor(&mut self, input: Option<Value>) -> Result<Costed> {
        let Some(input) = input else {
            return Ok(Costed {
                value: self.list(vec![]),
                steps: 1,
            });
        };
        if self.iterator(input).is_err() {
            return Err(ValueError::new("error_wrong_args"));
        }
        if self.is_sequence(input) && self.sequence_count(input)? > 100000 {
            return Err(ValueError::new("error_sequence_too_large"));
        }
        let elements: Items = match self.elements(input) {
            Some(elements) => elements.into(),
            None => self.materialize(input)?.into(),
        };
        let steps = 1 + elements.len() as i32;
        Ok(Costed {
            value: self.alloc(Object::List(elements)),
            steps,
        })
    }
    pub fn set_constructor(&mut self, input: Option<Value>) -> Result<Costed> {
        let Some(input) = input else {
            return Ok(Costed {
                value: self.set(),
                steps: 1,
            });
        };
        if self.iterator(input).is_err() {
            return Err(ValueError::new("error_wrong_args"));
        }
        if self.is_sequence(input) && self.sequence_count(input)? > 100000 {
            return Err(ValueError::new("error_sequence_too_large"));
        }
        let capacity = if matches!(
            self.get(input),
            Some(Object::List(_) | Object::Set(_) | Object::Dict(_))
        ) {
            self.count(input)? as usize
        } else {
            0
        };
        let elements = self.materialize(input)?;
        let set = self.set_with_capacity(capacity);
        if self.table(set)?.buckets.is_empty() {
            self.table_mut(set)?.resize();
        }
        for value in elements {
            self.set_insert(set, value)?;
        }
        let table = self.table_mut(set)?;
        let count = table.count();
        if count > 0 && table.buckets.len() / count > 3 && table.is_hashed() {
            table.rebucket(prime(count));
        }
        self.settle(set);
        Ok(Costed {
            value: set,
            steps: 1 + self.count(set)?,
        })
    }
    pub fn dict_constructor(&mut self, input: Option<Value>) -> Result<Costed> {
        let capacity = if let Some(input) = input {
            if !matches!(self.get(input), Some(Object::Dict(_))) {
                return Err(ValueError::new("error_wrong_args"));
            }
            self.count(input)? as usize
        } else {
            0
        };
        let dict = self.dict_with_capacity(capacity);
        if let Some(input) = input {
            for (key, value) in self.table_entries(input)? {
                self.dict_insert(dict, key, value)?;
            }
        }
        Ok(Costed {
            value: dict,
            steps: 1 + 2 * self.count(dict)?,
        })
    }
}

fn mono_max(a: f64, b: f64) -> f64 {
    if a > b || a.is_nan() { a } else { b }
}
fn mono_min(a: f64, b: f64) -> f64 {
    if a < b || a.is_nan() { a } else { b }
}
