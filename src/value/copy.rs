use super::collections::bucket_of;
use super::*;
use crate::fxhash::FxHashMap;

/// The copies made so far of each object, by object index. Clearing starts
/// a new epoch instead of touching every entry.
#[derive(Default, Debug)]
pub struct ObjectCopies {
    /// The epoch a copy was made in, and the copy.
    copies: Vec<(u32, ObjId)>,
    epoch: u32,
}
impl ObjectCopies {
    #[inline]
    pub fn get(&self, id: ObjId) -> Option<ObjId> {
        let (epoch, target) = *self.copies.get(id.0 as usize)?;
        (epoch == self.epoch).then_some(target)
    }
    #[inline]
    pub(super) fn insert(&mut self, id: ObjId, target: ObjId) {
        let index = id.0 as usize;
        if index >= self.copies.len() {
            let len = (index + 1).max(self.copies.len() * 2);
            self.copies.resize(len, (0, ObjId(0)));
        }
        self.copies[index] = (self.epoch, target);
    }
    pub(super) fn clear(&mut self) {
        // Epoch 0 marks entries never written.
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.copies.fill((0, ObjId(0)));
            self.epoch = 1;
        }
    }
}

#[derive(Debug)]
pub struct CloneMap {
    pub objects: ObjectCopies,
    pub stores: FxHashMap<StoreId, StoreId>,
    pub scopes: FxHashMap<u32, u32>,
    pub modules: FxHashMap<StoreId, ObjId>,
}
impl Default for CloneMap {
    fn default() -> Self {
        Self {
            objects: ObjectCopies {
                epoch: 1,
                ..ObjectCopies::default()
            },
            stores: FxHashMap::default(),
            scopes: FxHashMap::default(),
            modules: FxHashMap::default(),
        }
    }
}
impl CloneMap {
    /// Forgets every copy and keeps the capacity, for the next group.
    pub fn clear(&mut self) {
        self.objects.clear();
        self.stores.clear();
        self.scopes.clear();
        self.modules.clear();
    }
}
pub trait ScopeCloner {
    fn copy_scope(&mut self, scope: u32, heap: &mut Heap, copies: &mut CloneMap) -> Result<u32>;
    fn copy_implementation(
        &mut self,
        implementation: Implementation,
        _: &mut CloneMap,
    ) -> Result<Implementation> {
        Ok(implementation)
    }
    /// Whether copies leave out what the copied code cannot read. The store
    /// of a module or its scope then starts with only its plain values:
    /// `copied_function` and `copied_store` are told about the rest.
    fn slices(&self) -> bool {
        false
    }
    /// `function` got a copy whose names resolve in `scope`, a copy of
    /// `source`.
    fn copied_function(&mut self, _function: usize, _source: u32, _scope: u32) {}
    /// A module object got a copy with fields `store`, a copy of `source`.
    fn copied_module(&mut self, _source: StoreId, _store: StoreId) {}
}
pub struct NoScopes;
impl ScopeCloner for NoScopes {
    fn copy_scope(&mut self, scope: u32, _: &mut Heap, copies: &mut CloneMap) -> Result<u32> {
        copies
            .scopes
            .get(&scope)
            .copied()
            .ok_or_else(|| ValueError::new("unsupported_scope_clone"))
    }
}

