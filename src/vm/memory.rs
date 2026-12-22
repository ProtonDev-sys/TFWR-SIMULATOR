//! Tracing happens only between scheduler steps, when every interpreter value
//! resides in a continuation, namespace, cache, or explicit scheduler root.
use super::*;
use crate::fxhash::FxHashMap;
use value::{CloneMap, Collection, ScopeCloner, ScopeRoots};

pub(super) fn allocate_scope(
    scopes: &mut Vec<Scope>,
    free: &mut Vec<u32>,
    mut scope: Scope,
) -> u32 {
    if let Some(id) = free.pop() {
        scope.generation = scopes[id as usize]
            .generation
            .checked_add(1)
            .expect("scope identity exhausted");
        scopes[id as usize] = scope;
        id
    } else {
        let id = scopes.len() as u32;
        scopes.push(scope);
        id
    }
}

struct ScopeGraph<'a> {
    scopes: &'a [Scope],
    codes: &'a [Code],
    marked_codes: Vec<bool>,
    /// 0 = unvisited, 1 = active on current chain (cycle check), 2 = done.
    marked_scopes: Vec<u8>,
    marked_value_scopes: Vec<bool>,
}
impl ScopeGraph<'_> {
    fn push_code_values(&mut self, id: u32, out: &mut Vec<Value>) -> Result<()> {
        // The fast engine keeps no code instances.
        if self.codes.is_empty() {
            return Ok(());
        }
        let code = self
            .codes
            .get(id as usize)
            .filter(|code| code.live)
            .ok_or_else(|| ValueError::new("error_invalid_code_handle"))?;
        let slot = &mut self.marked_codes[id as usize];
        if !*slot {
            *slot = true;
            out.extend(code.cache_values());
        }
        Ok(())
    }
}
impl ScopeRoots for ScopeGraph<'_> {
    fn scope_stores(&mut self, id: u32) -> Result<Vec<StoreId>> {
        let mut stores = vec![];
        self.push_scope_stores(id, &mut stores)?;
        Ok(stores)
    }
    fn push_scope_values(&mut self, mut id: u32, out: &mut Vec<Value>) -> Result<()> {
        while let Some(slot) = self.marked_value_scopes.get_mut(id as usize) {
            if *slot {
                break;
            }
            *slot = true;
            let scope = &self.scopes[id as usize];
            out.extend(scope.locals.iter().map(|local| local.value));
            for location in [scope.function, scope.call_site].into_iter().flatten() {
                self.push_code_values(location.module, out)?;
            }
            if let Some(parent) = scope.parent {
                id = parent;
            } else {
                break;
            }
        }
        Ok(())
    }
    fn push_implementation_values(
        &mut self,
        implementation: &Implementation,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        if let Implementation::Script { module, .. } = implementation {
            self.push_code_values(*module, out)?;
        }
        Ok(())
    }
    fn push_scope_stores(&mut self, mut id: u32, out: &mut Vec<StoreId>) -> Result<()> {
        let mut path = Vec::new();
        loop {
            let scope = self
                .scopes
                .get(id as usize)
                .filter(|scope| scope.live)
                .ok_or_else(|| ValueError::new("error_invalid_scope_handle"))?;
            match self.marked_scopes[id as usize] {
                1 => return Err(ValueError::new("error_invalid_scope_cycle")),
                2 => break,
                _ => {}
            }
            self.marked_scopes[id as usize] = 1;
            path.push(id);
            if scope.fields != NO_STORE {
                out.push(scope.fields);
            }
            if let Some(parent) = scope.parent {
                id = parent;
            } else {
                break;
            }
        }
        for visited in path {
            self.marked_scopes[visited as usize] = 2;
        }
        Ok(())
    }
}

/// A module-level name a function can read, and the position its binding last
/// had in a namespace.
pub(super) struct Use {
    pub symbol: u32,
    pub hint: std::cell::Cell<u32>,
}
/// What code can read of the modules it belongs to: enough to leave the rest
/// out of a drone's copy.
#[derive(Default)]
pub(super) struct Uses {
    /// By function number.
    pub functions: Vec<Rc<[Use]>>,
    /// By symbol: whether code reads an attribute of that name.
    pub members: Vec<bool>,
    /// The names functions read, those of one function together.
    pub order: Vec<u32>,
}
/// Stores with parts still to copy.
enum Rest {
    Function(usize, u32, u32),
    Module(StoreId, StoreId),
}

