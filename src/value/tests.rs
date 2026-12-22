use super::*;

struct ScopeMap {
    stores: HashMap<u32, StoreId>,
}
impl ScopeRoots for ScopeMap {
    fn scope_stores(&mut self, scope: u32) -> Result<Vec<StoreId>> {
        Ok(vec![
            *self
                .stores
                .get(&scope)
                .ok_or_else(|| ValueError::new("unknown_scope"))?,
        ])
    }
}
impl ScopeCloner for ScopeMap {
    fn copy_scope(&mut self, scope: u32, heap: &mut Heap, copies: &mut CloneMap) -> Result<u32> {
        if let Some(scope) = copies.scopes.get(&scope) {
            return Ok(*scope);
        }
        let source = *self
            .stores
            .get(&scope)
            .ok_or_else(|| ValueError::new("unknown_scope"))?;
        let target = scope + 100;
        copies.scopes.insert(scope, target);
        let fields = heap.copy_store_with(source, copies, self)?;
        self.stores.insert(target, fields);
        Ok(target)
    }
}

#[test]
fn collection_traces_closures_receivers_stores_and_cycles_before_reusing_slots() {
    let mut heap = Heap::new();
    let cycle = heap.list(vec![]);
    heap.append(cycle, cycle).unwrap();
    let global = heap.new_store();
    heap.store_set(global, "cycle".into(), cycle, false);
    let receiver = heap.string("retained receiver");
    let function = heap.function(Function {
        name: "f".into(),
        implementation: Implementation::Script { module: 0, node: 1 },
        lexical_scope: Some(5),
        method_object: Some(receiver),
        is_free: false,
    });
    let dead = heap.list(vec![]);
    heap.append(dead, dead).unwrap();
    let dead_store = heap.new_store();
    heap.store_set(dead_store, "unreachable".into(), dead, false);
    let mut scopes = ScopeMap {
        stores: HashMap::from([(5, global)]),
    };
    let collection = heap.collect_with(&[function], &[], &mut scopes).unwrap();
    assert_eq!(collection.objects_freed, 1);
    assert!(collection.stores_freed.contains(&dead_store));
    assert!(heap.get(cycle).is_some());
    assert!(heap.get(receiver).is_some());
    assert!(heap.get(function).is_some());
    assert!(!heap.is_live_value(dead));
    let replacement = heap.string("reused");
    assert_eq!(replacement, dead);
    assert_eq!(heap.store_get(global, "cycle"), Some((cycle, false)));
}

#[test]
fn missing_scope_root_hook_never_sweeps_partially_marked_heap() {
    let mut heap = Heap::new();
    let dead = heap.string("not a root");
    let function = heap.function(Function {
        name: "f".into(),
        implementation: Implementation::Script { module: 0, node: 0 },
        lexical_scope: Some(1),
        method_object: None,
        is_free: false,
    });
    assert_eq!(
        heap.collect(&[function], &[]).unwrap_err().key,
        "unsupported_scope_roots"
    );
    assert!(heap.get(dead).is_some());
    assert!(heap.get(function).is_some());
}

#[test]
fn closure_copy_registers_targets_before_following_recursive_scope_graph() {
    let mut heap = Heap::new();
    let store = heap.new_store();
    let shared = heap.list(vec![Value::Number(7.0)]);
    let function = heap.function(Function {
        name: "recur".into(),
        implementation: Implementation::Script { module: 0, node: 2 },
        lexical_scope: Some(3),
        method_object: Some(shared),
        is_free: false,
    });
    heap.store_set(store, "function".into(), function, true);
    heap.store_set(store, "list".into(), shared, false);
    let mut scopes = ScopeMap {
        stores: HashMap::from([(3, store)]),
    };
    let mut copies = CloneMap::default();
    let cloned = heap
        .deep_copy_with(function, &mut copies, &mut scopes)
        .unwrap();
    let Object::Function(copied) = heap.get(cloned).unwrap() else {
        panic!()
    };
    let copied = copied.clone();
    let copied_store = scopes.stores[&copied.lexical_scope.unwrap()];
    assert_ne!(cloned, function);
    assert_ne!(copied_store, store);
    assert_eq!(
        heap.store_get(copied_store, "function"),
        Some((cloned, true))
    );
    let cloned_list = heap.store_get(copied_store, "list").unwrap().0;
    assert_eq!(copied.method_object, Some(cloned_list));
    assert_ne!(cloned_list, shared);
    heap.append(shared, Value::Number(9.0)).unwrap();
    assert_eq!(heap.count(cloned_list).unwrap(), 1);
}

