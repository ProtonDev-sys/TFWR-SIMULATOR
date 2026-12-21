use super::*;
use crate::fxhash::FxHashMap;

/// The copies made so far of each object, by object index. Clearing starts
/// a new epoch instead of touching every entry.
#[derive(Default, Debug)]
pub struct ObjectCopies {
    epochs: Vec<u32>,
    targets: Vec<ObjId>,
    epoch: u32,
}
impl ObjectCopies {
    #[inline]
    pub fn get(&self, id: ObjId) -> Option<ObjId> {
        let index = id.0 as usize;
        (self.epochs.get(index) == Some(&self.epoch)).then(|| self.targets[index])
    }
    #[inline]
    fn insert(&mut self, id: ObjId, target: ObjId) {
        let index = id.0 as usize;
        if index >= self.epochs.len() {
            let len = (index + 1).max(self.epochs.len() * 2);
            self.epochs.resize(len, 0);
            self.targets.resize(len, ObjId(0));
        }
        self.epochs[index] = self.epoch;
        self.targets[index] = target;
    }
    fn clear(&mut self) {
        // Epoch 0 marks entries never written.
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epochs.fill(0);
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
        let count = self.store(source).fields.len();
        let mut fields = Vec::with_capacity(count);
        let mut failure = None;
        for position in 0..count {
            // Copying writes only to new objects and stores, never the source.
            let binding = &self.store(source).fields[position];
            let (symbol, value, is_static) = (binding.symbol, binding.value, binding.is_static);
            match self.deep_copy_with(value, copies, scopes) {
                Ok(value) => fields.push(Binding {
                    symbol,
                    value,
                    is_static,
                }),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        let index = if failure.is_none() {
            std::rc::Rc::clone(&self.store(source).index)
        } else {
            std::rc::Rc::new(
                fields
                    .iter()
                    .enumerate()
                    .map(|(position, binding)| (binding.symbol, position))
                    .collect(),
            )
        };
        let store = self.stores[target.0 as usize]
            .as_mut()
            .expect("live namespace");
        debug_assert!(store.fields.is_empty() && store.version == 0);
        // `version` counts sets, wrapping, from zero.
        store.version = fields.len() as u32;
        store.fields = fields;
        store.index = index;
        failure.map_or(Ok(()), Err)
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
        let slot = self.objects[id.0 as usize].as_ref().expect("live value");
        if matches!(
            slot,
            HeapObject::Owned(
                Object::Text(_) | Object::Range(_) | Object::Bag { .. } | Object::Drone(_)
            )
        ) {
            return Ok(value);
        }
        if self.sharing.is_some()
            && match self.share_fast(id) {
                Some(frozen) => frozen,
                None => self.share(id),
            }
        {
            return Ok(value);
        }
        let slot = self.objects[id.0 as usize].as_ref().expect("live value");
        if let Some(copy) = copies.objects.get(id) {
            return Ok(Value::Object(copy));
        }
        // Memoize distinct handles even when the payload can be shared. A
        // nested handle needs recursive copying, and Null must still fail at
        // its original position with the earlier elements visible.
        let shared = match slot {
            HeapObject::Shared(shared) => Some(shared.clone()),
            HeapObject::Owned(Object::List(v) | Object::Tuple(v))
                if !v.is_empty()
                    && v.iter()
                        .all(|v| !matches!(v.kind(), Is::Object(_) | Is::Null)) =>
            {
                let slot = &mut self.objects[id.0 as usize];
                let Some(HeapObject::Owned(object)) = slot.take() else {
                    unreachable!()
                };
                let shared = std::rc::Rc::new(object);
                *slot = Some(HeapObject::Shared(shared.clone()));
                Some(shared)
            }
            HeapObject::Owned(Object::Dict(table) | Object::Set(table))
                if table.copies_as_shared() && self.distinct_keys(table) =>
            {
                let slot = &mut self.objects[id.0 as usize];
                let Some(HeapObject::Owned(object)) = slot.take() else {
                    unreachable!()
                };
                let shared = std::rc::Rc::new(object);
                *slot = Some(HeapObject::Shared(shared.clone()));
                Some(shared)
            }
            _ => None,
        };
        if let Some(shared) = shared {
            let target = self.alloc_slot(HeapObject::Shared(shared));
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
                slots: table.entries.len(),
                live: table.count,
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
                if count == 0 {
                    let target = self.alloc(if tuple {
                        Object::Tuple(vec![])
                    } else {
                        Object::List(vec![])
                    });
                    copies.objects.insert(id, target.object().unwrap());
                    return Ok(target);
                }
                let target = self.alloc(if tuple {
                    Object::Tuple(vec![])
                } else {
                    Object::List(vec![])
                });
                copies.objects.insert(id, target.object().unwrap());
                let mut elements = Vec::with_capacity(count);
                for position in 0..count {
                    let element = match self.get(Value::Object(id)) {
                        Some(Object::List(values) | Object::Tuple(values)) => values[position],
                        _ => unreachable!(),
                    };
                    if self.copies_as_itself(element) {
                        elements.push(element);
                        continue;
                    }
                    // A tuple key's hash and equality read its elements, so
                    // a tuple shows the elements copied so far while the
                    // rest are copied. Nothing reads a list during a copy:
                    // lists are never keys or parts of keys.
                    let copied = if tuple {
                        self.set_elements(target, elements);
                        let copied = self.deep_copy_with(element, copies, scopes);
                        elements = self.take_elements(target);
                        copied
                    } else {
                        self.deep_copy_with(element, copies, scopes)
                    };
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
                let target = self.alloc(if set {
                    Object::Set(Table::new(true, 0))
                } else {
                    Object::Dict(Table::new(false, 0))
                });
                copies.objects.insert(id, target.object().unwrap());
                // The copy inserts the live entries in slot order. Nothing
                // reads a dict or set during a copy (neither can be a key or
                // part of one), so it is built aside and installed at the end.
                let mut table = Table::new(set, 0);
                table.entries = Vec::with_capacity(live);
                table.buckets = vec![None; Table::grown_capacity(live)];
                let mut result = Ok(());
                for position in 0..slots {
                    let (orig_key, value, orig_hash) = match self.get(Value::Object(id)) {
                        Some(Object::Dict(table) | Object::Set(table)) => {
                            match &table.entries[position] {
                                Some(entry) => (entry.key, entry.value, entry.hash),
                                None => continue,
                            }
                        }
                        _ => unreachable!(),
                    };
                    let key_hash_stable = match orig_key.kind() {
                        Is::Null => false,
                        Is::Object(kid) => matches!(
                            self.objects[kid.0 as usize],
                            Some(HeapObject::Shared(ref obj))
                                if matches!(obj.as_ref(), Object::Tuple(_))
                        ),
                        _ => true,
                    };
                    let inserted = self
                        .deep_copy_with(orig_key, copies, scopes)
                        .and_then(|key| {
                            let known_hash = key_hash_stable.then_some(orig_hash);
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
                if table.entries.len() != live {
                    table.rebucket(Table::grown_capacity(table.entries.len()));
                }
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
                    self.copy_bindings_with(source, fields, copies, scopes)?;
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
                    Some(scope) => Some(if let Some(scope) = copies.scopes.get(&scope) {
                        *scope
                    } else {
                        scopes.copy_scope(scope, self, copies)?
                    }),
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
    /// Whether no two keys of `table` are equal. A copy compares keys with
    /// equal hashes, so it would merge them.
    pub(super) fn distinct_keys(&self, table: &Table) -> bool {
        table.entries.iter().flatten().all(|entry| {
            let mut next = entry.next;
            while let Some(link) = next {
                let other = table.entries[link.index()].as_ref().unwrap();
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
    fn set_elements(&mut self, sequence: Value, elements: Vec<Value>) {
        match self.get_mut(sequence) {
            Some(Object::List(values) | Object::Tuple(values)) => *values = elements,
            _ => unreachable!(),
        }
    }
    fn take_elements(&mut self, sequence: Value) -> Vec<Value> {
        match self.get_mut(sequence) {
            Some(Object::List(values) | Object::Tuple(values)) => std::mem::take(values),
            _ => unreachable!(),
        }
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
        let mut slot = table.buckets[hash as usize % table.buckets.len()];
        while let Some(link) = slot {
            let index = link.index();
            let entry = table.entries[index].as_ref().unwrap();
            if entry.hash == hash {
                let mut steps = -1;
                let equal = if matches!(entry.key, Value::Null) {
                    matches!(key, Value::Null)
                } else {
                    self.py_equals(entry.key, key, &mut steps)?
                };
                if equal {
                    if let Some(value) = value {
                        table.entries[index].as_mut().unwrap().value = value;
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
}