/// What a drone that ended leaves to the next one that is spawned alike: its
/// copy of the spawner's namespace, with copies of the functions in it. Such
/// copies are most of the work of spawning.
pub(super) struct Estate {
    /// The number of the spawned function, the scope it was copied from, and
    /// how many names that had. Only `spawner`'s drone has that scope.
    entry: u32,
    source: u32,
    names: usize,
    pub spawner: u32,
    scope: u32,
    /// Functions of the source by position, and their copies.
    functions: Vec<(u32, Value, Value)>,
    /// Positions of all else that the code reads.
    others: Vec<u32>,
}
impl Estate {
    pub fn roots(&self, values: &mut Vec<Value>, scopes: &mut Vec<u32>) {
        for &(_, function, copy) in &self.functions {
            values.extend([function, copy]);
        }
        scopes.extend([self.source, self.scope]);
    }
}

struct ScopeCopies<'a> {
    uses: Option<&'a Uses>,
    rest: Vec<Rest>,
    /// Positions of the names that the copied code reads.
    read: Vec<u32>,

    scopes: &'a mut Vec<Scope>,
    free: &'a mut Vec<u32>,
    codes: &'a mut Vec<Code>,
    free_codes: &'a mut Vec<u32>,
    code_revision: &'a mut u64,
    code_copies: &'a mut FxHashMap<u32, u32>,
    last_code: (u32, u32),
    last_scope: (u32, u32),
}

fn copy_code(codes: &mut Vec<Code>, free_codes: &mut Vec<u32>, module: u32) -> u32 {
    let mut code = codes[module as usize].empty_copy();
    if let Some(id) = free_codes.pop() {
        code.generation = codes[id as usize]
            .generation
            .checked_add(1)
            .expect("code identity exhausted");
        codes[id as usize] = code;
        id
    } else {
        let id = codes.len() as u32;
        codes.push(code);
        id
    }
}