#[test]
fn failed_clone_retains_original_partial_copy_map_shape() {
    let mut heap = Heap::new();
    let source = heap.list(vec![Value::Number(1.0), Value::Null]);
    let mut copies = CloneMap::default();
    assert_eq!(
        heap.deep_copy(source, &mut copies).unwrap_err().key,
        "NullReferenceException"
    );
    let partial = heap.deep_copy(source, &mut copies).unwrap();
    assert_eq!(heap.graph_shape(partial).unwrap(), "L0[N3FF0000000000000]");
}

#[test]
fn two_module_wrappers_sharing_one_store_clone_to_one_wrapper() {
    let mut heap = Heap::new();
    let store = heap.new_store();
    let first = heap.module(Module {
        name: "a".into(),
        fields: store,
        fully_initialized: true,
    });
    let second = heap.module(Module {
        name: "b".into(),
        fields: store,
        fully_initialized: false,
    });
    let mut copies = CloneMap::default();
    let a = heap.deep_copy(first, &mut copies).unwrap();
    let b = heap.deep_copy(second, &mut copies).unwrap();
    assert_eq!(a, b);
    assert!(
        matches!(heap.get(a),Some(Object::Module(module))if module.fully_initialized&&module.name=="a")
    );
}

#[test]
fn iterator_source_is_sufficient_to_root_the_container() {
    let mut heap = Heap::new();
    let list = heap.list(vec![Value::Number(1.0)]);
    let mut iterator = heap.iterator(list).unwrap();
    heap.collect(&[iterator.source()], &[]).unwrap();
    assert_eq!(heap.next(&mut iterator).unwrap(), Some(Value::Number(1.0)));
}
#[test]
fn ground_name_hash_and_managed_identity_tuple_hash_are_distinct() {
    // Original Core/Utils/Unity probe: 32 distinct GroundSO wrappers sharing one
    // objectName collapse as direct keys, but remain 32 tuple and nested keys.
    let mut heap = Heap::new();
    let first = heap.ground(7, 0, "mushroom");
    let first_tuple = heap.tuple(vec![first]);
    let first_nested = heap.tuple(vec![first_tuple]);
    let direct = heap.dict();
    let tuples = heap.dict();
    let nested = heap.dict();
    let direct_set = heap.set();
    let tuple_set = heap.set();
    heap.dict_insert(direct, first, Value::Number(1.)).unwrap();
    heap.dict_insert(tuples, first_tuple, Value::Number(1.))
        .unwrap();
    heap.dict_insert(nested, first_nested, Value::Number(1.))
        .unwrap();
    for variant in 0..32 {
        let ground = heap.ground(7, variant, "mushroom");
        let tuple = heap.tuple(vec![ground]);
        let outer = heap.tuple(vec![tuple]);
        let mut steps = 0;
        assert!(heap.py_equals(first, ground, &mut steps).unwrap());
        assert_eq!(heap.hash(first).unwrap(), heap.hash(ground).unwrap());
        assert!(heap.dict_get(direct, ground).unwrap().is_some());
        assert_eq!(
            heap.dict_get(tuples, tuple).unwrap().is_some(),
            variant == 0
        );
        assert_eq!(
            heap.dict_get(nested, outer).unwrap().is_some(),
            variant == 0
        );
        heap.set_insert(direct_set, ground).unwrap();
        heap.set_insert(tuple_set, tuple).unwrap();
        let copied = heap.deep_copy(ground, &mut CloneMap::default()).unwrap();
        assert_eq!(copied, ground);
        let repeat = heap.tuple(vec![copied]);
        assert_eq!(heap.hash(tuple).unwrap(), heap.hash(repeat).unwrap());
    }
    assert_eq!(heap.count(direct_set).unwrap(), 1);
    assert_eq!(heap.count(tuple_set).unwrap(), 32);
    assert_eq!(std::mem::size_of::<Value>(), 8);
}

