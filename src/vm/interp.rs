//! Executes compiled units for one scheduler step. Charges and yields happen
//! at the same points as the original coroutine, so a step may stop after any
//! yielding instruction and later resume at the saved program counter.
use super::compile::{Condition, Construct, NO_MEMBER, Op, Operator};
use super::*;
use crate::script::number_compare;

impl Vm {
    pub(super) fn run(
        &mut self,
        thread: &mut Thread,
        target: f64,
        host: &mut impl Host,
    ) -> Result<()> {
        let frame = thread.frames.last().unwrap();
        let mut unit = frame.unit.clone();
        let mut module = frame.module;
        let mut pc = frame.pc as usize;
        let mut yields = 0_u32;
        let current_game_rules = self.current_game_rules;
        macro_rules! save {
            () => {
                thread.frames.last_mut().unwrap().pc = pc as u32
            };
        }
        macro_rules! check {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) => {
                        save!();
                        return Err(error);
                    }
                }
            };
        }
        macro_rules! fail {
            ($key:expr) => {{
                save!();
                return Err(ValueError::new($key));
            }};
        }
        macro_rules! fail_at {
            ($key:expr, $node:expr) => {{
                let source = &self.codes[module as usize].program.nodes[$node as usize];
                save!();
                return Err(ValueError {
                    key: $key,
                    start: source.start,
                    end: source.end,
                });
            }};
        }
        macro_rules! suspend_if {
            () => {
                yields += 1;
                if thread.op_count > target
                    || thread.request.is_some()
                    || yields >= 1000
                    || (self.observe_nodes
                        && (thread.observer_stop_at_yield || thread.native_debug_yield != 0))
                {
                    if self.observe_nodes {
                        thread.observer_paused = std::mem::take(&mut thread.observer_stop_at_yield);
                    }
                    save!();
                    return Ok(());
                }
            };
        }
        macro_rules! charge {
            ($ops:expr) => {
                thread.op_count += $ops;
                if thread.op_count >= target
                    || thread.request.is_some()
                    || (self.observe_nodes
                        && (thread.observer_stop_at_yield || thread.native_debug_yield != 0))
                {
                    suspend_if!();
                }
            };
        }
        macro_rules! location {
            ($node:expr) => {
                Location {
                    module,
                    node: Id::from($node),
                }
            };
        }
        macro_rules! blink {
            ($node:expr) => {
                if self.observe_nodes {
                    let node = $node;
                    let source = &self.codes[module as usize].program.nodes[node as usize];
                    check!(host.observe(VmEvent {
                        kind: EventKind::Blink,
                        code_identity: self.code_identity_v1(module)?,
                        drone: thread.drone_id,
                        location: location!(node),
                        depth: 0,
                        start: source.start,
                        end: source.end,
                        op_count: thread.op_count
                    }));
                }
            };
        }
        macro_rules! resume_frame {
            () => {{
                let Some(frame) = thread.frames.last() else {
                    return Ok(());
                };
                unit = frame.unit.clone();
                module = frame.module;
                pc = frame.pc as usize;
            }};
        }
        macro_rules! load {
            ($node:expr, $name:expr) => {
                thread.active.current = Some(location!($node));
                let (value, is_static) =
                    check!(self.lookup(thread, &unit, $name, location!($node)));
                thread.active.value = value;
                thread.active.is_static = is_static;
            };
        }
        macro_rules! literal {
            ($node:expr, $value:expr) => {
                thread.active.current = Some(location!($node));
                thread.active.value = $value;
                thread.active.is_static = false;
            };
        }
        macro_rules! seq_push {
            () => {
                let sequence = *thread.stack.last().unwrap();
                let Some(values) = self.heap.sequence_mut(sequence) else {
                    unreachable!()
                };
                values.push(thread.active.value);
            };
        }
        macro_rules! seq_begin {
            ($slot:expr, $capacity:expr) => {
                let value = if let Some(value) = self.codes[module as usize].take_slot($slot) {
                    let Some(values) = self.heap.sequence_mut(value) else {
                        unreachable!()
                    };
                    values.clear();
                    value
                } else {
                    self.heap
                        .alloc(Object::Sequence(Vec::with_capacity($capacity as usize)))
                };
                thread.stack.push(value);
            };
        }
        macro_rules! seq_end {
            ($slot:expr) => {
                let value = thread.stack.pop().unwrap();
                thread.active.value = value;
                self.codes[module as usize].fill_slot($slot, value);
            };
        }
        macro_rules! call_target {
            ($node:expr) => {
                let function = thread.active.value;
                if !matches!(self.heap.get(function), Some(Object::Function(_))) {
                    thread.active.current = Some(location!($node));
                    check!(host.localize_error(thread.drone_id, "error_not_a_function"));
                    fail!("error_not_a_function");
                }
                thread.stack.push(function);
                thread.stack.push(Value::Bool(thread.active.is_static));
            };
        }
        macro_rules! builtin_call {
            ($node:expr, $index:expr, $buffer:expr, $dynamic_free:expr) => {{
                let index = $index;
                if self.observe_nodes || self.proven_builtins & (1 << index) == 0 {
                    thread
                        .dependencies
                        .push((ast::BUILTINS[index as usize], location!($node)));
                }
                let ops = check!(self.builtin(thread, index, $buffer, host));
                charge!(if $dynamic_free { ops.max(1.0) } else { ops });
            }};
        }
        macro_rules! call_arguments {
            ($node:expr) => {
                let Some(Is::Bool(is_static)) = thread.stack.pop().map(Value::kind) else {
                    unreachable!()
                };
                let value = thread.stack.pop().unwrap();
                let Some(Object::Function(function)) = self.heap.get(value) else {
                    unreachable!()
                };
                let implementation = function.implementation.clone();
                let receiver = function.method_object;
                let dynamic_free = current_game_rules && !is_static && function.is_free;
                let arguments = thread.active.value;
                if let Some(receiver) = receiver {
                    let Some(values) = self.heap.sequence_mut(arguments) else {
                        fail!("InvalidCastException");
                    };
                    values.insert(0, receiver);
                }
                thread.active.current = Some(location!($node));
                if self.observe_nodes {
                    let Some(Object::Sequence(values)) = self.heap.get(arguments) else {
                        unreachable!()
                    };
                    if values
                        .iter()
                        .any(|v| matches!(self.heap.get(*v), Some(Object::Function(_))))
                    {
                        check!(host.achievement("HIGHER_ORDER_PROGRAMMING"));
                    }
                }
                match implementation {
                    Implementation::Script { .. } => {
                        thread.stack.push(value);
                        thread.stack.push(arguments);
                        charge!(if is_static { 0.0 } else { 1.0 });
                    }
                    Implementation::Builtin { index } => {
                        pc += 1;
                        let Some(Object::Sequence(values)) = self.heap.get(arguments) else {
                            fail!("InvalidCastException");
                        };
                        let mut buffer = std::mem::take(&mut thread.spare);
                        buffer.extend_from_slice(values);
                        builtin_call!($node, index, buffer, dynamic_free);
                    }
                }
            };
        }
        macro_rules! binary {
            ($node:expr, $op:expr, $left:expr) => {{
                let node = $node;
                let op = $op;
                thread.active.current = Some(location!(node));
                let left = $left;
                let right = thread.active.value;
                // Plain numbers: the original arithmetic at one step.
                let fast = if let (Is::Number(a), Is::Number(b)) = (left.kind(), right.kind()) {
                    match op {
                        Operator::Add => Some(a + b),
                        Operator::Sub => Some(a - b),
                        Operator::Mul => Some(a * b),
                        Operator::Div if b != 0.0 => Some(a / b),
                        Operator::Floor if b != 0.0 => Some(crate::script::floor_division(a, b)),
                        Operator::Mod if b != 0.0 => Some(crate::script::modulo(a, b)),
                        _ => None,
                    }
                } else {
                    None
                };
                // One-key subscripts that succeed: read in place, without
                // copying the index sequence.
                let subscript = if fast.is_none() && op == Operator::Index {
                    match self.heap.get(right) {
                        Some(Object::Sequence(indices)) if indices.len() == 1 => {
                            self.heap.subscript(left, indices[0])
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(value) = fast {
                    thread.active.value = Value::Number(value);
                    charge!(1.0);
                } else if let Some((value, steps)) = subscript {
                    thread.active.value = value;
                    charge!(f64::from(steps));
                } else {
                    let result = check!(self.binary_value(left, right, op, host));
                    thread.active.value = result.value;
                    charge!(f64::from(result.steps));
                }
            }};
        }
        macro_rules! store {
            ($node:expr, $name:expr, $op:expr, $rhs:expr) => {{
                let node = $node;
                let name = $name;
                let op = $op;
                let rhs = $rhs;
                let result = if op == compile::AssignOp::Set {
                    value::Costed {
                        value: rhs,
                        steps: 0,
                    }
                } else {
                    let before = check!(self.lookup(thread, &unit, name, location!(node))).0;
                    check!(self.assigned_value(Some(before), rhs, op.text()))
                };
                self.assign_name(thread, &unit, name, result.value, false);
                blink!(node);
                charge!(f64::from(result.steps));
            }};
        }
        let all_proven = !self.observe_nodes
            && (self.allow_locked_features || (self.proven_features & 0x7FE) == 0x7FE);
        loop {
            // Node entries never yield. Consume the entire prefix before dispatch.
            while let Op::Enter { node, dependency } = unit.ops[pc] {
                if all_proven {
                    thread.active.current = Some(location!(node));
                } else {
                    self.enter(thread, module, node, dependency);
                }
                pc += 1;
            }
            let at = pc;
            pc += 1;
            match unit.ops[at] {
                Op::Achievement { key } => {
                    check!(host.achievement(key));
                }
                Op::Blink { node } => {
                    let source = &self.codes[module as usize].program.nodes[node as usize];
                    check!(host.observe(VmEvent {
                        kind: EventKind::Blink,
                        code_identity: self.code_identity_v1(module)?,
                        drone: thread.drone_id,
                        location: location!(node),
                        depth: 0,
                        start: source.start,
                        end: source.end,
                        op_count: thread.op_count
                    }));
                }
                Op::Observe { node, depth } => {
                    let source = &self.codes[module as usize].program.nodes[node as usize];
                    let event = VmEvent {
                        kind: EventKind::NodeEntry,
                        drone: thread.drone_id,
                        location: location!(node),
                        code_identity: self.code_identity_v1(module)?,
                        depth,
                        start: source.start,
                        end: source.end,
                        op_count: thread.op_count,
                    };
                    match check!(host.observe(event)) {
                        ObserverControl::Pause => {
                            thread.observer_paused = true;
                            pc -= 1;
                            save!();
                            return Ok(());
                        }
                        ObserverControl::PauseAfterYield => thread.observer_stop_at_yield = true,
                        ObserverControl::NativeStepAfterYield => thread.native_debug_yield = 1,
                        ObserverControl::NativeBreakpointAfterYield => {
                            thread.native_debug_yield = 2
                        }
                        ObserverControl::Continue => {}
                    }
                }
                Op::Enter { .. } => unreachable!(),
                Op::DepthError => {
                    if self.observe_nodes {
                        check!(host.achievement("STACK_OVERFLOW"));
                    }
                    fail!("error_max_stack_size_reached");
                }
                Op::Fail { key } => fail!(key),
                Op::Literal { node, value } => {
                    literal!(node, value);
                }
                Op::LiteralPush { node, value } => {
                    literal!(node, value);
                    thread.stack.push(value);
                    pc += 1;
                }
                Op::LiteralSeqPush { node, value } => {
                    literal!(node, value);
                    seq_push!();
                    pc += 1;
                }
                Op::LazyLiteral { node } => {
                    thread.active.current = Some(location!(node));
                    thread.active.value = check!(self.literal(module, node, host));
                    thread.active.is_static = false;
                }
                Op::Load { node, name } => {
                    load!(node, name);
                }
                Op::LoadPush { node, name } => {
                    load!(node, name);
                    thread.stack.push(thread.active.value);
                    pc += 1;
                }
                Op::LoadSeqPush { node, name } => {
                    load!(node, name);
                    seq_push!();
                    pc += 1;
                }
                Op::Push => thread.stack.push(thread.active.value),
                Op::SetNone => thread.active.value = Value::None,
                Op::NoneSeqPush => {
                    thread.active.value = Value::None;
                    seq_push!();
                    pc += 1;
                }
                Op::SeqBegin { slot, capacity } => {
                    seq_begin!(slot, capacity);
                }
                Op::SeqPush => {
                    seq_push!();
                }
                Op::SeqEnd { slot } => {
                    seq_end!(slot);
                }
                Op::CallBegin {
                    node,
                    slot,
                    capacity,
                } => {
                    call_target!(node);
                    seq_begin!(slot, capacity);
                    pc += 1;
                }
                Op::EndCall { slot, node } => {
                    seq_end!(slot);
                    pc += 1;
                    call_arguments!(node);
                }
                Op::ShortCall(index) => {
                    use compile::CallArgument;
                    let call = unit.short_calls[index as usize];
                    // A cached argument sequence remains in its slot when no argument
                    // can yield, fail, or reenter. Keep its contents and the exact PC
                    // seen by builtin errors and suspended world requests.
                    if let Some(Object::Function(Function {
                        implementation: Implementation::Builtin { index },
                        method_object: None,
                        is_free,
                        ..
                    })) = self.heap.get(thread.active.value)
                        && let Some(&sequence) =
                            self.codes[module as usize].cache.get(call.slot as usize)
                        && sequence != Value::Null
                    {
                        let index = *index;
                        let dynamic_free =
                            current_game_rules && !thread.active.is_static && *is_free;
                        let argument = match call.argument {
                            CallArgument::Empty => Some((None, thread.active.is_static)),
                            CallArgument::Literal(_, value) => Some((Some(value), false)),
                            CallArgument::Load(node, name) => self
                                .lookup(thread, &unit, name, location!(node))
                                .ok()
                                .map(|(value, stable)| (Some(value), stable)),
                            CallArgument::Lazy(node) => {
                                let origin = self.codes[module as usize].origin as usize;
                                let code = &self.codes[origin];
                                let slot = code.compiled.literal_slots[node as usize] as usize;
                                let value = code.literals[slot];
                                (value != Value::Null).then_some((Some(value), false))
                            }
                        };
                        if let Some((argument, stable)) = argument {
                            let Some(values) = self.heap.sequence_mut(sequence) else {
                                unreachable!()
                            };
                            values.clear();
                            let mut buffer = std::mem::take(&mut thread.spare);
                            if let Some(value) = argument {
                                values.push(value);
                                buffer.push(value);
                                pc += 2;
                            }
                            thread.active.current = Some(location!(call.node));
                            thread.active.value = sequence;
                            thread.active.is_static = stable;
                            pc += 4;
                            builtin_call!(call.node, index, buffer, dynamic_free);
                            continue;
                        }
                    }
                    call_target!(call.node);
                    seq_begin!(call.slot, !matches!(call.argument, CallArgument::Empty));
                    pc += 1;
                    match call.argument {
                        CallArgument::Empty => {}
                        argument => {
                            pc += 1;
                            match argument {
                                CallArgument::Literal(node, value) => {
                                    literal!(node, value);
                                }
                                CallArgument::Load(node, name) => {
                                    load!(node, name);
                                }
                                CallArgument::Lazy(node) => {
                                    thread.active.current = Some(location!(node));
                                    thread.active.value = check!(self.literal(module, node, host));
                                    thread.active.is_static = false;
                                }
                                CallArgument::Empty => unreachable!(),
                            }
                            seq_push!();
                            pc += 1;
                        }
                    }
                    seq_end!(call.slot);
                    pc += 2;
                    call_arguments!(call.node);
                }
                Op::Construct { kind, node } => {
                    let values = check!(self.sequence(thread.active.value));
                    if let Some(sharing) = self.heap.sharing_mut() {
                        sharing.set_site(
                            self.codes[module as usize].origin.wrapping_mul(0x9E37_79B1)
                                ^ node.wrapping_add(1),
                        );
                    }
                    let (value, steps) = match kind {
                        Construct::List => {
                            let count = values.len().max(1);
                            (self.heap.list(values), count)
                        }
                        Construct::Tuple => (self.heap.tuple(values), 1),
                        Construct::Dict => {
                            let dict = self.heap.dict_with_capacity(values.len() / 2);
                            for pair in values.as_chunks::<2>().0 {
                                check!(self.heap.dict_insert(dict, pair[0], pair[1]));
                            }
                            (dict, 1 + check!(self.heap.count(dict)) as usize)
                        }
                        Construct::Set => {
                            let set = self.heap.set_with_capacity(values.len());
                            for value in values {
                                check!(self.heap.set_insert(set, value));
                            }
                            (set, check!(self.heap.size(set)).max(1) as usize)
                        }
                    };
                    if let Some(sharing) = self.heap.sharing_mut() {
                        sharing.set_site(0);
                    }
                    self.heap.constructed(value);
                    thread.active.value = value;
                    thread.active.is_static = false;
                    charge!(steps as f64);
                }
                Op::Unary { node, op } => {
                    thread.active.current = Some(location!(node));
                    thread.active.value =
                        check!(self.unary_value(&unit.unary[op as usize], thread.active.value));
                }
                Op::AndOr { node, and, end } => {
                    let left = thread.active.value;
                    let truth = check!(self.heap.truth_with(left, self.error_forgot_call));
                    if truth != and {
                        blink!(node);
                        pc = end as usize;
                        charge!(1.0);
                    } else {
                        thread.stack.push(left);
                    }
                }
                Op::DotLeft { namespace } => {
                    let left = thread.active.value;
                    thread.stack.push(left);
                    if matches!(
                        self.heap.get(left),
                        Some(Object::Module(_) | Object::Bag { .. })
                    ) {
                        pc = namespace as usize;
                        if current_game_rules {
                            // Native charges before lookup. Resume at Namespace if
                            // this crosses a scheduler or debugger boundary.
                            let Op::Namespace {
                                node,
                                right,
                                member,
                            } = unit.ops[pc]
                            else {
                                unreachable!()
                            };
                            if member == NO_MEMBER {
                                fail_at!("error_invalid_const2", right);
                            }
                            blink!(node);
                            charge!(if thread.active.is_static { 0.0 } else { 1.0 });
                        } else {
                            // Older Core yields without adding this cost to OpCount.
                            suspend_if!();
                        }
                    }
                }
                Op::Namespace {
                    node,
                    right,
                    member,
                } => {
                    if !current_game_rules {
                        blink!(node);
                        if member == NO_MEMBER {
                            fail!("error_invalid_const2");
                        }
                    }
                    let left = thread.stack.pop().unwrap();
                    let (value, is_static) =
                        if let Some(Object::Module(target)) = self.heap.get(left) {
                            let fields = target.fields;
                            let hint = &unit.hints[member as usize];
                            let Some(position) = self.heap.store_position(
                                fields,
                                unit.symbols[member as usize],
                                hint.get() as usize,
                            ) else {
                                if current_game_rules {
                                    fail_at!("error_invalid_const", right);
                                }
                                fail!("error_invalid_const");
                            };
                            hint.set(position as u32);
                            let binding = self.heap.store_binding(fields, position);
                            (binding.value, binding.is_static)
                        } else {
                            match self
                                .heap
                                .namespace_lookup(left, &unit.texts[member as usize])
                            {
                                Ok(binding) => binding,
                                Err(error) if current_game_rules => fail_at!(error.key, right),
                                Err(error) => {
                                    save!();
                                    return Err(error);
                                }
                            }
                        };
                    thread.active.value = value;
                    thread.active.is_static &= is_static;
                }
                Op::Binary { node, op } => {
                    binary!(node, op, thread.stack.pop().unwrap());
                }
                Op::SimpleBinary { expression } => {
                    let expression = unit.simple_binaries[expression as usize];
                    load!(expression.left_node, expression.left);
                    let left = thread.active.value;
                    pc += 2; // Skip Push and fetch the right operand.
                    match expression.right {
                        compile::Operand::Literal(value) => {
                            literal!(expression.right_node, value);
                        }
                        compile::Operand::Load(name) => {
                            thread.active.current = Some(location!(expression.right_node));
                            match self.lookup(thread, &unit, name, location!(expression.right_node))
                            {
                                Ok((value, stable)) => {
                                    thread.active.value = value;
                                    thread.active.is_static = stable;
                                }
                                Err(error) => {
                                    // A failed right load leaves the left operand on the stack.
                                    thread.stack.push(left);
                                    save!();
                                    return Err(error);
                                }
                            }
                        }
                    }
                    pc += 1; // Fetch Binary, including its exact error-resumption pc.
                    binary!(expression.node, expression.op, left);
                }

                Op::Compare { node, start, count } => {
                    thread.active.current = Some(location!(node));
                    let base = thread.stack.len() - count as usize;
                    let mut steps = 0;
                    let mut result = true;
                    for index in 0..count as usize - 1 {
                        let (left, right) =
                            (thread.stack[base + index], thread.stack[base + index + 1]);
                        let op = unit.comparisons[start as usize + index];
                        // Plain numbers: equality and ordering each add one step.
                        let truth = match (left.kind(), right.kind()) {
                            (Is::Number(a), Is::Number(b)) if steps <= 1000 => match op {
                                Operator::Eq => Some(a == b),
                                Operator::Ne => Some(a != b),
                                Operator::Gt => Some(number_compare(a, b) > 0),
                                Operator::Lt => Some(number_compare(a, b) < 0),
                                Operator::Ge => Some(number_compare(a, b) >= 0),
                                Operator::Le => Some(number_compare(a, b) <= 0),
                                _ => None,
                            },
                            _ => None,
                        };
                        let truth = if let Some(truth) = truth {
                            steps += 1;
                            truth
                        } else {
                            check!(self.pair(left, right, op, &mut steps, host, true))
                        };
                        if !truth {
                            result = false;
                            break;
                        }
                    }
                    thread.stack.truncate(base);
                    thread.active.value = Value::Bool(result);
                    charge!(f64::from(steps));
                    // A directly following value test runs inline on the result.
                    if let Op::Test {
                        condition: Condition::Value,
                        charge,
                        then,
                        otherwise,
                    } = unit.ops[pc]
                    {
                        pc = if result { then } else { otherwise } as usize;
                        if charge {
                            charge!(1.0);
                        }
                    }
                }
                Op::AssignRhs { node } => {
                    thread.active.current = Some(location!(node));
                    thread.stack.push(thread.active.value);
                }
                Op::Store { node, name, op } => {
                    store!(node, name, op, thread.stack.pop().unwrap());
                }
                Op::AssignStore {
                    rhs_node,
                    node,
                    name,
                    op,
                } => {
                    thread.active.current = Some(location!(rhs_node));
                    pc += 1;
                    store!(node, name, op, thread.active.value);
                }

                Op::Unpack { count } => {
                    let rhs = thread.stack.pop().unwrap();
                    if !self.heap.is_sequence(rhs) {
                        fail!("error_assign_type_mismatch");
                    }
                    let actual = check!(self.heap.sequence_count(rhs));
                    if count < (actual as u32) {
                        fail!("error_too_many_values_to_unpack");
                    }
                    if count > (actual as u32) {
                        fail!("error_not_enough_values");
                    }
                    let values = check!(self.heap.materialize(rhs));
                    thread.stack.extend(values.into_iter().rev());
                    if current_game_rules && matches!(self.heap.get(rhs), Some(Object::List(_))) {
                        charge!(1.0);
                    }
                }
                Op::AssignAttribute { node, member, op } => {
                    let left = thread.active.value;
                    let rhs = thread.stack.pop().unwrap();
                    if !matches!(self.heap.get(left), Some(Object::Module(_))) {
                        thread.active.current = Some(location!(node));
                        fail!("error_attribute_on_non_module");
                    }
                    if member == NO_MEMBER {
                        fail!("error_invalid_const2");
                    }
                    let name = &unit.texts[member as usize];
                    let extra = i32::from(!thread.active.is_static);
                    let before = if op == compile::AssignOp::Set {
                        None
                    } else {
                        Some(check!(self.heap.namespace_lookup(left, name)).0)
                    };
                    let result = check!(self.assigned_value(before, rhs, op.text()));
                    check!(
                        self.heap
                            .namespace_set(left, name.to_string(), result.value)
                    );
                    charge!(f64::from(result.steps + extra));
                }
                Op::AssignIndex { op } => {
                    let container = thread.stack.pop().unwrap();
                    let rhs = thread.stack.pop().unwrap();
                    if op == compile::AssignOp::Set
                        && let Some(Object::Sequence(items)) = self.heap.get(thread.active.value)
                        && items.len() == 1
                    {
                        let key = items[0];
                        let mut steps = 0;
                        check!(self.heap.index(
                            container,
                            std::slice::from_ref(&key),
                            &mut steps,
                            Some(rhs)
                        ));
                        charge!(f64::from(steps));
                        continue;
                    }
                    let indices = check!(self.sequence(thread.active.value));
                    let mut ignored = 0;
                    let before = if op == compile::AssignOp::Set {
                        None
                    } else {
                        Some(check!(self.heap.index(
                            container,
                            &indices,
                            &mut ignored,
                            None
                        )))
                    };
                    let result = check!(self.assigned_value(before, rhs, op.text()));
                    let mut steps = 0;
                    check!(
                        self.heap
                            .index(container, &indices, &mut steps, Some(result.value))
                    );
                    charge!(f64::from(steps + result.steps));
                }
                Op::CallTarget { node } => {
                    call_target!(node);
                }
                Op::CallArguments { node } => {
                    call_arguments!(node);
                }
                Op::Invoke { node } => {
                    let arguments = thread.stack.pop().unwrap();
                    let value = thread.stack.pop().unwrap();
                    if thread.call_depth >= 1100 {
                        fail!("error_max_stack_size_reached");
                    }
                    let Some(Object::Function(function)) = self.heap.get(value) else {
                        unreachable!()
                    };
                    let Implementation::Script {
                        module: callee,
                        node: function_node,
                    } = function.implementation
                    else {
                        unreachable!()
                    };
                    let function_node = Id::from(function_node);
                    let lexical = function.lexical_scope;
                    let callee_unit = check!(self.function_unit(callee, function_node));
                    let scope = self.function_scope(
                        &callee_unit,
                        lexical,
                        Location {
                            module: callee,
                            node: function_node,
                        },
                        Some(location!(node)),
                    );
                    thread.active.push_call(scope);
                    thread.call_depth += 1;
                    self.codes[callee as usize].cache_value(function_node, arguments);
                    save!();
                    thread.frames.push(Frame {
                        unit: callee_unit.clone(),
                        module: callee,
                        pc: 0,
                        values: thread.stack.len() as u32,
                        iterators: thread.iterators.len() as u32,
                        kind: FrameKind::Function,
                    });
                    unit = callee_unit;
                    module = callee;
                    pc = 0;
                    suspend_if!();
                }
                Op::FunctionCheck { node } | Op::FunctionStart { node } => {
                    let code = &self.codes[module as usize];
                    let arguments = check!(
                        self.sequence_len(code.cached(Id::from(node)).expect("function arguments"))
                    );
                    let Form::Function(number) = code.program.nodes[node as usize].form else {
                        unreachable!()
                    };
                    let function = &code.program.functions[number as usize];
                    let parameters = function.parameters.len();
                    let defaults = unit.defaults.len() - 1;
                    if arguments > parameters || parameters - arguments > defaults {
                        if self.observe_nodes {
                            let name = &code.program.words[function.name];
                            let name = name.encode_utf16().collect();
                            let values =
                                check!(self.sequence(code.cached(Id::from(node)).unwrap()));
                            let name = self.heap.text(name);
                            let values = self.heap.tuple(values);
                            check!(host.format_error(
                                thread.drone_id,
                                "error_wrong_number_args",
                                &[name, Value::Number(parameters as f64), values],
                                self
                            ));
                        }
                        fail!("error_wrong_number_args");
                    }
                    if matches!(unit.ops[at], Op::FunctionCheck { .. }) {
                        continue;
                    }
                    self.enter(thread, module, node, 0);
                    pc = unit.defaults[defaults - (parameters - arguments)] as usize;
                }
                Op::DefaultSave { node } => {
                    let arguments = self.codes[module as usize]
                        .cached(Id::from(node))
                        .expect("function arguments");
                    let Some(values) = self.heap.sequence_mut(arguments) else {
                        unreachable!()
                    };
                    values.push(thread.active.value);
                }
                Op::BindParameters { node } => {
                    let arguments = self.codes[module as usize]
                        .cached(Id::from(node))
                        .expect("function arguments");
                    let Some(Object::Sequence(values)) = self.heap.get(arguments) else {
                        fail!("InvalidCastException");
                    };
                    let scope = &mut self.scopes[thread.active.scope() as usize];
                    for (slot, value) in unit.parameters.iter().zip(values) {
                        scope.locals[*slot as usize] = Local {
                            value: *value,
                            is_static: false,
                        };
                    }
                    blink!(node);
                }
                Op::FunctionEnd => {
                    thread.active.value = Value::None;
                    thread.active.is_static = false;
                    self.leave_function(thread, &unit);
                    resume_frame!();
                }
                Op::Define {
                    node,
                    function,
                    name,
                    is_static,
                    text,
                } => {
                    self.enter(thread, module, node, 9);
                    let value = self.heap.function(Function {
                        name: unit.texts[text as usize].clone(),
                        implementation: Implementation::Script {
                            module,
                            node: function,
                        },
                        lexical_scope: Some(thread.active.scope()),
                        method_object: None,
                        is_free: false,
                    });
                    self.assign_name(thread, &unit, name, value, is_static);
                    thread.active.value = Value::None;
                    charge!(1.0);
                }
                Op::Test {
                    condition,
                    charge,
                    then,
                    otherwise,
                } => {
                    let value = match condition {
                        Condition::Value => thread.active.value,
                        Condition::Literal(value) => value,
                        Condition::Lazy(node) => check!(self.literal(module, node, host)),
                    };
                    let truth = match value.kind() {
                        Is::Bool(truth) => truth,
                        Is::Number(number) => number != 0.0,
                        Is::None => false,
                        _ => check!(self.heap.truth_with(value, self.error_forgot_call)),
                    };
                    pc = if truth { then } else { otherwise } as usize;
                    if charge {
                        charge!(1.0);
                    }
                }
                Op::Jump { target } => pc = target as usize,
                Op::LoopNext { node, target } => {
                    self.enter(thread, module, node, 8);
                    pc = target as usize;
                    suspend_if!();
                }
                Op::ForSetup { node } => {
                    let mut iterator = check!(self.heap.iterator(thread.active.value));
                    let source = &self.codes[module as usize].program.nodes[node as usize];
                    iterator.start = source.start;
                    iterator.end = source.end;
                    thread.iterators.push(iterator);
                    charge!(1.0);
                }
                Op::ForNext { exit } => {
                    let iterator = thread.iterators.last_mut().unwrap();
                    match check!(self.heap.next(iterator)) {
                        Some(value) => thread.stack.push(value),
                        None => {
                            thread.iterators.pop();
                            pc = exit as usize;
                        }
                    }
                }
                Op::ForBodyDone { node, target } => {
                    self.enter(thread, module, node, 6);
                    pc = target as usize;
                }
                Op::Pass => {
                    charge!(1.0);
                }
                Op::Yield => {
                    suspend_if!();
                }
                Op::Flow => {
                    charge!(0.0);
                }
                Op::Break {
                    values,
                    iterators,
                    target,
                } => {
                    let frame = thread.frames.last().unwrap();
                    let (value_base, iterator_base) = (frame.values, frame.iterators);
                    thread.stack.truncate((value_base + values) as usize);
                    thread
                        .iterators
                        .truncate((iterator_base + iterators) as usize);
                    pc = target as usize;
                }
                Op::Return { node } => {
                    thread.active.current = Some(location!(node));
                    self.leave_function(thread, &unit);
                    resume_frame!();
                }
                Op::UnresolvedFlow { node, kind } => {
                    if kind == 2 {
                        thread.active.current = Some(location!(node));
                    }
                    save!();
                    self.unwind(thread, kind)?;
                    resume_frame!();
                }
                Op::Import { node, dependency } => {
                    self.enter(thread, module, node, if dependency { 10 } else { 0 });
                    thread.stack.push(Value::Number(0.0));
                    charge!(0.0);
                }
                Op::ImportNext { node, depth } => {
                    let index = match thread.stack.last().map(|top| top.kind()) {
                        Some(Is::Number(index)) => index as usize,
                        _ => unreachable!(),
                    };
                    let program = &self.codes[module as usize].program;
                    let Form::Import(import) = program.nodes[node as usize].form else {
                        unreachable!()
                    };
                    let modules = &program.imports[import as usize].modules;
                    let Some(name) = modules.get(index).cloned() else {
                        thread.stack.pop();
                        continue;
                    };
                    pc -= 1;
                    if name == "builtins" || name == "__builtins__" {
                        *thread.stack.last_mut().unwrap() = Value::Number((index + 1) as f64);
                        continue;
                    }
                    if let Some(loaded) = thread.modules.get(&name).copied() {
                        if self.observe_nodes
                            && matches!(self.heap.get(loaded), Some(Object::Module(m)) if !m.fully_initialized)
                        {
                            check!(host.achievement("CIRCULAR_IMPORT"));
                        }
                        check!(self.import_loaded(thread, location!(node), loaded));
                        *thread.stack.last_mut().unwrap() = Value::Number((index + 1) as f64);
                        continue;
                    }
                    if let Some(source) = check!(host.resolve_module(&name))
                        && self.sources.get(&name) != Some(&source)
                    {
                        Arc::make_mut(&mut self.sources).insert(name.clone(), source);
                        self.loaded.remove(&name);
                    }
                    let mut code = check!(self.load(&name));
                    check!(self.register_leaderboard_module(&name, code));
                    if thread.drone_id > 0 {
                        code = self.clone_code_instance(code);
                    }
                    let root = self.codes[code as usize].program.root;
                    let globals = self.new_globals(&name);
                    let loaded = self.heap.module(value::Module {
                        name: name.clone(),
                        fields: self.scopes[globals as usize].fields,
                        fully_initialized: false,
                    });
                    thread.modules.insert(name, loaded);
                    let active = std::mem::replace(
                        &mut thread.active,
                        Activation::new(
                            globals,
                            vec![],
                            Some(Location {
                                module: code,
                                node: root,
                            }),
                        ),
                    );
                    save!();
                    let root_unit = self.root_unit(code, depth);
                    thread.frames.push(Frame {
                        unit: root_unit.clone(),
                        module: code,
                        pc: 0,
                        values: thread.stack.len() as u32,
                        iterators: thread.iterators.len() as u32,
                        kind: FrameKind::Import(Box::new((active, loaded))),
                    });
                    unit = root_unit;
                    module = code;
                    pc = 0;
                }
                Op::RootEnd => {
                    let frame = thread.frames.pop().unwrap();
                    if let FrameKind::Import(state) = frame.kind {
                        let (active, loaded) = *state;
                        thread.active = active;
                        if let Some(Object::Module(module)) = self.heap.get_mut(loaded) {
                            module.fully_initialized = true;
                        }
                        let importer = thread.frames.last().unwrap();
                        let Op::ImportNext { node, .. } = importer.unit.ops[importer.pc as usize]
                        else {
                            unreachable!()
                        };
                        let location = Location {
                            module: importer.module,
                            node: Id::from(node),
                        };
                        self.import_loaded(thread, location, loaded)?;
                        let Some(Is::Number(index)) = thread.stack.last().map(|top| top.kind())
                        else {
                            unreachable!()
                        };
                        *thread.stack.last_mut().unwrap() = Value::Number(index + 1.0);
                    }
                    resume_frame!();
                }
            }
        }
    }
    /// Original FunctionBoundary: leave the active call scope.
    fn leave_function(&mut self, thread: &mut Thread, unit: &compile::Unit) {
        let frame = thread.frames.pop().unwrap();
        thread.stack.truncate(frame.values as usize);
        thread.iterators.truncate(frame.iterators as usize);
        if let Some(scope) = thread.active.pop_call()
            && !unit.captures
        {
            self.release_scope(scope);
        }
        thread.call_depth -= 1;
    }
    /// Flow statements without a loop/function in their own unit unwind the
    /// original continuation stack, possibly through module initialization.
    fn unwind(&mut self, thread: &mut Thread, kind: u8) -> Result<()> {
        loop {
            let frame = thread.frames.last().unwrap();
            match frame.kind {
                FrameKind::Root => {
                    thread.frames.last_mut().unwrap().pc -= 1;
                    return Err(ValueError::new(match kind {
                        0 => "error_no_loop_to_break",
                        1 => "error_no_loop_to_continue",
                        _ => "error_no_function_to_return_from",
                    }));
                }
                FrameKind::Function => {
                    if kind == 2 {
                        let unit = frame.unit.clone();
                        self.leave_function(thread, &unit);
                        return Ok(());
                    }
                    return Err(ValueError::new(if kind == 0 {
                        "error_no_loop_to_break"
                    } else {
                        "error_no_loop_to_continue"
                    }));
                }
                FrameKind::Import(_) => {
                    // The discarded module frame never restores its activation.
                    let frame = thread.frames.pop().unwrap();
                    thread.stack.truncate(frame.values as usize);
                    thread.iterators.truncate(frame.iterators as usize);
                    let importer = thread.frames.last_mut().unwrap();
                    let at = importer.pc;
                    if kind != 2
                        && let Some(range) = importer
                            .unit
                            .loops
                            .iter()
                            .filter(|range| range.start <= at && at < range.end)
                            .min_by_key(|range| range.end - range.start)
                            .copied()
                    {
                        let resume = kind == 1;
                        thread
                            .stack
                            .truncate((importer.values + range.values) as usize);
                        thread.iterators.truncate(
                            (importer.iterators
                                + if resume {
                                    range.resume_iterators
                                } else {
                                    range.iterators
                                }) as usize,
                        );
                        importer.pc = if resume { range.resume } else { range.exit };
                        return Ok(());
                    }
                    // The importer's pending statement tasks are discarded too.
                    let values = importer.values;
                    let iterators = importer.iterators;
                    thread.stack.truncate(values as usize);
                    thread.iterators.truncate(iterators as usize);
                    importer.pc = importer.unit.ops.len() as u32 - 1;
                    if matches!(importer.kind, FrameKind::Root) {
                        thread.frames.clear();
                        return Err(ValueError::new(match kind {
                            0 => "error_no_loop_to_break",
                            1 => "error_no_loop_to_continue",
                            _ => "error_no_function_to_return_from",
                        }));
                    }
                }
            }
        }
    }
    fn import_loaded(
        &mut self,
        thread: &mut Thread,
        location: Location,
        module: Value,
    ) -> Result<()> {
        let program = &self.codes[location.module as usize].program;
        let Form::Import(import) = program.nodes[location.node].form else {
            unreachable!()
        };
        let ast::Import {
            unpack,
            unpack_all,
            variables,
            is_static,
            ..
        } = program.imports[import as usize].clone();
        let Some(Object::Module(metadata)) = self.heap.get(module) else {
            unreachable!()
        };
        let metadata = metadata.clone();
        let current = thread.active.scope();
        if !unpack {
            return self.bind_import(current, metadata.name, module, is_static);
        }
        if unpack_all {
            let version = self.heap.store(metadata.fields).version;
            let fields: Vec<_> = self.heap.store(metadata.fields).fields().collect();
            for binding in fields {
                if self.heap.store(metadata.fields).version != version {
                    break;
                }
                let name = self.heap.symbol_name(binding.symbol);
                if !name.starts_with('_') {
                    let name = name.to_owned();
                    self.bind_import(current, name, binding.value, binding.is_static)?;
                }
            }
        } else {
            for name in variables {
                let (value, is_static) = self.heap.namespace_lookup(module, &name)?;
                self.bind_import(current, name, value, is_static)?;
            }
        }
        Ok(())
    }
    /// Imports write directly into the current scope (no lexical walk).
    fn bind_import(
        &mut self,
        scope: u32,
        name: String,
        value: Value,
        is_static: bool,
    ) -> Result<()> {
        let target = &self.scopes[scope as usize];
        if target.fields != NO_STORE {
            let is_static = is_static
                && !(self.current_game_rules
                    && self
                        .heap
                        .store_get(target.fields, &name)
                        .is_some_and(|(old, _)| old != Value::Unassigned));
            self.heap.store_set(target.fields, name, value, is_static);
            return Ok(());
        }
        let function = target.function.expect("function scope");
        let Ok(slot) = self.function_locals_v1(function)?.binary_search(&name) else {
            return Err(ValueError::new(
                "unsupported_import_into_undeclared_function_name",
            ));
        };
        let local = &mut self.scopes[scope as usize].locals[slot];
        let is_static = is_static && !(self.current_game_rules && local.value != Value::Unassigned);
        *local = Local { value, is_static };
        Ok(())
    }
}
