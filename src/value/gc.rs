use super::*;
use crate::fxhash::FxHashSet;

pub trait ScopeRoots {
    fn scope_stores(&mut self, scope: u32) -> Result<Vec<StoreId>>;
    fn scope_values(&mut self, _: u32) -> Result<Vec<Value>> {
        Ok(vec![])
    }
    fn implementation_values(&mut self, _: &Implementation) -> Result<Vec<Value>> {
        Ok(vec![])
    }
    fn push_scope_stores(&mut self, scope: u32, out: &mut Vec<StoreId>) -> Result<()> {
        out.extend(self.scope_stores(scope)?);
        Ok(())
    }
    fn push_scope_values(&mut self, scope: u32, out: &mut Vec<Value>) -> Result<()> {
        out.extend(self.scope_values(scope)?);
        Ok(())
    }
    fn push_implementation_values(
        &mut self,
        implementation: &Implementation,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        out.extend(self.implementation_values(implementation)?);
        Ok(())
    }
}
pub struct NoScopeRoots;
impl ScopeRoots for NoScopeRoots {
    fn scope_stores(&mut self, _: u32) -> Result<Vec<StoreId>> {
        Err(ValueError::new("unsupported_scope_roots"))
    }
}
#[derive(Clone, Debug)]
pub struct Collection {
    pub objects_freed: usize,
    pub stores_freed: Vec<StoreId>,
    pub objects_live: usize,
    pub stores_live: usize,
    /// Elements that it looked at.
    pub elements: usize,
}
enum Root {
    Object(ObjId),
    /// What a space sees of an object that has versions.
    Version(ObjId, u32),
    Store(StoreId),
    Scope(u32),
}

fn object_root(value: Value) -> Option<Root> {
    value.object().map(Root::Object)
}

impl ValueIterator {
    pub fn source(&self) -> Value {
        self.source
    }
}