/// What copying a table did before it was built in one pass: a new table,
/// then one `dict_insert` or `set_insert` per live entry in slot order. The
/// keys and values used with it copy as themselves (Null fails), so the two
/// tables can be compared directly.
fn reinserted(heap: &mut Heap, source: Value) -> (String, Option<&'static str>) {
    let state = heap.table_snapshot_v1(source).unwrap();
    let target = if state.is_set {
        heap.set()
    } else {
        heap.dict()
    };
    let mut failure = None;
    for entry in state.entries.into_iter().flatten() {
        let null = matches!(entry.key, Value::Null)
            || (!state.is_set && matches!(entry.value, Value::Null));
        let result = if null {
            Err(ValueError::new("NullReferenceException"))
        } else if state.is_set {
            heap.set_insert(target, entry.key).map(drop)
        } else {
            heap.dict_insert(target, entry.key, entry.value)
        };
        if let Err(error) = result {
            failure = Some(error.key);
            break;
        }
    }
    (
        format!("{:?}", heap.table_snapshot_v1(target).unwrap()),
        failure,
    )
}
fn copied(heap: &mut Heap, source: Value) -> (String, Option<&'static str>) {
    let mut copies = CloneMap::default();
    let failure = heap
        .deep_copy(source, &mut copies)
        .err()
        .map(|error| error.key);
    let target = Value::Object(copies.objects.get(source.object().unwrap()).unwrap());
    (
        format!("{:?}", heap.table_snapshot_v1(target).unwrap()),
        failure,
    )
}