impl ScopeCloner for ScopeCopies<'_> {
    fn copy_implementation(
        &mut self,
        implementation: Implementation,
        _: &mut CloneMap,
    ) -> Result<Implementation> {
        let Implementation::Script { module, node } = implementation else {
            return Ok(implementation);
        };
        if self.codes.is_empty() {
            return Ok(implementation);
        }
        let target = if self.last_code.0 == module {
            self.last_code.1
        } else if let Some(target) = self.code_copies.get(&module) {
            self.last_code = (module, *target);
            *target
        } else {
            let target = copy_code(self.codes, self.free_codes, module);
            *self.code_revision += 1;
            self.code_copies.insert(module, target);
            self.last_code = (module, target);
            target
        };
        Ok(Implementation::Script {
            module: target,
            node,
        })
    }
    #[inline]
    fn slices(&self) -> bool {
        self.uses.is_some()
    }
    fn copied_function(&mut self, function: usize, source: u32, scope: u32) {
        if self.uses.is_some() {
            self.rest.push(Rest::Function(function, source, scope));
        }
    }
    fn copied_module(&mut self, source: StoreId, store: StoreId) {
        self.rest.push(Rest::Module(source, store));
    }
    fn copy_scope(&mut self, id: u32, heap: &mut Heap, copies: &mut CloneMap) -> Result<u32> {
        if self.last_scope.0 == id {
            return Ok(self.last_scope.1);
        }
        if let Some(copy) = copies.scopes.get(&id) {
            self.last_scope = (id, *copy);
            return Ok(*copy);
        }
        let source = self
            .scopes
            .get(id as usize)
            .filter(|scope| scope.live)
            .ok_or_else(|| ValueError::new("error_invalid_scope_handle"))?;
        let (source_fields, source_parent) = (source.fields, source.parent);
        let local_count = source.locals.len();
        let copy = Scope {
            fields: NO_STORE,
            locals: vec![],
            parent: None,
            function: source.function,
            call_site: source.call_site,
            live: source.live,
            generation: source.generation,
        };
        let fields = if source_fields == NO_STORE {
            heap.count_allocation();
            NO_STORE
        } else {
            heap.new_store()
        };
        let target = allocate_scope(self.scopes, self.free, Scope { fields, ..copy });
        copies.scopes.insert(id, target);
        self.last_scope = (id, target);
        let parent = source_parent
            .map(|parent| self.copy_scope(parent, heap, copies))
            .transpose()?;
        self.scopes[target as usize].parent = parent;
        // Scope.DeepCopy allocates its own vars dictionary without registering
        // that dictionary in the native copy map. Module dictionaries do register.
        if source_fields == NO_STORE {
            // Copying writes only to new scopes, so the source is read in place.
            let mut locals = Vec::with_capacity(local_count);
            for position in 0..local_count {
                let Local { value, is_static } = self.scopes[id as usize].locals[position];
                locals.push(Local {
                    value: heap.deep_copy_with(value, copies, self)?,
                    is_static,
                });
            }
            self.scopes[target as usize].locals = locals;
        } else if self.uses.is_some() {
            heap.outline(source_fields, fields)?;
        } else {
            heap.copy_bindings_with(source_fields, fields, copies, self)?;
        }
        Ok(target)
    }
}
impl ScopeCopies<'_> {
    /// Copies what the copied functions and modules can still reach.
    fn finish(&mut self, heap: &mut Heap, copies: &mut CloneMap) -> Result<()> {
        let Some(uses) = self.uses else {
            return Ok(());
        };
        while let Some(rest) = self.rest.pop() {
            match rest {
                Rest::Function(function, source, scope) => {
                    let (source, target) = (self.fields(source), self.fields(scope));
                    let names = uses
                        .functions
                        .get(function)
                        .ok_or_else(|| ValueError::new("unknown function"))?;
                    for name in &**names {
                        let hint = name.hint.get() as usize;
                        if let Some(position) = heap.store_position(source, name.symbol, hint) {
                            name.hint.set(position as u32);
                            self.read.push(position as u32);
                            heap.copy_field(source, target, position, copies, self)?;
                        }
                    }
                }
                Rest::Module(source, target) => {
                    for position in 0..heap.store(source).values().len() {
                        let symbol = heap.store(source).field(position).symbol as usize;
                        if uses.members.get(symbol) == Some(&true) {
                            heap.copy_field(source, target, position, copies, self)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    /// The namespace of the module a scope belongs to.
    fn fields(&self, mut scope: u32) -> StoreId {
        loop {
            let entry = &self.scopes[scope as usize];
            match entry.parent {
                Some(parent) if entry.fields == NO_STORE => scope = parent,
                _ => return entry.fields,
            }
        }
    }
}

fn activation_roots(
    active: &Activation,
    values: &mut Vec<Value>,
    scopes: &mut Vec<u32>,
    codes: &mut Vec<u32>,
) {
    values.push(active.value);
    scopes.push(active.globals);
    scopes.extend(active.calls.iter().copied());
    codes.extend(active.current.map(|location| location.module));
}
impl Thread {
    fn roots(&self, values: &mut Vec<Value>, scopes: &mut Vec<u32>, codes: &mut Vec<u32>) {
        activation_roots(&self.active, values, scopes, codes);
        values.extend(self.modules.values().copied());
        values.extend(self.handle);
        if let Some(request) = &self.request {
            values.extend(request.arguments.iter().copied());
        }
        values.extend(self.stack.iter().copied());
        values.extend(self.iterators.iter().map(ValueIterator::source));
        for frame in &self.frames {
            codes.push(frame.module);
            if let FrameKind::Import(state) = &frame.kind {
                activation_roots(&state.0, values, scopes, codes);
                values.push(state.1);
            }
        }
    }
}

impl Vm {
    pub(super) fn clone_code_instance(&mut self, module: u32) -> u32 {
        let id = copy_code(&mut self.codes, &mut self.free_codes, module);
        self.code_revision += 1;
        id
    }
    /// Copy a group of drone roots with one map, retaining aliases and cycles
    /// across argument, closure and module boundaries.
    pub fn copy_values(&mut self, values: &[Value]) -> Result<Vec<Value>> {
        self.copy_used(values, None)
    }
    /// Copies a drone's result for one that waited for it. That drone may
    /// hold parts of it already, so nothing is shared.
    pub fn copy_result(&mut self, result: Value) -> Result<Value> {
        self.copy_used_result(result, None)
    }
    pub(super) fn copy_used_result(&mut self, result: Value, uses: Option<&Uses>) -> Result<Value> {
        self.heap.share_nothing(true);
        let copied = self.copy_used(&[result], uses);
        self.heap.share_nothing(false);
        Ok(copied?[0])
    }
    /// `copy_values`, without what `uses` says copied code cannot read: those
    /// names are left unassigned.
    pub(super) fn copy_used(
        &mut self,
        values: &[Value],
        uses: Option<&Uses>,
    ) -> Result<Vec<Value>> {
        let (mut scopes, copies, heap) = self.copying(uses);
        let copied = values
            .iter()
            .map(|value| heap.deep_copy_with(*value, copies, &mut scopes))
            .collect();
        scopes.finish(heap, copies)?;
        heap.copy_group(true);
        copied
    }
    /// What copies are made with, for a new group of them.
    fn copying<'a>(
        &'a mut self,
        uses: Option<&'a Uses>,
    ) -> (ScopeCopies<'a>, &'a mut CloneMap, &'a mut Heap) {
        self.clone_map.clear();
        self.code_copies.clear();
        self.heap.copy_group(false);
        let scopes = ScopeCopies {
            uses,
            rest: vec![],
            read: vec![],
            scopes: &mut self.scopes,
            free: &mut self.free_scopes,
            codes: &mut self.codes,
            free_codes: &mut self.free_codes,
            code_revision: &mut self.code_revision,
            code_copies: &mut self.code_copies,
            last_code: (u32::MAX, 0),
            last_scope: (u32::MAX, 0),
        };
        (scopes, &mut self.clone_map, &mut self.heap)
    }
    /// Drops what an estate that nobody has taken over yet keeps alive apart
    /// from its functions.
    pub(super) fn vacate(&mut self, estate: &Estate) {
        self.heap
            .empty_store(self.scopes[estate.scope as usize].fields);
    }
    /// `copy_used` for a function to spawn and its arguments. Takes over the
    /// estate of a drone that was spawned alike, if there is one, and returns
    /// the new drone's.
    pub(super) fn copy_spawned(
        &mut self,
        values: &[Value],
        uses: &Uses,
        estates: &mut Vec<Estate>,
    ) -> Result<(Vec<Value>, Option<Estate>)> {
        let Some(Object::Function(function)) = self.heap.get(values[0]) else {
            return Err(ValueError::new("error_wrong_args"));
        };
        let Implementation::Script { node: entry, .. } = function.implementation else {
            return Err(ValueError::new("error_wrong_args"));
        };
        let source = function.lexical_scope.unwrap_or(u32::MAX);
        let fields = match self.scopes.get(source as usize) {
            Some(scope) if scope.parent.is_none() => scope.fields,
            _ => NO_STORE,
        };
        if fields == NO_STORE {
            return Ok((self.copy_used(values, Some(uses))?, None));
        }
        self.heap.arrange(fields, &uses.order);
        let names = self.heap.store(fields).len();
        let mut estate = None;
        let alike = |estate: &Estate| (estate.entry, estate.source) == (entry, source);
        while estate.is_none()
            && let Some(index) = estates.iter().position(alike)
        {
            // One with fewer names is of no use: they only get more.
            estate = Some(estates.swap_remove(index)).filter(|estate| estate.names == names);
        }
        let (mut scopes, copies, heap) = self.copying(Some(uses));
        if let Some(estate) = &estate {
            let target = scopes.scopes[estate.scope as usize].fields;
            copies.scopes.insert(source, estate.scope);
            scopes.last_scope = (source, estate.scope);
            heap.outline(fields, target)?;
            heap.settle_functions(fields, target, &estate.functions, copies);
        }
        let mut copied = Vec::with_capacity(values.len());
        for value in values {
            copied.push(heap.deep_copy_with(*value, copies, &mut scopes)?);
        }
        if let Some(estate) = estate {
            let target = scopes.scopes[estate.scope as usize].fields;
            let functions = estate.functions.iter().map(|(position, ..)| *position);
            for position in functions.chain(estate.others.iter().copied()) {
                heap.copy_field(fields, target, position as usize, copies, &mut scopes)?;
            }
            scopes.finish(heap, copies)?;
            heap.copy_group(true);
            return Ok((copied, Some(estate)));
        }
        scopes.finish(heap, copies)?;
        heap.copy_group(true);
        // Nothing but this one scope may have been copied.
        let Some(&scope) = copies.scopes.get(&source) else {
            return Ok((copied, None));
        };
        if copies.scopes.len() != 1 || !copies.stores.is_empty() || !copies.modules.is_empty() {
            return Ok((copied, None));
        }
        let mut read = std::mem::take(&mut scopes.read);
        read.sort_unstable();
        read.dedup();
        let target = scopes.scopes[scope as usize].fields;
        let (functions, others) = heap.functions_among(fields, target, scope, &read);
        let estate = Estate {
            entry,
            source,
            names,
            spawner: self.heap.space,
            scope,
            functions,
            others,
        };
        Ok((copied, Some(estate)))
    }
    pub fn collect<'a>(
        &mut self,
        threads: impl IntoIterator<Item = &'a Thread>,
        extra: &[Value],
    ) -> Result<Collection> {
        let mut values = extra.to_vec();
        for code in &self.codes {
            if code.live {
                values.extend(
                    code.literals
                        .iter()
                        .copied()
                        .filter(|value| *value != Value::Null),
                );
            }
        }
        let mut roots = vec![];
        let mut codes: Vec<_> = self.loaded.values().copied().collect();
        for thread in threads {
            thread.roots(&mut values, &mut roots, &mut codes);
        }
        self.collect_roots(values, roots, vec![], codes)
    }
    /// Frees everything the roots do not reach.
    pub(super) fn collect_roots(
        &mut self,
        mut values: Vec<Value>,
        roots: Vec<u32>,
        mut stores: Vec<StoreId>,
        codes: Vec<u32>,
    ) -> Result<Collection> {
        values.extend(self.builtins.iter().copied());
        let mut graph = ScopeGraph {
            scopes: &self.scopes,
            codes: &self.codes,
            marked_codes: vec![false; self.codes.len()],
            marked_scopes: vec![0; self.scopes.len()],
            marked_value_scopes: vec![false; self.scopes.len()],
        };
        for scope in roots {
            graph.push_scope_stores(scope, &mut stores)?;
            graph.push_scope_values(scope, &mut values)?;
        }
        for code in codes {
            graph.push_code_values(code, &mut values)?;
        }
        let mut store_marks = Vec::new();
        let result =
            self.heap
                .collect_with_marks(&values, &stores, &mut graph, &mut store_marks)?;
        let marked_codes = graph.marked_codes;
        let marked_scopes = graph.marked_scopes;
        for (index, scope) in self.scopes.iter_mut().enumerate() {
            if !scope.live {
                continue;
            }
            let dead = if scope.fields == NO_STORE {
                marked_scopes[index] == 0
            } else {
                !store_marks[scope.fields.0 as usize]
            };
            if dead {
                scope.live = false;
                self.free_scopes.push(index as u32);
            }
        }
        for (index, code) in self.codes.iter_mut().enumerate() {
            if code.live && !marked_codes[index] {
                code.live = false;
                code.cache.clear();
                code.literals.clear();
                self.free_codes.push(index as u32);
            }
        }
        Ok(result)
    }
    pub fn live_scopes(&self) -> usize {
        self.scopes.len() - self.free_scopes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_vm::FixtureHost;
    fn execute(source: &str) -> (Vm, Thread) {
        let mut vm = Vm::new(
            BTreeMap::from([("entry".into(), source.encode_utf16().collect())]),
            Environment::default(),
        );
        let mut thread = vm.start("entry", MonoRandom::new(13), 0., 0).unwrap();
        for _ in 0..100000 {
            let target = thread.op_count + 199.;
            vm.step(&mut thread, target, &mut FixtureHost).unwrap();
            if vm.heap.allocations_since_collection() > 256 {
                vm.collect([&thread], &[]).unwrap();
            }
            if thread.request.is_some() {
                return (vm, thread);
            }
        }
        panic!("test did not finish");
    }
    #[test]
    fn lexical_scope_arena_stays_bounded_across_repeated_calls() {
        let (mut vm, thread) = execute(
            "def outer(n):\n    def inner():\n        return n\n    return inner\nfor i in range(10000):\n    f=outer(i)\n    x=f()\n",
        );
        vm.collect([&thread], &[]).unwrap();
        let fields = vm.scopes[thread.active.globals as usize].fields;
        assert_eq!(
            vm.heap.store_get(fields, "x").unwrap().0,
            Value::Number(9999.)
        );
        assert!(vm.live_scopes() < 16, "{} live scopes", vm.live_scopes());
        assert!(
            vm.scopes.len() < 256,
            "{} scope arena slots",
            vm.scopes.len()
        );
    }
    #[test]
    fn copied_closure_and_arguments_share_one_copy_map_and_release_code() {
        let (mut vm, thread) = execute("g=[[]]\ndef f():\n    return g\n");
        let fields = vm.scopes[thread.active.globals as usize].fields;
        let function = vm.heap.store_get(fields, "f").unwrap().0;
        let original = vm.heap.store_get(fields, "g").unwrap().0;
        let copied = vm.copy_values(&[function, original]).unwrap();
        let Some(Object::Function(function)) = vm.heap.get(copied[0]) else {
            panic!()
        };
        let cloned_fields = vm.scopes[function.lexical_scope.unwrap() as usize].fields;
        assert_eq!(vm.heap.store_get(cloned_fields, "g").unwrap().0, copied[1]);
        assert_ne!(original, copied[1]);
        vm.collect([&thread], &copied).unwrap();
        let Some(Object::Function(function)) = vm.heap.get(copied[0]) else {
            panic!()
        };
        assert!(matches!(
            function.implementation,
            Implementation::Script { module: 1, .. }
        ));
        for _ in 0..1000 {
            let _ = vm.copy_values(&[function_value(&vm, fields)]).unwrap();
            vm.collect([&thread], &[]).unwrap();
        }
        assert!(vm.codes.len() < 8, "{} code instances", vm.codes.len());
    }
    #[test]
    fn recycled_code_scope_object_and_store_handles_never_alias() {
        let (mut vm, thread) = execute("g=[1]\ndef f():\n    return g\n");
        let fields = vm.scopes[thread.active.globals as usize].fields;
        let function = function_value(&vm, fields);
        let mut code_handles = HashSet::new();
        let mut scope_handles = HashSet::new();
        let mut object_handles = HashSet::new();
        let mut store_handles = HashSet::new();
        for _ in 0..1000 {
            let revision = vm.code_revision();
            let copy = vm.copy_values(&[function]).unwrap()[0];
            assert!(vm.code_revision() > revision);
            let Object::Function(f) = vm.heap.get(copy).unwrap() else {
                panic!()
            };
            let Implementation::Script { module, .. } = f.implementation else {
                panic!()
            };
            let scope = f.lexical_scope.unwrap();
            let store = vm.scopes[scope as usize].fields;
            assert!(code_handles.insert(vm.code_identity_v1(module).unwrap()));
            assert!(scope_handles.insert(vm.scope_identity_v1(scope).unwrap()));
            assert!(
                object_handles.insert(vm.heap.object_identity_v1(copy.object().unwrap()).unwrap())
            );
            assert!(store_handles.insert(vm.heap.store_identity_v1(store).unwrap()));
            vm.collect([&thread], &[]).unwrap();
            assert!(vm.code_identity_v1(module).is_err());
        }
        assert!(vm.codes.len() < 4);
    }
    fn function_value(vm: &Vm, fields: StoreId) -> Value {
        vm.heap.store_get(fields, "f").unwrap().0
    }
}