impl Heap {
    pub fn allocations_since_collection(&self) -> usize {
        self.allocations_since_collection
    }
    /// Words that the containers and texts among those allocations took.
    pub fn words_since_collection(&self) -> usize {
        self.words_since_collection
    }
    pub fn object_slots(&self) -> usize {
        self.objects.len()
    }
    pub fn collect(&mut self, values: &[Value], stores: &[StoreId]) -> Result<Collection> {
        self.collect_with(values, stores, &mut NoScopeRoots)
    }
    /// Collection is explicit at VM safepoints. The caller roots every active
    /// frame/iterator, module cache and namespace and resolves lexical scopes.
    /// A missing scope hook fails before sweeping, preserving all objects.
    pub fn collect_with(
        &mut self,
        values: &[Value],
        stores: &[StoreId],
        scopes: &mut impl ScopeRoots,
    ) -> Result<Collection> {
        let mut store_marks = vec![false; self.stores.len()];
        self.collect_with_marks(values, stores, scopes, &mut store_marks)
    }
    pub fn collect_with_marks(
        &mut self,
        values: &[Value],
        stores: &[StoreId],
        scopes: &mut impl ScopeRoots,
        store_marks: &mut Vec<bool>,
    ) -> Result<Collection> {
        let mut object_marks = vec![false; self.objects.len()];
        store_marks.clear();
        store_marks.resize(self.stores.len(), false);
        let mut scope_marks = FxHashSet::default();
        let mut scratch_stores = Vec::new();
        let mut scratch_values = Vec::new();
        let mut work: Vec<Root> = Vec::with_capacity(values.len() + stores.len());
        work.extend(values.iter().copied().filter_map(object_root));
        work.extend(stores.iter().copied().map(Root::Store));
        // Versions of a drone are for itself, and once it has ended for those
        // who have its handle and can ask for its result.
        let mut living: FxHashSet<u32> = self.living.iter().copied().collect();
        let all = living.is_empty();
        let mut split = vec![];
        let mut elements = 0;
        let mut dormant: crate::fxhash::FxHashMap<u32, Vec<ObjId>> = Default::default();
        while let Some(root) = work.pop() {
            match root {
                Root::Object(id) | Root::Version(id, _) => {
                    let index = id.0 as usize;
                    let version = match root {
                        Root::Version(_, space) => Some(space),
                        _ => None,
                    };
                    if version.is_none() {
                        if !self.is_live_value(Value::Object(id)) {
                            return Err(ValueError::new("error_invalid_value_handle"));
                        }
                        if std::mem::replace(&mut object_marks[index], true) {
                            continue;
                        }
                        if let Some(sharing) = &self.sharing
                            && sharing.marks[index] & BARE != 0
                        {
                            continue;
                        }
                    }
                    let object = match (&self.objects[index], version) {
                        (Some(HeapObject::Owned(object)), _) => object,
                        (Some(HeapObject::Shared(object)), _) => object,
                        (Some(HeapObject::Split(versions)), Some(space)) => versions.view(space),
                        (Some(HeapObject::Split(versions)), None) => {
                            split.push(index);
                            for space in versions.spaces() {
                                if all || living.contains(&space) {
                                    work.push(Root::Version(id, space));
                                } else {
                                    dormant.entry(space).or_default().push(id);
                                }
                            }
                            &versions.base
                        }
                        (None, _) => continue,
                    };
                    {
                        elements += object.extent();
                        match object {
                            Object::List(values) => {
                                work.extend(values.iter().copied().filter_map(object_root))
                            }
                            Object::Sequence(values) => {
                                work.extend(values.iter().copied().filter_map(object_root))
                            }
                            Object::Tuple(values) => {
                                work.extend(values.iter().copied().filter_map(object_root))
                            }
                            Object::Dict(table) | Object::Set(table) => {
                                for entry in table.entries() {
                                    work.extend(object_root(entry.key));
                                    work.extend(object_root(entry.value));
                                }
                            }
                            Object::Module(module) => work.push(Root::Store(module.fields)),
                            Object::Bag { fields, hidden, .. } => {
                                work.push(Root::Store(*fields));
                                if let Some(hidden) = hidden {
                                    work.push(Root::Store(*hidden));
                                }
                            }
                            Object::Function(function) => {
                                scratch_values.clear();
                                scopes.push_implementation_values(
                                    &function.implementation,
                                    &mut scratch_values,
                                )?;
                                work.extend(scratch_values.iter().copied().filter_map(object_root));
                                work.extend(function.method_object.and_then(object_root));
                                if let Some(scope) = function.lexical_scope {
                                    work.push(Root::Scope(scope));
                                }
                            }
                            Object::Drone(drone) => {
                                work.extend(drone.return_value.and_then(object_root));
                                let space = drone.generation as u32;
                                if !all && living.insert(space) {
                                    let ids = dormant.remove(&space).unwrap_or_default();
                                    work.extend(ids.into_iter().map(|id| Root::Version(id, space)));
                                }
                            }
                            Object::Text(_) | Object::Range(_) => (),
                        }
                    }
                }
                Root::Store(id) => {
                    let index = id.0 as usize;
                    if index >= store_marks.len() || self.stores[index].is_none() {
                        return Err(ValueError::new("error_invalid_store_handle"));
                    }
                    if store_marks[index] {
                        continue;
                    }
                    store_marks[index] = true;
                    work.extend(
                        self.stores[index]
                            .as_ref()
                            .unwrap()
                            .values()
                            .iter()
                            .copied()
                            .filter_map(object_root),
                    );
                }
                Root::Scope(scope) => {
                    if scope_marks.insert(scope) {
                        scratch_stores.clear();
                        scopes.push_scope_stores(scope, &mut scratch_stores)?;
                        work.extend(scratch_stores.iter().copied().map(Root::Store));
                        scratch_values.clear();
                        scopes.push_scope_values(scope, &mut scratch_values)?;
                        work.extend(scratch_values.iter().copied().filter_map(object_root));
                    }
                }
            }
        }
        for index in split.into_iter().filter(|_| !all) {
            let Some(HeapObject::Split(versions)) = &mut self.objects[index] else {
                unreachable!()
            };
            versions.more.retain(|(space, _)| living.contains(space));
            if living.contains(&versions.space) {
                continue;
            }
            if let Some((space, own)) = versions.more.pop() {
                (versions.space, versions.own) = (space, own);
                continue;
            }
            let Some(HeapObject::Split(versions)) = self.objects[index].take() else {
                unreachable!()
            };
            self.slots[index] = room(&versions.base);
            self.objects[index] = Some(HeapObject::Owned(versions.base));
        }
        if let Some(sharing) = &mut self.sharing {
            sharing.viewer = None;
            let twins = &mut sharing.twins;
            sharing.twinned.retain(|id| {
                let twin = &mut twins[id.0 as usize];
                let both = object_marks[id.0 as usize] && object_marks[twin.0 as usize];
                if !both {
                    *twin = NOBODY;
                }
                both
            });
            let known = |space: &u32| all || living.contains(space);
            sharing
                .given
                .retain(|(id, space)| object_marks[id.0 as usize] && known(space));
            sharing.results.retain(|(id, space), shared| {
                object_marks[id.0 as usize]
                    && known(space)
                    && (*shared == NOBODY || object_marks[shared.0 as usize])
            });
        }
        let mut objects_freed = 0;
        let mut stores_freed = vec![];
        let mut objects_live = 0;
        let mut stores_live = 0;
        for (index, (slot, marked)) in self.slots.iter_mut().zip(object_marks).enumerate() {
            if marked {
                objects_live += 1;
                continue;
            }
            match std::mem::replace(slot, Room::Free) {
                Room::Free => continue,
                Room::Plain => {}
                Room::Owner => self.objects[index] = None,
            }
            objects_freed += 1;
            self.free_objects.push(ObjId(index as u32));
            let generation = &mut self.object_generations[index];
            *generation = generation
                .checked_add(1)
                .expect("object identity exhausted");
        }
        for (index, (store, &marked)) in self.stores.iter_mut().zip(store_marks.iter()).enumerate()
        {
            if marked {
                stores_live += 1;
            } else if store.take().is_some() {
                let id = StoreId(index as u32);
                stores_freed.push(id);
                self.free_stores.push(id);
            }
        }
        self.allocations_since_collection = 0;
        self.words_since_collection = 0;
        Ok(Collection {
            objects_freed,
            stores_freed,
            objects_live,
            stores_live,
            elements,
        })
    }
}