#[test]
fn table_copies_match_reinserting_every_entry() {
    let mut heap = Heap::new();
    // Same hash as 1.0 but a different number, and NaN, which never equals
    // itself: both make inserts compare keys whose hashes are equal.
    let near_one = Value::Number(f64::from_bits(0x3FF0_0000));
    let text = heap.string("shared");
    let mut checked = 0;
    for set in [false, true] {
        for size in 0..90 {
            for removals in [false, true] {
                let table = if set { heap.set() } else { heap.dict() };
                let mut keys = vec![];
                for i in 0..size {
                    let key = match i % 11 {
                        3 => Value::Number(f64::NAN),
                        5 => Value::Number(1.0),
                        7 => near_one,
                        9 => text,
                        _ => Value::Number(i as f64 * 0.5),
                    };
                    keys.push(key);
                    if set {
                        heap.set_insert(table, key).unwrap();
                    } else {
                        heap.dict_insert(table, key, Value::Number(i as f64))
                            .unwrap();
                    }
                }
                if removals {
                    // Holes, then reused slots: slot order is no longer the
                    // order the keys went in, and a set can empty and clear.
                    for key in keys.iter().step_by(3) {
                        heap.table_remove(table, *key).unwrap();
                    }
                    for i in 0..size / 4 {
                        let key = Value::Number(1000.0 + i as f64);
                        if set {
                            heap.set_insert(table, key).unwrap();
                        } else {
                            heap.dict_insert(table, key, Value::None).unwrap();
                        }
                    }
                }
                assert_eq!(copied(&mut heap, table), reinserted(&mut heap, table));
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 360);
}

#[test]
fn table_copy_that_fails_partway_keeps_the_entries_before_it() {
    let mut heap = Heap::new();
    for size in [1, 2, 3, 4, 8, 17, 40] {
        for failing in 0..size {
            let dict = heap.dict();
            for i in 0..size {
                let value = if i == failing {
                    Value::Null
                } else {
                    Value::Number(i as f64)
                };
                heap.dict_insert(dict, Value::Number(i as f64), value)
                    .unwrap();
            }
            let copy = copied(&mut heap, dict);
            assert_eq!(copy.1, Some("NullReferenceException"));
            assert_eq!(copy, reinserted(&mut heap, dict));
        }
    }
}

#[test]
fn table_copy_merges_keys_a_snapshot_held_twice() {
    // A snapshot can hold equal keys in two slots. Reinserting merges them:
    // a dict keeps the later value, a set the first key, in fewer buckets.
    let mut heap = Heap::new();
    for set in [false, true] {
        let table = if set { heap.set() } else { heap.dict() };
        let hash = number_hash(1.0) & i32::MAX;
        let mut buckets = vec![None; 7];
        buckets[hash as usize % 7] = Some(3);
        let entry = |key: f64, value: f64, next| {
            Some(TableEntryV1 {
                key: Value::Number(key),
                value: if set {
                    Value::None
                } else {
                    Value::Number(value)
                },
                hash: number_hash(key) & i32::MAX,
                next,
            })
        };
        let mut entries = vec![
            entry(2.0, 0.0, None),
            entry(1.0, 1.0, None),
            entry(3.0, 0.0, None),
        ];
        entries.push(entry(1.0, 2.0, Some(1)));
        for (index, slot) in entries.iter_mut().enumerate().take(3) {
            let bucket = slot.as_ref().unwrap().hash as usize % 7;
            if index != 1 {
                slot.as_mut().unwrap().next = buckets[bucket];
                buckets[bucket] = Some(index);
            }
        }
        heap.import_table_v1(
            table,
            TableSnapshotV1 {
                format_version: 1,
                entries,
                buckets,
                free: vec![],
                count: 4,
                version: 9,
                is_set: set,
            },
        )
        .unwrap();
        let copy = copied(&mut heap, table);
        assert_eq!(copy, reinserted(&mut heap, table));
        assert!(copy.0.contains("count: 3"), "{}", copy.0);
    }
}

#[test]
fn copied_scalar_leaves_detach_on_either_write_and_trace_new_edges() {
    let mut heap = Heap::new();
    let source = heap.list(vec![Value::Number(-0.0); 7]);
    let mut copies = CloneMap::default();
    let first = heap.deep_copy(source, &mut copies).unwrap();
    assert_ne!(source, first);
    assert_eq!(first, heap.deep_copy(source, &mut copies).unwrap());
    copies.clear();
    let second = heap.deep_copy(first, &mut copies).unwrap();
    assert_ne!(first, second);
    assert!(std::ptr::eq(
        heap.get(source).unwrap(),
        heap.get(second).unwrap()
    ));
    heap.append(source, Value::Bool(true)).unwrap();
    let nested = heap.list(vec![Value::Number(42.0)]);
    heap.append(first, nested).unwrap();
    assert_eq!(heap.count(second).unwrap(), 7);
    heap.collect(&[first, second], &[]).unwrap();
    assert!(heap.get(nested).is_some());
    assert!(!heap.is_live_value(source));
    // The last owner may reuse the buffer, but must become traceable too.
    heap.append(second, nested).unwrap();
    heap.collect(&[second], &[]).unwrap();
    assert!(heap.get(nested).is_some());
    assert!(!heap.is_live_value(first));
}

#[test]
fn tuple_with_a_nested_list_still_copies_the_list_and_preserves_aliases() {
    let mut heap = Heap::new();
    let list = heap.list(vec![Value::Number(1.)]);
    let pair = heap.tuple(vec![list, list]);
    let copy = heap.deep_copy(pair, &mut CloneMap::default()).unwrap();
    let Some(Object::Tuple(elements)) = heap.get(copy) else {
        panic!()
    };
    assert_eq!(elements[0], elements[1]);
    let child = elements[0];
    assert_ne!(child, list);
    heap.append(child, Value::None).unwrap();
    assert_eq!(heap.count(list).unwrap(), 1);
}

#[test]
fn what_is_kept_of_a_tuple_is_what_its_elements_say() {
    let mut heap = Heap::new();
    let text = heap.string("text");
    let mut keys = vec![
        Value::Number(0.0),
        Value::Number(-0.0),
        Value::Number(f64::NAN),
        Value::Number(7.5),
        Value::Bool(true),
        Value::Number(1.0),
        Value::None,
        Value::Direction(2),
        text,
        heap.tuple(vec![]),
    ];
    let mut random = 1_usize;
    for count in 0..60 {
        let elements = (0..count % 8)
            .map(|_| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                keys[(random >> 8) % keys.len()]
            })
            .collect::<Vec<_>>();
        keys.push(heap.tuple(elements.clone()));
        keys.push(heap.tuple(elements));
    }
    // The second time, everything is known.
    for _ in 0..2 {
        for left in &keys {
            let measured = (heap.hash(*left).unwrap(), heap.size(*left).unwrap());
            assert_eq!(heap.measured(*left), Some(measured));
            for right in &keys {
                let equal = heap.py_equals(*left, *right, &mut -1).unwrap();
                let known = heap.usual_equals(*left, *right);
                assert!(known.is_none_or(|known| known == equal));
            }
        }
    }
}