impl Heap {
    pub fn deep_copy(&mut self, value: Value, copies: &mut CloneMap) -> Result<Value> {
        self.deep_copy_with(value, copies, &mut NoScopes)
    }
    pub fn copy_store_with(
        &mut self,
        store: StoreId,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<StoreId> {
        if let Some(copy) = copies.stores.get(&store) {
            return Ok(*copy);
        }
        let target = self.new_store();
        copies.stores.insert(store, target);
        self.copy_bindings_with(store, target, copies, scopes)?;
        Ok(target)
    }
    /// Fills the new, empty store `target` with copies of `source`'s bindings.
    /// The result matches one `store_set_symbol` per binding in field order:
    /// the same fields and index, and a version of one per binding. When a
    /// copy fails, the bindings copied before it stay, as they would have.
    /// Copying never reads a namespace that is being filled, so the fields
    /// are installed once at the end, and a complete copy reuses the source's
    /// index, whose positions are the same.
    pub fn copy_bindings_with(
        &mut self,
        source: StoreId,
        target: StoreId,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<()> {
        let count = self.store(source).values().len();
        let mut values = Vec::with_capacity(count);
        let mut failure = None;
        for position in 0..count {
            // Copying writes only to new objects and stores, never the source.
            let value = self.store(source).values()[position];
            match self.deep_copy_with(value, copies, scopes) {
                Ok(value) => values.push(value),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let mut store = self.take_store(target);
        store.fill(self.store(source), values);
        self.stores[target.0 as usize] = Some(store);
        failure.map_or(Ok(()), Err)
    }
    fn take_store(&mut self, store: StoreId) -> Namespace {
        let slot = &mut self.stores[store.0 as usize];
        slot.take().expect("live namespace")
    }
    /// Fills the store `target`, which is new or was emptied, like `source`,
    /// with nothing in place of objects. What it knows of functions holds for
    /// the copies that are put there later.
    pub(crate) fn outline(&mut self, source: StoreId, target: StoreId) -> Result<()> {
        let mut store = self.take_store(target);
        let complete = store.outline(self.store(source));
        self.stores[target.0 as usize] = Some(store);
        if complete {
            Ok(())
        } else {
            Err(ValueError::new("NullReferenceException"))
        }
    }
    /// Orders the names of a store (see `Namespace::arrange`).
    pub(crate) fn arrange(&mut self, store: StoreId, order: &[u32]) {
        let slot = self.stores[store.0 as usize].as_mut();
        slot.expect("live namespace").arrange(order);
    }
    /// Forgets the fields of a store, which `outline` fills again.
    pub(crate) fn empty_store(&mut self, store: StoreId) {
        let slot = self.stores[store.0 as usize].as_mut();
        slot.expect("live namespace").values_mut().clear();
    }
    /// Puts the copies of `functions`, which are the positions of functions in
    /// `source`, the functions and copies of them, in the outlined `target`.
    /// Leaves out what is no longer the same function.
    pub(crate) fn settle_functions(
        &mut self,
        source: StoreId,
        target: StoreId,
        functions: &[(u32, Value, Value)],
        copies: &mut CloneMap,
    ) {
        let mut store = self.take_store(target);
        let values = store.values_mut();
        let known = self.store(source).values();
        for &(position, function, copy) in functions {
            let position = position as usize;
            if known[position] == function
                && let (Some(function), Some(id)) = (function.object(), copy.object())
            {
                values[position] = copy;
                copies.objects.insert(function, id);
            }
        }
        self.stores[target.0 as usize] = Some(store);
    }
    /// Those of `positions` where `source` has a function whose names resolve
    /// in the module's own scope, with it and its copy in `target`, whose
    /// scope is `scope`. Then the rest of them.
    pub(crate) fn functions_among(
        &self,
        source: StoreId,
        target: StoreId,
        scope: u32,
        positions: &[u32],
    ) -> (Vec<(u32, Value, Value)>, Vec<u32>) {
        let (mut functions, mut others) = (vec![], vec![]);
        for &position in positions {
            let value = |store: StoreId| self.store(store).values()[position as usize];
            let (function, copy) = (value(source), value(target));
            match self.get(copy) {
                Some(Object::Function(copied))
                    if copied.lexical_scope == Some(scope) && copied.method_object.is_none() =>
                {
                    functions.push((position, function, copy));
                }
                _ => others.push(position),
            }
        }
        (functions, others)
    }
    /// Copies one field that `outline` left out, if it still is.
    #[inline]
    pub(crate) fn copy_field(
        &mut self,
        source: StoreId,
        target: StoreId,
        position: usize,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<()> {
        if self.store(target).values()[position] != Value::Unassigned {
            return Ok(());
        }
        let value = self.store(source).values()[position];
        if value != Value::Unassigned {
            let copy = self.deep_copy_with(value, copies, scopes)?;
            let store = self.stores[target.0 as usize].as_mut();
            store.expect("live namespace").values_mut()[position] = copy;
        }
        Ok(())
    }
    pub fn deep_copy_with(
        &mut self,
        value: Value,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<Value> {
        if matches!(value, Value::Null) {
            return Err(ValueError::new("NullReferenceException"));
        }
        let Some(id) = value.object() else {
            return Ok(value);
        };
        if let Some(shared) = self.stand_in(id) {
            return Ok(Value::Object(shared));
        }
        let mark = match &self.sharing {
            Some(sharing) => sharing.marks[id.0 as usize],
            None => 0,
        };
        if mark & LEAF == 0 && self.copies_as_itself(value) {
            return Ok(value);
        }
        if self.sharing.is_some() {
            if let Some(shared) = self.represent(id) {
                return Ok(Value::Object(shared));
            }
            if mark & LEAF == 0 && (self.is_constant(id) || self.is_common(id)) {
                return Ok(value);
            }
        }
        if let Some(copy) = copies.objects.get(id) {
            return Ok(Value::Object(copy));
        }
        // Memoize distinct handles even when the payload can be shared. A
        // nested handle needs recursive copying, and Null must still fail at
        // its original position with the earlier elements visible.
        if let Some(target) = self.copy_leaf(id) {
            copies.objects.insert(id, target.object().unwrap());
            return Ok(target);
        }
        let object = self.get(value).unwrap();
        if let Object::Module(module) = object
            && let Some(copy) = copies.modules.get(&module.fields)
        {
            return Ok(Value::Object(*copy));
        }
        enum Kind {
            Elements {
                tuple: bool,
                count: usize,
            },
            Table {
                set: bool,
                slots: usize,
                live: usize,
            },
            Module(Module),
            Function {
                function: Function,
                lexical_scope: Option<u32>,
            },
        }
        let kind = match object {
            Object::Sequence(_) => return Err(ValueError::new("NotImplementedException")),
            Object::List(values) => Kind::Elements {
                tuple: false,
                count: values.len(),
            },
            Object::Tuple(values) => Kind::Elements {
                tuple: true,
                count: values.len(),
            },
            Object::Dict(table) | Object::Set(table) => Kind::Table {
                set: table.is_set,
                slots: table.slots.len(),
                live: table.count(),
            },
            Object::Module(module) => Kind::Module(module.clone()),
            Object::Function(function) => Kind::Function {
                lexical_scope: function.lexical_scope,
                function: Function {
                    lexical_scope: None,
                    ..function.clone()
                },
            },
            _ => unreachable!(),
        };
        // Copying writes only to new objects and stores, so the source is
        // read in place.
        match kind {
            Kind::Elements { tuple, count } => {
                let empty = if tuple {
                    Object::Tuple(vec![].into())
                } else {
                    Object::List(Items::NONE)
                };
                let target = self.alloc_like(id, HeapObject::Owned(empty));
                copies.objects.insert(id, target.object().unwrap());
                if count == 0 {
                    return Ok(target);
                }
                self.words_since_collection += count;
                let source = self.elements(Value::Object(id)).expect("elements");
                if !tuple {
                    // Nothing reads a list during a copy: lists are never keys
                    // or parts of keys.
                    let mut elements = Items::from(source);
                    let copied = self.copy_all(&mut elements, copies, scopes);
                    if let Err((done, error)) = copied {
                        self.set_elements(target, elements[..done].into());
                        return Err(error);
                    }
                    self.set_elements(target, elements);
                    return Ok(target);
                }
                let mut elements = Items::with_capacity(count);
                for position in 0..count {
                    let element = self.elements(Value::Object(id)).expect("elements")[position];
                    if self.copies_as_itself(element) {
                        elements.push(element);
                        continue;
                    }
                    // A tuple key's hash and equality read its elements, so
                    // a tuple shows the elements copied so far while the
                    // rest are copied.
                    self.set_elements(target, elements);
                    let others = std::mem::replace(&mut self.partial, true);
                    let copied = self.deep_copy_with(element, copies, scopes);
                    self.partial = others;
                    elements = self.take_elements(target);
                    match copied {
                        Ok(copied) => elements.push(copied),
                        Err(error) => {
                            self.set_elements(target, elements);
                            return Err(error);
                        }
                    }
                }
                self.set_elements(target, elements);
                Ok(target)
            }
            Kind::Table { set, slots, live } => {
                let empty = if set {
                    Object::Set(Table::new(true, 0))
                } else {
                    Object::Dict(Table::new(false, 0))
                };
                let target = self.alloc_like(id, HeapObject::Owned(empty));
                copies.objects.insert(id, target.object().unwrap());
                if let Some(table) = self.copy_keys(id) {
                    let table = self.copy_entries(table, copies, scopes)?;
                    self.words_since_collection += table.extent();
                    self.objects[target.object().unwrap().0 as usize] =
                        Some(HeapObject::Owned(if set {
                            Object::Set(table)
                        } else {
                            Object::Dict(table)
                        }));
                    return Ok(target);
                }
                // The copy inserts the live entries in slot order. Nothing
                // reads a dict or set during a copy (neither can be a key or
                // part of one), so it is built aside and installed at the end.
                let mut table = Table::new(set, 0);
                table.slots = Vec::with_capacity(live);
                table.buckets = Table::empty_buckets(Table::grown_capacity(live));
                let mut result = Ok(());
                for position in 0..slots {
                    let (orig_key, value, orig_hash) = match self.get(Value::Object(id)) {
                        Some(Object::Dict(table) | Object::Set(table)) => {
                            match table.entry(position) {
                                Some(entry) => (entry.key, entry.value, entry.hash.get()),
                                None => continue,
                            }
                        }
                        _ => unreachable!(),
                    };
                    let inserted = self
                        .deep_copy_with(orig_key, copies, scopes)
                        .and_then(|key| {
                            let known_hash = (key == orig_key).then_some(orig_hash);
                            if set {
                                self.insert_copied(&mut table, key, None, known_hash)
                            } else {
                                let value = self.deep_copy_with(value, copies, scopes)?;
                                self.insert_copied(&mut table, key, Some(value), known_hash)
                            }
                        });
                    if let Err(error) = inserted {
                        result = Err(error);
                        break;
                    }
                }
                // Growing one insert at a time ends with the chains of one
                // resize at the final capacity, as built here when no entry
                // merged or failed.
                if table.slots.len() != live {
                    table.rebucket(Table::grown_capacity(table.slots.len()));
                }
                self.words_since_collection += table.extent();
                self.objects[target.object().unwrap().0 as usize] =
                    Some(HeapObject::Owned(if set {
                        Object::Set(table)
                    } else {
                        Object::Dict(table)
                    }));
                result.map(|()| target)
            }
            Kind::Module(module) => {
                let target = self.alloc(Object::Sequence(vec![]));
                copies.objects.insert(id, target.object().unwrap());
                copies
                    .modules
                    .insert(module.fields, target.object().unwrap());
                let source = module.fields;
                let existing = copies.stores.get(&source).copied();
                let fields = existing.unwrap_or_else(|| self.new_store());
                copies.stores.insert(source, fields);
                *self.get_mut(target).unwrap() = Object::Module(Module { fields, ..module });
                if existing.is_none() {
                    if scopes.slices() {
                        self.outline(source, fields)?;
                        scopes.copied_module(source, fields);
                    } else {
                        self.copy_bindings_with(source, fields, copies, scopes)?;
                    }
                }
                Ok(target)
            }
            Kind::Function {
                function: placeholder,
                lexical_scope,
            } => {
                let implementation = placeholder.implementation.clone();
                let method_object = placeholder.method_object;
                let target = self.alloc(Object::Function(placeholder));
                let target_id = target.object().unwrap();
                copies.objects.insert(id, target_id);
                let implementation = scopes.copy_implementation(implementation, copies)?;
                let lexical_scope = match lexical_scope {
                    Some(source) => {
                        let scope = match copies.scopes.get(&source) {
                            Some(scope) => *scope,
                            None => scopes.copy_scope(source, self, copies)?,
                        };
                        if let Implementation::Script { node, .. } = implementation {
                            scopes.copied_function(node as usize, source, scope);
                        }
                        Some(scope)
                    }
                    None => None,
                };
                let method_object = match method_object {
                    Some(receiver) => Some(self.deep_copy_with(receiver, copies, scopes)?),
                    None => None,
                };
                if let Some(HeapObject::Owned(Object::Function(function))) =
                    self.objects[target_id.0 as usize].as_mut()
                {
                    function.implementation = implementation;
                    function.lexical_scope = lexical_scope;
                    function.method_object = method_object;
                } else {
                    unreachable!()
                }
                Ok(target)
            }
        }
    }
    /// Puts a copy of each value in its place. When one cannot be copied, also
    /// returns how many there are before it.
    fn copy_all(
        &mut self,
        values: &mut [Value],
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> std::result::Result<(), (usize, ValueError)> {
        for (position, value) in values.iter_mut().enumerate() {
            let copy = self.copy_part(*value, copies, scopes);
            *value = copy.map_err(|error| (position, error))?;
        }
        Ok(())
    }
    /// `deep_copy_with` for one of many values in a container.
    #[inline(always)]
    fn copy_part(
        &mut self,
        value: Value,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<Value> {
        if let Some(id) = value.object()
            && let Some(copy) = self.stand_in(id).or_else(|| self.copy_small(id, copies))
        {
            return Ok(Value::Object(copy));
        }
        if self.copies_as_itself(value) {
            return Ok(value);
        }
        self.deep_copy_with(value, copies, scopes)
    }
    /// See `Sharing::stand_in`.
    #[inline(always)]
    fn stand_in(&self, id: ObjId) -> Option<ObjId> {
        self.sharing.as_deref()?.stand_in(id)
    }
    /// The real copy of a leaf without memory of its own, if it has to have
    /// one.
    #[inline]
    fn copy_small(&mut self, id: ObjId, copies: &mut CloneMap) -> Option<ObjId> {
        let index = id.0 as usize;
        let sharing = self.sharing.as_deref_mut()?;
        let mark = sharing.marks[index];
        if mark & LEAF == 0
            || self.slots[index] != Room::Plain
            || !sharing.real && !sharing.is_new(id)
        {
            return None;
        }
        if let Some(copy) = copies.objects.get(id) {
            return Some(copy);
        }
        let object = match &self.objects[index] {
            Some(HeapObject::Owned(Object::List(Items::Few(few)))) => {
                Object::List(Items::Few(*few))
            }
            Some(HeapObject::Owned(object)) => object.clone(),
            _ => unreachable!(),
        };
        let mark = sharing.mark_like(mark) | mark & (LEAF | BARE);
        self.allocations_since_collection += 1;
        let copy = self.give_slot(HeapObject::Owned(object), Room::Plain);
        self.sharing.as_deref_mut()?.mark_new(copy, mark);
        copies.objects.insert(id, copy);
        Some(copy)
    }
    /// What a copy of a dict or set starts with, if all of its keys are values
    /// that copies return unchanged: its entries, with the values to copy.
    fn copy_keys(&mut self, id: ObjId) -> Option<Table> {
        self.sharing.as_ref()?;
        let table = self.table(Value::Object(id)).ok()?;
        if !table.is_hashed() {
            return Some(table.compacted());
        }
        let mut position = 0;
        while let Some(seat) = self.table(Value::Object(id)).ok()?.slots.get(position) {
            if let Some(key) = seat.entry().map(|entry| entry.key)
                && self.leafness(key) == 0
            {
                return None;
            }
            position += 1;
        }
        let table = self.table(Value::Object(id)).ok()?;
        self.distinct_keys(table).then(|| table.compacted())
    }
    /// Copies the values of a new table.
    fn copy_entries(
        &mut self,
        mut table: Table,
        copies: &mut CloneMap,
        scopes: &mut impl ScopeCloner,
    ) -> Result<Table> {
        for entry in table.entries_mut() {
            if entry.value.object().is_some() || entry.value == Value::Null {
                entry.value = self.copy_part(entry.value, copies, scopes)?;
            }
        }
        Ok(table)
    }
    /// A copy of a container of plain values that is laid out as its copy
    /// would be. The two share what does not fit in an object.
    fn copy_leaf(&mut self, id: ObjId) -> Option<Value> {
        let slot = self.objects[id.0 as usize].as_ref();
        let object = match slot.expect("live value") {
            HeapObject::Shared(contents) => {
                let contents = HeapObject::Shared(contents.clone());
                return Some(self.alloc_leaf(id, contents));
            }
            HeapObject::Owned(object) => object,
            HeapObject::Split(_) => return None,
        };
        let alike = match object {
            _ if self.sharing.is_some() => self.is_leaf(id),
            object @ (Object::List(_) | Object::Tuple(_)) => {
                let values = object.elements().unwrap_or_default();
                !values.is_empty()
                    && values
                        .iter()
                        .all(|value| !matches!(value.kind(), Is::Object(_) | Is::Null))
            }
            Object::Dict(table) | Object::Set(table) => {
                table.canonical() && self.distinct_keys(table)
            }
            _ => false,
        };
        if !alike {
            return None;
        }
        let slot = &mut self.objects[id.0 as usize];
        let Some(HeapObject::Owned(object)) = slot else {
            unreachable!()
        };
        if room(object) == Room::Plain {
            let object = HeapObject::Owned(object.clone());
            return Some(self.alloc_leaf(id, object));
        }
        let Some(HeapObject::Owned(object)) = slot.take() else {
            unreachable!()
        };
        let contents = std::rc::Rc::new(object);
        *slot = Some(HeapObject::Shared(contents.clone()));
        Some(self.alloc_leaf(id, HeapObject::Shared(contents)))
    }
    /// Whether an object is a container that is a `LEAF`, now that sharing is
    /// on. Empty ones, which are there to be filled, are not.
    fn is_leaf(&mut self, id: ObjId) -> bool {
        let index = id.0 as usize;
        let marked = |heap: &Self| heap.sharing.as_ref().map(|sharing| sharing.marks[index]);
        match marked(self) {
            Some(mark) if mark & LEAF != 0 => return true,
            Some(_) => {}
            None => return false,
        }
        let (mut leaf, mut position) = (LEAF | BARE, 0);
        loop {
            // Looking at a tuple may note that it is a constant.
            let object = match &self.objects[index] {
                Some(HeapObject::Owned(object)) => object,
                Some(HeapObject::Shared(object)) => object,
                _ => return false,
            };
            let value = match object {
                Object::List(_) | Object::Tuple(_) => {
                    let values = object.elements().unwrap_or_default();
                    values.get(position).copied()
                }
                Object::Dict(table) | Object::Set(table) => {
                    if position == 0 && !(table.is_whole() && self.distinct_keys(table)) {
                        return false;
                    }
                    let entry = table.entry(position / 2);
                    entry.map(|entry| {
                        if position % 2 == 0 {
                            entry.key
                        } else {
                            entry.value
                        }
                    })
                }
                _ => return false,
            };
            let Some(value) = value else {
                break;
            };
            leaf &= self.leafness(value);
            if leaf == 0 {
                return false;
            }
            position += 1;
        }
        if position == 0 {
            return false;
        }
        if let Some(sharing) = &mut self.sharing {
            sharing.marks[index] |= leaf;
        }
        true
    }
    /// The marks among `LEAF` and `BARE` that a leaf keeps when `value` is put
    /// in it.
    #[inline]
    pub(super) fn leafness(&mut self, value: Value) -> u32 {
        match value.object() {
            None if value == Value::Null => 0,
            None => LEAF | BARE,
            Some(id) if self.is_constant(id) || self.copies_as_itself(value) => LEAF,
            Some(_) => 0,
        }
    }
    /// Whether no two keys of `table` are equal. A copy compares keys with
    /// equal hashes, so it would merge them.
    pub(super) fn distinct_keys(&self, table: &Table) -> bool {
        table.entries().all(|entry| {
            let mut next = entry.next;
            while let Some(link) = next {
                let other = table.entry(link.index()).unwrap();
                let mut steps = -1;
                if other.hash == entry.hash
                    && self.py_equals(other.key, entry.key, &mut steps) != Ok(false)
                {
                    return false;
                }
                next = other.next;
            }
            true
        })
    }
    /// Values a deep copy returns unchanged: everything but `Null` that is
    /// not an object, and the objects copies share.
    #[inline]
    fn copies_as_itself(&self, value: Value) -> bool {
        match value.object() {
            None => !matches!(value, Value::Null),
            Some(id) => matches!(
                self.objects[id.0 as usize],
                Some(HeapObject::Owned(
                    Object::Text(_) | Object::Range(_) | Object::Bag { .. } | Object::Drone(_)
                ))
            ),
        }
    }
    /// Gives elements to a list or tuple being made, whose handle nobody else
    /// has.
    pub(crate) fn set_elements(&mut self, sequence: Value, elements: Items) {
        let index = sequence.object().unwrap().0 as usize;
        let slot = self.objects[index].as_mut().expect("live value");
        match slot {
            HeapObject::Owned(Object::List(values)) => *values = elements,
            HeapObject::Owned(Object::Tuple(values)) => *values = elements.into(),
            _ => unreachable!(),
        }
        self.slots[index] = slot.room();
    }
    /// Takes back those of a tuple.
    fn take_elements(&mut self, tuple: Value) -> Items {
        let index = tuple.object().unwrap().0 as usize;
        match &mut self.objects[index] {
            Some(HeapObject::Owned(Object::Tuple(values))) => {
                std::mem::replace(values, Items::NONE.into()).into()
            }
            _ => unreachable!(),
        }
    }
    /// A new object that counts as allocated where `source` was.
    fn alloc_like(&mut self, source: ObjId, object: HeapObject) -> Value {
        let value = self.alloc_slot(object);
        if let (Some(sharing), Some(id)) = (&mut self.sharing, value.object()) {
            sharing.marks[id.0 as usize] = sharing.mark_like(sharing.marks[source.0 as usize]);
        }
        value
    }
    /// `object`, which has the contents of the leaf `source`.
    fn alloc_leaf(&mut self, source: ObjId, object: HeapObject) -> Value {
        let value = self.alloc_like(source, object);
        if let (Some(sharing), Some(id)) = (&mut self.sharing, value.object()) {
            let leaf = sharing.marks[source.0 as usize] & (LEAF | BARE);
            sharing.marks[id.0 as usize] |= leaf;
        }
        value
    }
    /// `dict_insert` (with a value) or `set_insert` (without) on a table
    /// whose buckets are already sized for every entry it will get. Keys
    /// with equal hashes share a bucket at any capacity and are compared
    /// newest first either way, so the same comparisons run in the same order.
    fn insert_copied(
        &self,
        table: &mut Table,
        key: Value,
        value: Option<Value>,
        known_hash: Option<i32>,
    ) -> Result<()> {
        let hash = if let Some(hash) = known_hash {
            if value.is_some() {
                table.version = table.version.wrapping_add(1);
            }
            hash
        } else {
            if value.is_some() {
                if matches!(key, Value::Null) {
                    return Err(ValueError::new("ArgumentNullException"));
                }
                self.ensure_key(key)?;
                table.version = table.version.wrapping_add(1);
            } else {
                self.ensure_key(key)?;
            }
            if matches!(key, Value::Null) {
                0
            } else {
                self.hash(key)? & i32::MAX
            }
        };
        let mut slot = table.buckets[bucket_of(hash, table.buckets.len())];
        let own = KeyHash::new(hash);
        while let Some(link) = slot {
            let index = link.index();
            let entry = table.entry(index).unwrap();
            if entry.hash == own {
                let mut steps = -1;
                let equal = if matches!(entry.key, Value::Null) {
                    matches!(key, Value::Null)
                } else {
                    self.py_equals(entry.key, key, &mut steps)?
                };
                if equal {
                    if let Some(value) = value {
                        table.entry_mut(index).unwrap().value = value;
                    }
                    return Ok(());
                }
            }
            slot = entry.next;
        }
        table.push_entry(key, value.unwrap_or(Value::None), hash);
        if value.is_none() {
            table.version = table.version.wrapping_add(1);
        }
        Ok(())
    }

    // Sharing.

    /// Begins or ends a group of copies with one map. All references to an
    /// object must be copied alike, so only the next group may share what
    /// this one copied.
    pub(crate) fn copy_group(&mut self) {
        if let Some(sharing) = &mut self.sharing {
            sharing.group = sharing.group.wrapping_add(1);
        }
    }
    /// The frozen object a deep copy refers to in place of `id`: `id` itself,
    /// or its twin when a copy would be laid out differently. None when the
    /// copy must be real.
    ///
    /// Only non-empty lists, tuples, dicts and sets that were never written
    /// after construction are frozen; their elements must be values copies
    /// return unchanged or containers that can be frozen too.
    #[inline]
    fn represent(&mut self, id: ObjId) -> Option<ObjId> {
        if let Some(shared) = self.stand_in(id) {
            return Some(shared);
        }
        let mark = self.sharing.as_deref()?.marks[id.0 as usize];
        if mark & (FROZEN | LEAF) == 0 && self.is_constant(id) {
            return Some(id);
        }
        let sharing = self.sharing.as_deref_mut()?;
        if sharing.real || sharing.is_new(id) {
            return None;
        }
        let mark = &mut sharing.marks[id.0 as usize];
        if *mark & RESULT != 0 {
            return self.represent_part(id);
        }
        if *mark & PRIVATE != 0 {
            *mark &= !(PRIVATE | QUIET);
            return self.freeze(id);
        }
        self.represent_any(id)
    }
    /// Whether an object is a builtin that a new drone can have in common with
    /// its spawner. Only a copy of a result could show that it does.
    fn is_common(&self, id: ObjId) -> bool {
        let shares = |sharing: &Sharing| sharing.split && !sharing.real;
        self.sharing.as_deref().is_some_and(shares)
            && matches!(
                &self.objects[id.0 as usize],
                Some(HeapObject::Owned(Object::Function(Function {
                    implementation: Implementation::Builtin { .. },
                    lexical_scope: None,
                    method_object: None,
                    ..
                })))
            )
    }
    /// Whether an object is a tuple that reaches nothing a script can write
    /// to (see `CONSTANT`).
    #[inline]
    fn is_constant(&mut self, id: ObjId) -> bool {
        let Some(sharing) = self.sharing.as_deref() else {
            return false;
        };
        match sharing.marks[id.0 as usize] & (CONSTANT | VARIABLE) {
            0 => self.find_constant(id),
            known => known == CONSTANT,
        }
    }
    /// The same for one that nobody asked about before. Notes the answer for
    /// all tuples it looks into: they never change.
    fn find_constant(&mut self, id: ObjId) -> bool {
        // Tuples in each other, and how much of each is known.
        let mut path: Vec<(ObjId, usize)> = vec![];
        let (mut tuple, mut position) = (id, 0);
        loop {
            let Some(Object::Tuple(values)) = self.get(Value::Object(tuple)) else {
                return false;
            };
            let marks = &self.sharing.as_ref().expect("sharing").marks;
            let mut inner = None;
            let mut constant = true;
            while let Some(value) = values.get(position) {
                match value.kind() {
                    Is::Null => return false,
                    Is::Object(child) => match self.get(*value) {
                        Some(Object::Text(_) | Object::Range(_)) => {}
                        Some(Object::Tuple(_)) => {
                            let mark = marks[child.0 as usize];
                            if mark & (CONSTANT | VARIABLE) == 0 {
                                inner = Some(child);
                                break;
                            }
                            constant = mark & CONSTANT != 0;
                        }
                        _ => constant = false,
                    },
                    _ => {}
                }
                if !constant {
                    break;
                }
                position += 1;
            }
            if let Some(child) = inner {
                path.push((tuple, position));
                (tuple, position) = (child, 0);
                continue;
            }
            let marks = &mut self.sharing.as_mut().expect("sharing").marks;
            if !constant {
                for (tuple, _) in path.iter().chain([&(tuple, 0)]) {
                    marks[tuple.0 as usize] |= VARIABLE;
                }
                return false;
            }
            marks[tuple.0 as usize] |= CONSTANT;
            match path.pop() {
                Some((outer, known)) => (tuple, position) = (outer, known + 1),
                None => return true,
            }
        }
    }
    fn represent_any(&mut self, id: ObjId) -> Option<ObjId> {
        let sharing = self.sharing.as_deref()?;
        let mark = sharing.marks[id.0 as usize];
        if mark & FROZEN == 0 {
            return self.freeze(id);
        }
        if !self.untouched(id) {
            return None;
        }
        if mark & TWIN == 0 {
            return Some(id);
        }
        let twin = self.sharing.as_deref()?.twin(id);
        twin.or_else(|| self.freeze(id))
    }
    /// What the drone of `space` gets for a result that the current drone,
    /// which ended, left behind. Nobody writes to it again, so any number of
    /// others can share it, whole. None when the copy must be real.
    pub(crate) fn share_result(&mut self, result: Value, space: u32) -> Option<Value> {
        let shared = self.shared_result(result)?;
        if self.sharing.as_ref()?.traced && self.is_traced(shared) {
            return None;
        }
        let sharing = self.sharing.as_mut()?;
        sharing
            .given
            .insert((shared, space))
            .then_some(Value::Object(shared))
    }
    /// What others share of a result that the current drone leaves behind. It
    /// reaches no function. None when it cannot be shared.
    pub(crate) fn shared_result(&mut self, result: Value) -> Option<ObjId> {
        let id = result.object()?;
        let sharing = self.sharing.as_mut()?;
        if !sharing.split || !self.is_container(result) {
            return None;
        }
        let sharing = self.sharing.as_mut()?;
        let place = (id, self.space);
        let shared = match sharing.results.get(&place) {
            Some(shared) => *shared,
            None => {
                sharing.parts.clear();
                let shared = self.share_part(id).unwrap_or(NOBODY);
                self.sharing.as_mut()?.results.insert(place, shared);
                shared
            }
        };
        (shared != NOBODY).then_some(shared)
    }
    /// The counterpart of a part of a result: the object itself, unless a
    /// drone may hold it already or its copy would be laid out differently.
    fn share_part(&mut self, id: ObjId) -> Option<ObjId> {
        let sharing = self.sharing.as_mut()?;
        let mark = sharing.marks[id.0 as usize];
        if mark & CONSTANT != 0 {
            return Some(id);
        }
        if mark & (LEAF | FROZEN) == LEAF {
            sharing.share_leaf(id, mark);
            return Some(id);
        }
        match sharing.parts.get(id) {
            Some(NOBODY) => return None, // Reached from itself.
            Some(shared) => return Some(shared),
            None => {}
        }
        if mark & LEAF == 0 && self.is_constant(id) {
            return Some(id);
        }
        self.sharing.as_mut()?.parts.insert(id, NOBODY);
        let held = mark & FROZEN != 0;
        let shared = if !held && self.share_leaves(id) {
            id
        } else {
            self.counterpart(id, held, &mut |heap, child| heap.share_part(child))?
        };
        let sharing = self.sharing.as_mut()?;
        sharing.parts.insert(id, shared);
        sharing.share(shared);
        Some(shared)
    }
    /// `share_part` for what is in a list or tuple, as long as that is leaves
    /// which nobody has yet. Whether that was all.
    fn share_leaves(&mut self, id: ObjId) -> bool {
        let Some(HeapObject::Owned(object)) = &self.objects[id.0 as usize] else {
            return false;
        };
        let (Some(values), Some(sharing)) = (object.elements(), &mut self.sharing) else {
            return false;
        };
        values.iter().all(|value| {
            let Some(child) = value.object() else {
                return *value != Value::Null;
            };
            let mark = sharing.marks[child.0 as usize];
            if mark & (CONSTANT | LEAF | FROZEN) == LEAF {
                sharing.share_leaf(child, mark);
                return true;
            }
            mark & CONSTANT != 0
        })
    }
    fn is_container(&self, value: Value) -> bool {
        matches!(
            self.get(value),
            Some(Object::List(_) | Object::Tuple(_) | Object::Dict(_) | Object::Set(_))
        )
    }
    /// Whether a part of a result may have a twin. Who has that must not get
    /// the part itself, as both would become one for the next drone.
    fn is_traced(&self, result: ObjId) -> bool {
        let marks = &self.sharing.as_ref().expect("sharing").marks;
        let mut seen = crate::fxhash::FxHashSet::default();
        let mut pending = vec![result];
        while let Some(id) = pending.pop() {
            let mark = marks[id.0 as usize];
            if mark & TRACED != 0 {
                return true;
            }
            if mark & (RESULT | LEAF) == RESULT && seen.insert(id) {
                self.look_into(id, &mut |part| pending.push(part));
            }
        }
        false
    }
    /// `represent` for a part of a result. Others share it with the whole
    /// result only, so a copy refers to its twin.
    fn represent_part(&mut self, id: ObjId) -> Option<ObjId> {
        self.trace_result(id);
        if !self.untouched(id) {
            return None;
        }
        if let Some(twin) = self.sharing.as_deref()?.twin(id) {
            return Some(twin);
        }
        let twin = self.counterpart(id, true, &mut |heap, child| heap.represent(child))?;
        let sharing = self.sharing.as_mut()?;
        sharing.set_twin(id, twin);
        sharing.freeze(twin);
        self.hold_all(twin);
        Some(twin)
    }
    /// Finds out what holds the parts of a result.
    fn trace_result(&mut self, id: ObjId) {
        self.sharing.as_mut().expect("sharing").traced = true;
        let mut pending = vec![];
        let mut next = Some(id);
        while let Some(id) = next {
            let sharing = self.sharing.as_mut().expect("sharing");
            let mark = &mut sharing.marks[id.0 as usize];
            if *mark & (RESULT | TRACED) == RESULT {
                *mark |= TRACED;
                if *mark & LEAF == 0 {
                    self.hold_all(id);
                    self.look_into(id, &mut |part| pending.push(part));
                }
            }
            next = pending.pop();
        }
    }
    /// Calls `look` for every object in container `id` as it was frozen.
    fn look_into(&self, id: ObjId, look: &mut dyn FnMut(ObjId)) {
        let object = match &self.objects[id.0 as usize] {
            Some(HeapObject::Split(split)) => &split.base,
            Some(HeapObject::Owned(object)) => object,
            Some(HeapObject::Shared(_)) | None => return,
        };
        let mut look = |value: Value| value.object().into_iter().for_each(&mut *look);
        match object {
            Object::List(values) => values.iter().copied().for_each(&mut look),
            Object::Tuple(values) => values.iter().copied().for_each(&mut look),
            Object::Dict(table) | Object::Set(table) => {
                for entry in table.entries() {
                    look(entry.key);
                    look(entry.value);
                }
            }
            _ => {}
        }
    }
    /// Whether the current drone sees everything that frozen `id` reaches as
    /// it was frozen.
    fn untouched(&mut self, id: ObjId) -> bool {
        let sharing = self.sharing.as_mut().expect("sharing");
        if !sharing.is_touched(id) {
            return true;
        }
        if sharing.viewer != Some(self.space) {
            sharing.viewer = Some(self.space);
            sharing.views.clear();
        }
        // Objects in each other, and how much was pending before the parts of
        // each. What a drone sees is noted for all of them, as many may hold
        // the same object, and copies ask about each part again.
        let mut path: Vec<(ObjId, usize)> = vec![];
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            while path.last().is_some_and(|(_, first)| pending.len() < *first) {
                path.pop();
            }
            let sharing = self.sharing.as_mut().expect("sharing");
            let changed = match sharing.views.get(id) {
                Some(view) => view == NOBODY,
                None => match &self.objects[id.0 as usize] {
                    Some(HeapObject::Split(split)) => split.is_owned(self.space),
                    _ => false,
                },
            };
            if changed {
                for id in path.iter().map(|(id, _)| *id).chain([id]) {
                    sharing.views.insert(id, NOBODY);
                }
                return false;
            }
            if sharing.views.get(id).is_some() {
                continue;
            }
            sharing.views.insert(id, id);
            path.push((id, pending.len()));
            let sharing = self.sharing.as_ref().expect("sharing");
            self.look_into(id, &mut |part| {
                if sharing.is_touched(part) {
                    pending.push(part);
                }
            });
        }
        true
    }
    /// Notes what the frozen container `id` holds.
    fn hold_all(&mut self, id: ObjId) {
        let marks = &self.sharing.as_ref().expect("sharing").marks;
        if marks[id.0 as usize] & LEAF != 0 {
            return;
        }
        let object = match &self.objects[id.0 as usize] {
            Some(HeapObject::Split(split)) => &split.base,
            Some(HeapObject::Owned(object)) => object,
            Some(HeapObject::Shared(_)) | None => return,
        };
        let sharing = self.sharing.as_mut().expect("sharing");
        let mut hold = |value: Value| {
            // Nobody writes to a constant.
            if let Some(child) = value.object()
                && sharing.marks[child.0 as usize] & (FROZEN | CONSTANT) == FROZEN
            {
                sharing.hold(child, id);
            }
        };
        match object {
            Object::List(values) => values.iter().copied().for_each(&mut hold),
            Object::Tuple(values) => values.iter().copied().for_each(&mut hold),
            Object::Dict(table) | Object::Set(table) => {
                for entry in table.entries() {
                    hold(entry.key);
                    hold(entry.value);
                }
            }
            _ => {}
        }
    }
    /// `represent` for an object that is not frozen yet, or has lost its twin.
    fn freeze(&mut self, id: ObjId) -> Option<ObjId> {
        let index = id.0 as usize;
        let sharing = self.sharing.as_deref()?;
        let banned = sharing
            .banned
            .contains(&(sharing.marks[index] >> SITE_SHIFT));
        // Empty containers are there to be filled.
        let empty = match self.get(Value::Object(id)) {
            Some(Object::List(values)) => values.is_empty(),
            Some(Object::Tuple(values)) => values.is_empty(),
            Some(Object::Dict(table) | Object::Set(table)) => table.count() == 0,
            _ => true,
        };
        // Whoever comes by here again finds that it is private: what holds
        // itself must be copied.
        let mark = &mut self.sharing.as_mut().unwrap().marks[index];
        *mark = (*mark | PRIVATE) & !QUIET;
        if banned || empty {
            return None;
        }
        let shared = self.counterpart(id, false, &mut |heap, child| heap.represent(child))?;
        let sharing = self.sharing.as_mut().unwrap();
        let mark = &mut sharing.marks[index];
        *mark &= !PRIVATE;
        if shared != id {
            sharing.set_twin(id, shared);
            sharing.freeze(shared);
        }
        sharing.freeze(id);
        if shared != id {
            self.hold_all(shared);
        }
        self.hold_all(id);
        Some(shared)
    }
    /// An object like the copy of container `id`, given what stands in for
    /// the containers in it: `id` itself where that is one, unless `other`.
    fn counterpart(
        &mut self,
        id: ObjId,
        other: bool,
        stand_in: &mut dyn FnMut(&mut Self, ObjId) -> Option<ObjId>,
    ) -> Option<ObjId> {
        if other {
            if let Some(copy) = self.copy_leaf(id) {
                return copy.object();
            }
        } else if self.is_leaf(id) {
            return Some(id);
        }
        let sharing = self.sharing.as_deref_mut()?;
        let split = sharing.split;
        let first = sharing.nested.len();
        let mut nested = std::mem::take(&mut sharing.nested);
        let same = self.list_nested(id, &mut nested);
        let last = nested.len();
        self.sharing.as_mut()?.nested = nested;
        let mut changed = other || same == Some(false);
        let mut found = same;
        for index in first..last {
            let child = self.sharing.as_ref()?.nested[index].1;
            let Some(shared) = stand_in(self, child) else {
                found = None;
                break;
            };
            changed |= shared != child;
            self.sharing.as_mut()?.nested[index].1 = shared;
        }
        let shared = match found {
            Some(_) if !changed => Some(id),
            Some(same) if split => {
                let nested = std::mem::take(&mut self.sharing.as_mut()?.nested);
                let object = self.with_nested(id, same, &nested[first..last]);
                self.sharing.as_mut()?.nested = nested;
                object.and_then(|object| self.alloc_like(id, HeapObject::Owned(object)).object())
            }
            _ => None,
        };
        self.sharing.as_mut()?.nested.truncate(first);
        shared
    }
    /// Adds the containers in container `id` that are no constants to
    /// `nested`, with their places. Returns whether a copy would be laid out
    /// like `id`, or None when something in it cannot be shared.
    fn list_nested(&self, id: ObjId, nested: &mut Vec<(u32, ObjId)>) -> Option<bool> {
        let marks = &self.sharing.as_ref()?.marks;
        let mut note = |place: usize, value: Value| -> Option<()> {
            let Some(child) = value.object() else {
                return (value != Value::Null).then_some(());
            };
            let mark = marks[child.0 as usize];
            if mark & CONSTANT != 0 {
                return Some(());
            }
            if mark & LEAF != 0 {
                nested.push((place as u32, child));
                return Some(());
            }
            match self.get(value)? {
                Object::Text(_) | Object::Range(_) | Object::Bag { .. } | Object::Drone(_) => {}
                Object::List(_) | Object::Tuple(_) | Object::Dict(_) | Object::Set(_) => {
                    nested.push((place as u32, child));
                }
                _ => return None,
            }
            Some(())
        };
        match self.get(Value::Object(id))? {
            object @ (Object::List(_) | Object::Tuple(_)) => {
                for (place, value) in object.elements()?.iter().enumerate() {
                    note(place, *value)?;
                }
                Some(true)
            }
            Object::Dict(table) | Object::Set(table) => {
                for (slot, seat) in table.slots.iter().enumerate() {
                    let Seat::Taken(entry) = seat else {
                        continue;
                    };
                    note(2 * slot, entry.key)?;
                    if !table.is_set {
                        note(2 * slot + 1, entry.value)?;
                    }
                }
                Some(table.is_whole() && self.distinct_keys(table))
            }
            _ => None,
        }
    }
    /// The copy of container `id` with other containers in it (see
    /// `list_nested`). `same` says whether it is laid out like `id`.
    fn with_nested(&self, id: ObjId, same: bool, nested: &[(u32, ObjId)]) -> Option<Object> {
        let mut object = self.get(Value::Object(id))?.clone();
        match &mut object {
            Object::List(values) => {
                for &(place, shared) in nested {
                    values[place as usize] = Value::Object(shared);
                }
            }
            Object::Tuple(values) => {
                for &(place, shared) in nested {
                    values[place as usize] = Value::Object(shared);
                }
            }
            Object::Dict(table) | Object::Set(table) => {
                for &(place, shared) in nested {
                    let entry = table.entry_mut(place as usize / 2)?;
                    let part = if place % 2 == 0 {
                        &mut entry.key
                    } else {
                        &mut entry.value
                    };
                    *part = Value::Object(shared);
                }
                if !same && self.distinct_keys(table) {
                    *table = table.compacted();
                } else if !same {
                    // As in `deep_copy_with`. Equal contents have equal hashes.
                    let live = table.count();
                    let mut copy = Table::new(table.is_set, 0);
                    copy.slots = Vec::with_capacity(live);
                    copy.buckets = Table::empty_buckets(Table::grown_capacity(live));
                    for entry in table.entries() {
                        let value = (!table.is_set).then_some(entry.value);
                        self.insert_copied(&mut copy, entry.key, value, Some(entry.hash.get()))
                            .ok()?;
                    }
                    if copy.slots.len() != live {
                        copy.rebucket(Table::grown_capacity(copy.slots.len()));
                    }
                    *table = copy;
                }
            }
            _ => return None,
        }
        Some(object)
    }
}
