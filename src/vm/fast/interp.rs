//! Runs a drone's register code until it suspends.
//!
//! Every instruction charges operations and yields where the reference
//! interpreter does. While the drone is below its step target only the sums
//! matter. Whatever reaches the target leaves the loop with its charges
//! still owed, and `Drone::settle` performs them one by one. The `EDGE`
//! build runs a drone that is exactly at the target, where charges of zero
//! operations also count as yields.
use super::super::compile::Operator;
use super::code::{CONSTANT, Collect, DYNAMIC, Op, SHADOWED, UNKNOWN as NO_FLAG};
use super::fuse::LEFT;
use super::rounds::{GRANTED, drone_of, key, round_at};
use super::schedule::Reply;
use super::wait::{TURNS, WATCHED, ordered};
use super::*;
use crate::script::{floor_division, modulo};
use crate::value::Flags;

/// How the interpreter left its loop.
pub(super) enum Exit {
    /// Every drone that ran is put away.
    Idle,
    /// Owed charges need settling first.
    Settle(Box<Drone>),
    /// The drone's request is next, but this build cannot run it.
    Granted(Box<Drone>),
    /// A request that involves the scheduler, in its round.
    Request(Box<Drone>, Round),
    Finished(Box<Drone>),
}

/// The callee of a builtin's name that no longer means the builtin.
enum Named {
    /// The original; calls to it cost at least one operation.
    Charged,
    Original,
    Other(Value, Value),
}

impl Engine {
    #[inline(always)]
    pub(super) fn truth(&self, value: Value) -> Fallible<bool> {
        Ok(match value.kind() {
            Is::Bool(truth) => truth,
            Is::Number(number) => number != 0.0,
            Is::None => false,
            _ => self.vm.heap.truth_with(value, self.vm.error_forgot_call)?,
        })
    }
    /// One comparison and its steps.
    #[inline(always)]
    pub(super) fn compare(&self, op: Operator, left: Value, right: Value) -> Fallible<(bool, i32)> {
        if let (Some(a), Some(b)) = (left.plain_number(), right.plain_number()) {
            return match ordered(op, a, b) {
                Some(truth) => Ok((truth, 1)),
                None => self.compare_any(op, left, right),
            };
        }
        if matches!(op, Operator::Eq | Operator::Ne)
            && let Some(equal) = left.plain_equals(right)
        {
            return Ok((equal == (op == Operator::Eq), 1));
        }
        self.compare_any(op, left, right)
    }
    #[inline(never)]
    fn compare_any(&self, op: Operator, left: Value, right: Value) -> Fallible<(bool, i32)> {
        let mut steps = 0;
        let truth = self
            .vm
            .pair(left, right, op, &mut steps, &self.host, true)?;
        Ok((truth, steps))
    }
    #[inline(never)]
    fn binary_any(&mut self, op: Operator, left: Value, right: Value) -> Fallible<(Value, i64)> {
        let result = self.vm.binary_value(left, right, op, &self.host)?;
        Ok((result.value, i64::from(result.steps)))
    }
    /// The value and steps of an augmented assignment.
    #[inline(always)]
    fn updated(&mut self, op: Operator, before: Value, right: Value) -> Fallible<(Value, i32)> {
        if let (Some(a), Some(b)) = (before.plain_number(), right.plain_number()) {
            // Division by zero is only an error in plain expressions.
            let value = match op {
                Operator::Add => a + b,
                Operator::Sub => a - b,
                Operator::Mul => a * b,
                Operator::Div => a / b,
                Operator::Floor => floor_division(a, b),
                _ => modulo(a, b),
            };
            return Ok((Value::Number(value), 1));
        }
        self.updated_any(op, before, right)
    }
    #[inline(never)]
    fn updated_any(&mut self, op: Operator, before: Value, right: Value) -> Fallible<(Value, i32)> {
        let text = match op {
            Operator::Add => "+=",
            Operator::Sub => "-=",
            Operator::Mul => "*=",
            Operator::Div => "/=",
            Operator::Floor => "//=",
            Operator::Mod => "%=",
            _ => return abort("assignment operator"),
        };
        let result = self.vm.assigned_value(Some(before), right, text)?;
        Ok((result.value, result.steps))
    }
    /// What a builtin's name means where it may not be the builtin.
    #[cold]
    fn named(&mut self, globals: StoreId, name: &GlobalName, code: usize) -> Fallible<Named> {
        let (value, flags) = global(&self.vm.heap, globals, name)?;
        let is_static = flags.get().is_static();
        if value != self.vm.builtins[code] {
            return Ok(Named::Other(value, Value::Bool(is_static)));
        }
        if !self.unlocked[code] {
            return abort("locked builtin");
        }
        let free = matches!(
            code as u16,
            builtin::GET_TIME | builtin::GET_TICK_COUNT | builtin::QUICK_PRINT
        );
        Ok(if free && !is_static {
            Named::Charged
        } else {
            Named::Original
        })
    }
    #[inline(always)]
    fn build_from(
        &mut self,
        kind: Collect,
        module: u32,
        node: u32,
        values: &[Value],
    ) -> Fallible<(Value, i64)> {
        if let (Collect::Tuple, &[first, second]) = (kind, values) {
            self.allocate_at(module, node.wrapping_add(1));
            let value = self.vm.heap.pair([first, second]);
            self.allocated(value);
            return Ok((value, 1));
        }
        if let Collect::List | Collect::Tuple = kind {
            self.allocate_at(module, node.wrapping_add(1));
            let heap = &mut self.vm.heap;
            let (value, steps) = match kind {
                Collect::List => (heap.list_of(values), values.len().max(1)),
                _ => (heap.tuple_of(values), 1),
            };
            self.allocated(value);
            return Ok((value, steps as i64));
        }
        self.build(kind, module, node, values.to_vec())
    }
    fn build(
        &mut self,
        kind: Collect,
        module: u32,
        node: u32,
        values: Vec<Value>,
    ) -> Fallible<(Value, i64)> {
        self.allocate_at(module, node.wrapping_add(1));
        let heap = &mut self.vm.heap;
        let (value, steps) = match kind {
            Collect::List => {
                let count = values.len().max(1);
                (heap.list(values), count)
            }
            Collect::Tuple => (heap.tuple(values), 1),
            Collect::Dict => {
                let dict = heap.dict_with_capacity(values.len() / 2);
                for pair in values.as_chunks::<2>().0 {
                    heap.dict_insert(dict, pair[0], pair[1])?;
                }
                (dict, 1 + heap.count(dict)? as usize)
            }
            Collect::Set => {
                let set = heap.set_with_capacity(values.len());
                for value in values {
                    heap.set_insert(set, value)?;
                }
                (set, heap.size(set)?.max(1) as usize)
            }
        };
        self.allocated(value);
        Ok((value, steps as i64))
    }
    /// The next containers are made at `place` in `module` (see `Sharing`).
    fn allocate_at(&mut self, module: u32, place: u32) {
        if let Some(sharing) = self.vm.heap.sharing_mut() {
            sharing.set_site(module.wrapping_mul(0x9E37_79B1) ^ place);
        }
    }
    /// `value` is complete, and what comes next is made elsewhere.
    fn allocated(&mut self, value: Value) {
        if let Some(sharing) = self.vm.heap.sharing_mut() {
            sharing.set_site(0);
        }
        self.vm.heap.constructed(value);
    }
    #[inline(never)]
    fn define(&mut self, module: u32, scope: u32, name: &GlobalName, function: u32) -> Value {
        let name = self.vm.heap.shared_name(name.symbol);
        self.vm.heap.function(Function {
            name,
            implementation: Implementation::Script {
                module,
                node: self.modules[module as usize].first + function,
            },
            lexical_scope: Some(scope),
            method_object: None,
            is_free: false,
        })
    }
    /// `object.member`: the value, its flag, a receiver when it is a method,
    /// and the charge.
    #[inline(never)]
    pub(super) fn attribute(
        &mut self,
        globals: StoreId,
        object: Value,
        name: &GlobalName,
        shadowed: bool,
        flag: Value,
    ) -> Fallible<(Value, bool, Option<Value>, i64)> {
        let binding = match self.vm.heap.get(object) {
            Some(Object::Module(module)) => {
                let (value, flags) = global(&self.vm.heap, module.fields, name)?;
                (value, flags.get().is_static())
            }
            Some(Object::Bag { .. }) => {
                let heap = &self.vm.heap;
                heap.namespace_lookup(object, heap.symbol_name(name.symbol))?
            }
            _ => {
                if shadowed {
                    return abort("method named like a local");
                }
                let (value, flags) = global(&self.vm.heap, globals, name)?;
                let is_static = flags.get().is_static();
                if !matches!(self.vm.heap.get(value), Some(Object::Function(_))) {
                    return abort("error_unknown_method");
                }
                return Ok((value, is_static, Some(object), 0));
            }
        };
        let Is::Bool(is_static) = flag.kind() else {
            return abort("unknown static flag");
        };
        Ok((
            binding.0,
            is_static && binding.1,
            None,
            i64::from(!is_static),
        ))
    }

    /// Runs drones in turn, starting with `drone`, until one needs more than
    /// this loop does. `limit` is the first request of the other drones,
    /// which this one's must not pass.
    ///
    /// A request whose turn has not come leaves the drone in front of the
    /// instruction. When it is next, the instruction runs again.
    pub(super) fn interpret<const EDGE: bool>(
        &mut self,
        mut drone: Box<Drone>,
        mut limit: Key,
    ) -> Fallible<Exit> {
        let start = self.start;
        let target = self.target;
        let mut registers = std::mem::take(&mut drone.registers);
        let mut ops = drone.ops;
        let mut yields = drone.yields;
        self.vm.heap.space = drone.space;
        loop {
            'frame: loop {
                let unit = Rc::clone(&drone.frame.unit);
                let unit = &*unit;
                let code = &*unit.ops;
                let constants = &*unit.constants;
                let base = drone.frame.base as usize;
                let globals = drone.frame.globals;
                let module = drone.frame.module;
                let end = base + unit.size as usize;
                if registers.len() < end {
                    registers.resize(end * 2, Value::Null);
                }
                let window = &mut registers[base..end];
                let mut pc = drone.frame.pc as usize;
                macro_rules! get {
                    ($operand:expr) => {{
                        let operand = $operand;
                        if operand & CONSTANT == 0 {
                            window[operand as usize]
                        } else {
                            constants[(operand & !CONSTANT) as usize]
                        }
                    }};
                }
                macro_rules! set {
                    ($register:expr, $value:expr) => {{
                        let value = $value;
                        window[$register as usize] = value;
                    }};
                }
                // Leaves the loop with the drone: `leave!(Settle)`.
                macro_rules! leave {
                ($exit:ident $(, $more:expr)?) => {{
                    drone.frame.pc = pc as u32;
                    drone.ops = ops;
                    drone.yields = yields;
                    drone.registers = registers;
                    return Ok(Exit::$exit(drone $(, $more)?));
                }};
            }
                // Goes on with another drone. This one is put away by `$put`.
                macro_rules! switch {
                    ($put:expr) => {{
                        drone.frame.pc = pc as u32;
                        drone.ops = ops;
                        drone.registers = registers;
                        $put;
                        break 'frame;
                    }};
                }
                // The step ends here, past the target.
                macro_rules! stall {
                    () => {{
                        limit = self.limit();
                        switch!(self.park(drone))
                    }};
                }
                loop {
                    let at = pc;
                    pc += 1;
                    // One charge, then on to the next instruction. `$last` is the
                    // part of this one that charges.
                    macro_rules! charge {
                        ($ops:expr) => {
                            charge!($ops, at)
                        };
                        ($ops:expr, $last:expr) => {{
                            let charge: i64 = $ops;
                            let next = ops + charge;
                            if next < target {
                                ops = next;
                            } else if next > target {
                                ops = next;
                                drone.pending.zeros = u32::from(unit.zeros[$last]);
                                stall!();
                            } else {
                                drone.pending = Pending {
                                    charge: Some(charge),
                                    units: 0,
                                    yields: 0,
                                    zeros: u32::from(unit.zeros[$last]),
                                };
                                leave!(Settle);
                            }
                        }};
                    }
                    // One charge if any, then charges of one, then a jump.
                    macro_rules! branch {
                        ($first:expr, $units:expr, $target:expr) => {{
                            let first: Option<i64> = $first;
                            let units = u32::from($units);
                            pc = $target as usize;
                            let once = ops + first.unwrap_or(0);
                            let next = once + i64::from(units);
                            if next < target {
                                ops = next;
                                continue;
                            }
                            if EDGE && first.is_none() && units == 0 {
                                continue;
                            }
                            if once > target {
                                ops = once;
                                drone.pending.units = units;
                                stall!();
                            }
                            drone.pending = Pending {
                                charge: first,
                                units,
                                yields: 0,
                                zeros: 0,
                            };
                            leave!(Settle);
                        }};
                    }
                    macro_rules! yield_times {
                        ($count:expr) => {{
                            let count: u32 = $count;
                            if yields + count < YIELDS {
                                yields += count;
                            } else {
                                drone.pending = Pending {
                                    charge: None,
                                    units: 0,
                                    yields: count,
                                    zeros: 0,
                                };
                                leave!(Settle);
                            }
                        }};
                    }
                    macro_rules! arithmetic {
                        ($op:expr, $to:expr, $left:expr, $right:expr, |$a:ident, $b:ident| $value:expr, $valid:expr) => {{
                            let (left, right) = (get!($left), get!($right));
                            if let (Some($a), Some($b)) =
                                (left.plain_number(), right.plain_number())
                                && $valid
                            {
                                set!($to, Value::Number($value));
                                charge!(1);
                            } else {
                                let (value, steps) = self.binary_any($op, left, right)?;
                                set!($to, value);
                                charge!(steps);
                            }
                        }};
                    }
                    // Calls the function `value` whose arguments, with any
                    // receiver, start at `first` in this window.
                    macro_rules! enter {
                        ($value:expr, $flag:expr, $bound:expr, $first:expr, $count:expr, $to:expr) => {{
                            let (value, first) = ($value, $first as usize);
                            let mut count = $count as usize;
                            let Some(Object::Function(function)) = self.vm.heap.get(value) else {
                                return abort("error_not_a_function");
                            };
                            let free = match $flag.kind() {
                                Is::Bool(is_static) => is_static,
                                _ => return abort("unknown static flag"),
                            };
                            let receiver = if $bound { None } else { function.method_object };
                            let (index, lexical) = match function.implementation {
                                Implementation::Script { node, .. } => {
                                    (node as usize, function.lexical_scope)
                                }
                                Implementation::Builtin { index } => {
                                    let charged = !free && function.is_free;
                                    if !self.unlocked[index as usize] {
                                        return abort("locked builtin");
                                    }
                                    let extra = usize::from(receiver.is_some());
                                    call_builtin!(
                                        index,
                                        charged,
                                        count + extra,
                                        $to,
                                        |position: usize| {
                                            match receiver {
                                                Some(receiver) if position == 0 => receiver,
                                                _ => window[first + position - extra],
                                            }
                                        }
                                    );
                                    // Only reached when the builtin finished here.
                                    after!();
                                    continue;
                                }
                            };
                            if let Some(receiver) = receiver {
                                // Every window has room for one more argument.
                                window.copy_within(first..first + count, first + 1);
                                window[first] = receiver;
                                count += 1;
                            }
                            let Some(lexical) = lexical else {
                                return abort("function without a scope");
                            };
                            let fields = self.vm.scopes[lexical as usize].fields;
                            let module = self.functions[index].module;
                            enter_script!(index, lexical, fields, module, free, first, count, $to);
                        }};
                    }
                    // Calls script function `index` of `module`, whose names
                    // resolve in the scope `lexical` with the fields `fields`.
                    macro_rules! enter_script {
                        ($index:expr, $lexical:expr, $fields:expr, $module:expr, $free:expr, $first:expr, $count:expr, $to:expr) => {{
                            let (index, lexical, first): (usize, u32, usize) =
                                ($index, $lexical, $first);
                            let (count, free): (usize, bool) = ($count, $free);
                            if drone.depth >= CALL_DEPTH {
                                return abort("error_max_stack_size_reached");
                            }
                            let callee = self.function_unit(index)?;
                            let start = base + first;
                            let size = callee.size as usize;
                            if registers.len() < start + size {
                                registers.resize((start + size) * 2, Value::Null);
                            }
                            let ready = count == callee.parameters as usize && callee.plain;
                            let (scope, fields) = if ready {
                                (lexical, $fields)
                            } else {
                                self.enter(
                                    &callee,
                                    lexical,
                                    &mut registers[start..start + size],
                                    count,
                                )?
                            };
                            let owed = 1 + u32::from(callee.yields);
                            let frame = Frame {
                                unit: callee,
                                pc: 0,
                                base: start as u32,
                                scope,
                                globals: fields,
                                module: $module,
                                iterators: drone.iterators.len() as u32,
                                to: $to,
                            };
                            drone.frame.pc = pc as u32;
                            let caller = std::mem::replace(&mut drone.frame, frame);
                            drone.frames.push(caller);
                            drone.depth += 1;
                            let charge = i64::from(!free);
                            let next = ops + charge;
                            if next < target && yields + owed < YIELDS {
                                ops = next;
                                yields += owed;
                                continue 'frame;
                            }
                            drone.pending = Pending {
                                charge: Some(charge),
                                units: 0,
                                yields: owed,
                                zeros: 0,
                            };
                            pc = 0;
                            leave!(Settle);
                        }};
                    }
                    // Zero charges behind this instruction.
                    macro_rules! after {
                        () => {
                            if EDGE && unit.zeros[at] != 0 {
                                drone.pending = Pending {
                                    zeros: u32::from(unit.zeros[at]),
                                    ..Pending::default()
                                };
                                leave!(Settle);
                            }
                        };
                    }
                    // The round of a request at counter `$made`, once no other
                    // drone's request comes first.
                    macro_rules! turn {
                        ($made:expr) => {{
                            let id = drone.id;
                            let made: i64 = $made;
                            let round = match round_at(made - start, drone.event) {
                                Some(round) => round,
                                None => self.renumber(&mut drone, made)?,
                            };
                            let place = key(round, id);
                            if place >= limit {
                                if limit == UNKNOWN {
                                    limit = self.limit();
                                }
                                if place >= limit {
                                    self.keys.0[id] = place;
                                    arrive!(made);
                                    pc = at;
                                    switch!(self.drones[id] = Some(drone));
                                }
                            }
                            round
                        }};
                    }
                    // Counts the steps up to a request at `$made`. The request may
                    // begin a new power count, so this comes before it.
                    macro_rules! arrive {
                        ($made:expr) => {{
                            self.rounds.step(drone.event, $made - drone.mark);
                            drone.mark = $made;
                        }};
                    }
                    // Finishes a request made at `$made` in `$round`, which cost
                    // `$cost` operations, `$used` of them with power.
                    macro_rules! served {
                        ($round:expr, $made:expr, $cost:expr, $used:expr) => {{
                            let made: i64 = $made;
                            self.rounds.request($round, $used);
                            drone.event = $round;
                            ops = made + $cost;
                            drone.mark = ops;
                            yields = 0;
                            if limit == GRANTED {
                                limit = UNKNOWN;
                            }
                            if ops >= target {
                                drone.pending.zeros = u32::from(unit.zeros[at]);
                                if ops > target {
                                    stall!();
                                }
                                leave!(Settle);
                            }
                            continue;
                        }};
                    }
                    // Calls an original, unlocked builtin.
                    macro_rules! call_builtin {
                        ($code:expr, $charged:expr, $count:expr, $to:expr, |$position:ident: usize| $argument:expr) => {{
                            let index: u16 = $code;
                            let charged: bool = $charged;
                            let count: usize = $count;
                            let to: u16 = $to;
                            let first = if count > 0 {
                                let $position = 0_usize;
                                $argument
                            } else {
                                Value::Null
                            };
                            let second = if count > 1 {
                                let $position = 1_usize;
                                $argument
                            } else {
                                Value::Null
                            };
                            if BUILTIN_KIND[index as usize] == Kind::Request {
                                // The call's own charge, then the request.
                                let mut made = ops;
                                if charged && !drone.paid {
                                    made += 1;
                                    if made > target {
                                        ops = made;
                                        pc = at;
                                        drone.paid = true;
                                        stall!();
                                    }
                                }
                                if drone.replay != 0 {
                                    let (value, cost) = self.replayed(&mut drone, index, made)?;
                                    window[to as usize] = value;
                                    yields = 0;
                                    ops = made + cost;
                                    if ops >= target {
                                        drone.pending.zeros = u32::from(unit.zeros[at]);
                                        if ops > target {
                                            stall!();
                                        }
                                        leave!(Settle);
                                    }
                                    continue;
                                }
                                if !WATCHED[index as usize] || charged {
                                    drone.trail.leave();
                                } else if drone.trail.turns >= TURNS
                                    && limit != GRANTED
                                    && self.waiting.open
                                {
                                    let site = (std::ptr::from_ref(unit) as u32) ^ at as u32;
                                    if drone.trail.visit(site, drone.depth, made)
                                        && self.try_wait(&mut drone, window, at, made)
                                    {
                                        pc = at;
                                        ops = made;
                                        limit = self.limit();
                                        let id = drone.id;
                                        switch!(self.drones[id] = Some(drone));
                                    }
                                }
                                if count == 0
                                    && self.ahead
                                    && let Some(value) = self.private(drone.id, index, made)
                                {
                                    let round = match round_at(made - start, drone.event) {
                                        Some(round) => round,
                                        None => self.renumber(&mut drone, made)?,
                                    };
                                    let place = key(round, drone.id);
                                    self.furthest = self.furthest.max(place);
                                    window[to as usize] = value;
                                    drone.paid = false;
                                    arrive!(made);
                                    let cost = i64::from(index != builtin::GET_TIME);
                                    if cost != 0 {
                                        self.reads.push(place);
                                    }
                                    served!(round, made, cost, cost);
                                }
                                let round = turn!(made);
                                if !Self::is_plain(index) {
                                    drone.request = Request { code: index, to };
                                    drone.arguments.clear();
                                    for $position in 0..count {
                                        drone.arguments.push($argument);
                                    }
                                    ops = made;
                                    drone.pending.zeros = u32::from(unit.zeros[at]);
                                    leave!(Request, round);
                                }
                                arrive!(made);
                                self.world.clock.now = self.time(made);
                                let Reply {
                                    value,
                                    ops: cost,
                                    excluded,
                                } = if count <= 2 {
                                    self.perform(drone.id, index, &[first, second][..count], round)?
                                } else {
                                    let mut arguments = vec![];
                                    for $position in 0..count {
                                        arguments.push($argument);
                                    }
                                    self.perform(drone.id, index, &arguments, round)?
                                };
                                window[to as usize] = value;
                                drone.paid = false;
                                if self.due != 0 {
                                    // The request made others run again.
                                    limit = UNKNOWN;
                                }
                                served!(round, made, cost, cost - excluded);
                            }
                            let (value, steps) = match (index, first.kind()) {
                                (builtin::GET_TICK_COUNT, _) if count == 0 => {
                                    (Value::Number((ops - drone.start_ops) as f64), 0)
                                }
                                (builtin::RANDOM, _) if count == 0 => {
                                    (Value::Number(drone.random.next_double()), 1)
                                }
                                (builtin::ABS, Is::Number(number)) if count == 1 => {
                                    (Value::Number(number.abs()), 1)
                                }
                                (builtin::GET_TICK_COUNT | builtin::RANDOM, _) => {
                                    return abort("error_expected_no_args");
                                }
                                _ => {
                                    let pair = [first, second];
                                    let collects = matches!(
                                        index,
                                        builtin::LIST | builtin::SET | builtin::DICT
                                    );
                                    if collects {
                                        let place = unit.number.wrapping_shl(16) ^ !(at as u32);
                                        self.allocate_at(module, place);
                                    }
                                    let result = if count <= 2 {
                                        self.vm.compute(index, &pair[..count], &mut self.host)?
                                    } else {
                                        let mut arguments = vec![];
                                        for $position in 0..count {
                                            arguments.push($argument);
                                        }
                                        self.vm.compute(index, &arguments, &mut self.host)?
                                    };
                                    let Some(result) = result else {
                                        return abort("unknown builtin");
                                    };
                                    if collects {
                                        self.allocated(result.value);
                                    }
                                    if index == builtin::QUICK_PRINT {
                                        let step = 2 * (drone.event + 1);
                                        self.prints.push(step * DRONES as i32 + drone.id as i32);
                                    }
                                    (result.value, i64::from(result.steps))
                                }
                            };
                            window[to as usize] = value;
                            charge!(if charged { steps.max(1) } else { steps });
                        }};
                    }
                    macro_rules! finish_call {
                        ($value:expr) => {{
                            let value = $value;
                            let floor = drone.frame.iterators as usize;
                            if drone.iterators.len() > floor {
                                drone.iterators.truncate(floor);
                            }
                            let Some(caller) = drone.frames.pop() else {
                                drone.result = value;
                                leave!(Finished);
                            };
                            drone.depth -= 1;
                            let to = drone.frame.to as usize;
                            registers[caller.base as usize + to] = value;
                            if EDGE {
                                let zeros = caller.unit.zeros[caller.pc as usize - 1];
                                pc = caller.pc as usize;
                                drone.frame = caller;
                                drone.pending = Pending {
                                    zeros: u32::from(zeros),
                                    ..Pending::default()
                                };
                                leave!(Settle);
                            }
                            drone.frame = caller;
                            continue 'frame;
                        }};
                    }
                    macro_rules! load_global {
                        ($name:expr) => {
                            global(&self.vm.heap, globals, &unit.names[$name as usize])?
                        };
                    }
                    macro_rules! move_global {
                        ($to:expr, $from:expr) => {{
                            let (value, flags) = load_global!($from);
                            let flags = Flags::new(false, flags.get().callee());
                            let name = &unit.names[$to as usize];
                            let heap = &mut self.vm.heap;
                            heap.set_field(globals, name.symbol, &name.hint, value, flags);
                        }};
                    }
                    macro_rules! store_global {
                        ($name:expr, $from:expr) => {{
                            let name = &unit.names[$name as usize];
                            let value = get!($from);
                            let heap = &mut self.vm.heap;
                            let flags = Flags::default();
                            heap.set_field(globals, name.symbol, &name.hint, value, flags);
                        }};
                    }
                    macro_rules! index {
                        ($to:expr, $object:expr, $key:expr, $last:expr) => {{
                            let (object, key) = ($object, get!($key));
                            if let Some((value, steps)) = self.vm.heap.subscript(object, key) {
                                set!($to, value);
                                charge!(i64::from(steps), $last);
                            } else {
                                let mut steps = 0;
                                let value = self.vm.heap.index(object, &[key], &mut steps, None)?;
                                set!($to, value);
                                charge!(i64::from(steps), $last);
                            }
                        }};
                    }
                    macro_rules! next {
                        ($to:expr, $exit:expr) => {{
                            let Some(iterator) = drone.iterators.last_mut() else {
                                return abort("iterator");
                            };
                            let value = match iterator.next_in_range() {
                                Some(number) => number.map(Value::Number),
                                None => self.vm.heap.next(iterator)?,
                            };
                            match value {
                                Some(value) => set!($to, value),
                                None => {
                                    drone.iterators.pop();
                                    pc = $exit as usize;
                                    continue;
                                }
                            }
                        }};
                    }
                    macro_rules! next_pair {
                        ($first:expr, $second:expr, $exit:expr, $last:expr) => {{
                            let Some(iterator) = drone.iterators.last_mut() else {
                                return abort("iterator");
                            };
                            let Some(value) = self.vm.heap.next(iterator)? else {
                                drone.iterators.pop();
                                pc = $exit as usize;
                                continue;
                            };
                            let (a, b, charge) = self.pair_of(value)?;
                            set!($first, a);
                            set!($second, b);
                            if charge {
                                charge!(1, $last);
                            }
                        }};
                    }
                    // A step can end between the parts of joined instructions
                    // only at the target.
                    let original;
                    let op = if EDGE {
                        original = unit.original(at);
                        &original
                    } else {
                        &code[at]
                    };
                    match *op {
                        Op::Abort => return abort("unsupported construct"),
                        Op::Nop => {}
                        Op::Require { features } => {
                            if self.features & features != features {
                                return abort("locked feature");
                            }
                        }
                        Op::Rebind { code } => self.rebind(code as usize),
                        Op::Yield { count } => yield_times!(u32::from(count)),
                        Op::Pass => charge!(1),
                        Op::Charge { count, target } => branch!(None, count, target),
                        Op::Jump { target } => {
                            pc = target as usize;
                            continue;
                        }
                        Op::Repeat => {
                            drone.trail.turns = drone.trail.turns.wrapping_add(1);
                            yield_times!(1)
                        }
                        Op::Move { to, from } => set!(to, get!(from)),
                        Op::Check { register } => {
                            if window[register as usize] == Value::Unassigned {
                                return abort("error_use_before_assign");
                            }
                        }
                        Op::LoadGlobal { to, name } => {
                            let (value, _) = load_global!(name);
                            set!(to, value);
                        }
                        Op::LoadGlobalFlag { to, name } => {
                            let (value, flags) = load_global!(name);
                            let is_static = flags.get().is_static();
                            set!(to, value);
                            set!(to + 1, Value::Bool(is_static));
                        }
                        Op::StoreGlobal { name, from } => store_global!(name, from),
                        Op::MoveGlobal { to, from } => move_global!(to, from),
                        Op::LoadScope { to, hops, slot } | Op::LoadScopeFlag { to, hops, slot } => {
                            let scope = self.vm.hop(drone.frame.scope, hops);
                            let local = self.vm.scopes[scope as usize].locals[slot as usize];
                            if local.value == Value::Unassigned {
                                return abort("error_use_before_assign");
                            }
                            set!(to, local.value);
                            if let Op::LoadScopeFlag { .. } = *op {
                                set!(to + 1, Value::Bool(local.is_static));
                            }
                        }
                        Op::StoreScope { hops, slot, from } => {
                            let value = get!(from);
                            let scope = self.vm.hop(drone.frame.scope, hops);
                            self.vm.scopes[scope as usize].locals[slot as usize] = Local {
                                value,
                                is_static: false,
                            };
                        }
                        Op::Lazy { to, slot, node } => {
                            let known = self.modules[module as usize].literals.get(slot as usize);
                            let value = match known {
                                Some(&value) if value != Value::Null => value,
                                _ => self.literal(module, slot as usize, node as usize)?,
                            };
                            set!(to, value);
                        }
                        Op::Add { to, left, right } => {
                            arithmetic!(Operator::Add, to, left, right, |a, b| a + b, true)
                        }
                        Op::Sub { to, left, right } => {
                            arithmetic!(Operator::Sub, to, left, right, |a, b| a - b, true)
                        }
                        Op::Mul { to, left, right } => {
                            arithmetic!(Operator::Mul, to, left, right, |a, b| a * b, true)
                        }
                        Op::Mod { to, left, right } => {
                            arithmetic!(
                                Operator::Mod,
                                to,
                                left,
                                right,
                                |a, b| modulo(a, b),
                                b != 0.0
                            )
                        }
                        Op::Floor { to, left, right } => {
                            arithmetic!(
                                Operator::Floor,
                                to,
                                left,
                                right,
                                |a, b| floor_division(a, b),
                                b != 0.0
                            )
                        }
                        Op::Binary {
                            op,
                            to,
                            left,
                            right,
                        } => {
                            let (value, steps) = self.binary_any(op, get!(left), get!(right))?;
                            set!(to, value);
                            charge!(steps);
                        }
                        Op::Update {
                            op,
                            to,
                            left,
                            right,
                        } => {
                            let (value, steps) = self.updated(op, get!(left), get!(right))?;
                            set!(to, value);
                            charge!(i64::from(steps));
                        }
                        Op::Negate { to, from } => {
                            let value = get!(from);
                            let value = match value.plain_number() {
                                Some(number) => Value::Number(-number),
                                None => self.vm.unary_value("-", value)?,
                            };
                            set!(to, value);
                        }
                        Op::Plus { to, from } => set!(to, self.vm.unary_value("+", get!(from))?),
                        Op::Not { to, from } => set!(to, Value::Bool(!self.truth(get!(from))?)),
                        Op::Compare {
                            op,
                            to,
                            left,
                            right,
                        } => {
                            let (truth, steps) = self.compare(op, get!(left), get!(right))?;
                            set!(to, Value::Bool(truth));
                            charge!(i64::from(steps));
                        }
                        Op::CompareChain {
                            to,
                            base,
                            count,
                            operators,
                        } => {
                            let mut steps = 0;
                            let mut result = true;
                            for index in 0..count as usize - 1 {
                                result = self.vm.pair(
                                    window[base as usize + index],
                                    window[base as usize + index + 1],
                                    unit.rare.operators[operators as usize + index],
                                    &mut steps,
                                    &self.host,
                                    true,
                                )?;
                                if !result {
                                    break;
                                }
                            }
                            set!(to, Value::Bool(result));
                            charge!(i64::from(steps));
                        }
                        Op::CompareJump {
                            op,
                            then_charges,
                            else_charges,
                            left,
                            right,
                            then,
                            otherwise,
                        } => {
                            let (truth, steps) = self.compare(op, get!(left), get!(right))?;
                            let (units, to) = if truth {
                                (then_charges, then)
                            } else {
                                (else_charges, otherwise)
                            };
                            branch!(Some(i64::from(steps)), units, to);
                        }
                        Op::TestJump {
                            then_charges,
                            else_charges,
                            from,
                            then,
                            otherwise,
                        } => {
                            let (units, to) = if self.truth(get!(from))? {
                                (then_charges, then)
                            } else {
                                (else_charges, otherwise)
                            };
                            branch!(None, units, to);
                        }
                        Op::Decide { and, to, from, end } => {
                            let value = get!(from);
                            if self.truth(value)? != and {
                                set!(to, value);
                                branch!(None, 1_u8, end);
                            }
                        }
                        Op::Build {
                            kind,
                            to,
                            base,
                            count,
                            node,
                        } => {
                            let start = base as usize;
                            let values = &window[start..start + count as usize];
                            let (value, steps) = self.build_from(kind, module, node, values)?;
                            set!(to, value);
                            charge!(steps);
                        }
                        Op::BuildConstant {
                            tuple,
                            to,
                            template,
                            node,
                        } => {
                            let kind = if tuple { Collect::Tuple } else { Collect::List };
                            let values = &unit.rare.templates[template as usize];
                            let (value, steps) = self.build_from(kind, module, node, values)?;
                            set!(to, value);
                            charge!(steps);
                        }
                        Op::SequenceBegin { to, capacity } => {
                            let values = Vec::with_capacity(capacity as usize);
                            set!(to, self.vm.heap.alloc(Object::Sequence(values)));
                        }
                        Op::SequencePush { sequence, from } => {
                            let value = get!(from);
                            match self.vm.heap.sequence_mut(window[sequence as usize]) {
                                Some(values) => values.push(value),
                                None => return abort("sequence"),
                            }
                        }
                        Op::BuildSequence {
                            kind,
                            to,
                            sequence,
                            node,
                        } => {
                            let values = match self.vm.heap.sequence_mut(window[sequence as usize])
                            {
                                Some(values) => std::mem::take(values),
                                None => return abort("sequence"),
                            };
                            let (value, steps) = self.build(kind, module, node, values)?;
                            set!(to, value);
                            charge!(steps);
                        }
                        Op::Index { to, object, key } => index!(to, get!(object), key, at),
                        Op::Slice {
                            to,
                            object,
                            base,
                            count,
                        } => {
                            let mut steps = 0;
                            let object = get!(object);
                            let start = base as usize;
                            let value = self.vm.heap.index(
                                object,
                                &window[start..start + count as usize],
                                &mut steps,
                                None,
                            )?;
                            set!(to, value);
                            charge!(i64::from(steps));
                        }
                        Op::SetIndex { object, key, from } => {
                            let mut steps = 0;
                            self.vm.heap.index(
                                get!(object),
                                &[get!(key)],
                                &mut steps,
                                Some(get!(from)),
                            )?;
                            charge!(i64::from(steps));
                        }
                        Op::UpdateIndex {
                            op,
                            object,
                            key,
                            from,
                        } => {
                            let (object, key) = (get!(object), get!(key));
                            let mut ignored = 0;
                            let before = self.vm.heap.index(object, &[key], &mut ignored, None)?;
                            let (value, extra) = self.updated(op, before, get!(from))?;
                            let mut steps = 0;
                            self.vm
                                .heap
                                .index(object, &[key], &mut steps, Some(value))?;
                            charge!(i64::from(steps + extra));
                        }
                        Op::Attribute {
                            flagged,
                            to,
                            object,
                            member,
                            flag,
                        } => {
                            let name = &unit.names[(member & !SHADOWED) as usize];
                            let flag = match flag {
                                DYNAMIC => Value::Bool(false),
                                NO_FLAG => Value::None,
                                register => window[register as usize],
                            };
                            let (mut value, is_static, receiver, charge) = self.attribute(
                                globals,
                                get!(object),
                                name,
                                member & SHADOWED != 0,
                                flag,
                            )?;
                            if let Some(receiver) = receiver {
                                let Some(Object::Function(function)) = self.vm.heap.get(value)
                                else {
                                    return abort("error_unknown_method");
                                };
                                let mut function = function.clone();
                                function.method_object = Some(receiver);
                                value = self.vm.heap.function(function);
                            }
                            set!(to, value);
                            if flagged {
                                set!(to + 1, Value::Bool(is_static));
                            }
                            charge!(charge);
                        }
                        Op::SetAttribute {
                            object,
                            member,
                            from,
                            flag,
                        } => {
                            let is_static = match flag {
                                DYNAMIC => false,
                                NO_FLAG => return abort("unknown static flag"),
                                register => window[register as usize] == Value::Bool(true),
                            };
                            let name = &unit.names[member as usize];
                            let heap = &mut self.vm.heap;
                            let name = heap.symbol_name(name.symbol).to_string();
                            heap.namespace_set(get!(object), name, get!(from))?;
                            charge!(i64::from(!is_static));
                        }
                        Op::UpdateAttribute {
                            op,
                            object,
                            member,
                            from,
                            flag,
                        } => {
                            let is_static = match flag {
                                DYNAMIC => false,
                                NO_FLAG => return abort("unknown static flag"),
                                register => window[register as usize] == Value::Bool(true),
                            };
                            let name = &unit.names[member as usize];
                            let object = get!(object);
                            if !matches!(self.vm.heap.get(object), Some(Object::Module(_))) {
                                return abort("error_attribute_on_non_module");
                            }
                            let name = self.vm.heap.shared_name(name.symbol);
                            let before = self.vm.heap.namespace_lookup(object, &name)?.0;
                            if before == Value::Unassigned {
                                return abort("error_invalid_const");
                            }
                            let (value, steps) = self.updated(op, before, get!(from))?;
                            let heap = &mut self.vm.heap;
                            heap.namespace_set(object, name.to_string(), value)?;
                            charge!(i64::from(steps + i32::from(!is_static)));
                        }
                        Op::Method {
                            base,
                            object,
                            member,
                            flag,
                        } => {
                            let name = &unit.names[(member & !SHADOWED) as usize];
                            let flag = match flag {
                                DYNAMIC => Value::Bool(false),
                                NO_FLAG => Value::None,
                                register => window[register as usize],
                            };
                            let (value, is_static, receiver, charge) = self.attribute(
                                globals,
                                get!(object),
                                name,
                                member & SHADOWED != 0,
                                flag,
                            )?;
                            set!(base, value);
                            set!(base + 1, Value::Bool(is_static));
                            set!(base + 2, receiver.unwrap_or(Value::Null));
                            charge!(charge);
                        }
                        Op::Call {
                            base: start,
                            count,
                            to,
                        } => {
                            let function = window[start as usize];
                            let flag = window[start as usize + 1];
                            if window[start as usize + 2] == Value::Null {
                                // A function bound to a receiver passes it first.
                                let receiver = match self.vm.heap.get(function) {
                                    Some(Object::Function(function)) => function.method_object,
                                    _ => return abort("error_not_a_function"),
                                };
                                if let Some(receiver) = receiver {
                                    window[start as usize + 2] = receiver;
                                }
                            }
                            let method = window[start as usize + 2] != Value::Null;
                            let (first, count) = if method {
                                (start + 2, count + 1)
                            } else {
                                (start + 3, count)
                            };
                            enter!(function, flag, true, first, count, to);
                        }
                        Op::CallGlobal {
                            name,
                            base: first,
                            count,
                            to,
                        } => {
                            let (value, flags) =
                                global(&self.vm.heap, globals, &unit.names[name as usize])?;
                            let free = flags.get().is_static();
                            let scope = drone.frame.scope;
                            let known = flags.get().callee();
                            if known != 0 && unit.hops == 0 {
                                let (index, first) = (usize::from(known) - 1, first as usize);
                                let count = count as usize;
                                enter_script!(
                                    index, scope, globals, module, free, first, count, to
                                );
                            }
                            if unit.hops == 0
                                && let Some(Object::Function(Function {
                                    implementation: Implementation::Script { node, .. },
                                    lexical_scope: Some(lexical),
                                    method_object: None,
                                    ..
                                })) = self.vm.heap.get(value)
                                && *lexical == scope
                            {
                                flags.set(Flags::new(free, Flags::callee_of(*node)));
                            }
                            enter!(value, Value::Bool(free), false, first, count, to);
                        }
                        Op::Builtin {
                            code,
                            count,
                            late,
                            to,
                            name,
                            first,
                            second,
                        } => {
                            let mut charged = false;
                            if !self.ready[code as usize] {
                                let name = &unit.names[name as usize];
                                match self.named(globals, name, code as usize)? {
                                    Named::Original => {}
                                    Named::Charged if !late => charged = true,
                                    Named::Other(value, flag) if !late => {
                                        let spare = unit.size - 4;
                                        if count > 0 {
                                            set!(spare, get!(first));
                                        }
                                        if count > 1 {
                                            set!(spare + 1, get!(second));
                                        }
                                        enter!(value, flag, false, spare, count, to);
                                    }
                                    _ => return abort("rebound builtin with late arguments"),
                                }
                            }
                            call_builtin!(
                                u16::from(code),
                                charged,
                                count as usize,
                                to,
                                |position: usize| if position == 0 {
                                    get!(first)
                                } else {
                                    get!(second)
                                }
                            );
                        }
                        Op::BuiltinFlag { code, to, name } => {
                            let is_static = self.ready[code as usize] || {
                                let (value, flags) =
                                    global(&self.vm.heap, globals, &unit.names[name as usize])?;
                                if value != self.vm.builtins[code as usize] {
                                    return abort("rebound builtin's flag");
                                }
                                flags.get().is_static()
                            };
                            set!(to, Value::Bool(is_static));
                        }
                        Op::BuiltinMany {
                            code,
                            late,
                            to,
                            name,
                            base: first,
                            count,
                        } => {
                            let mut charged = false;
                            if !self.ready[code as usize] {
                                let name = &unit.names[name as usize];
                                match self.named(globals, name, code as usize)? {
                                    Named::Original => {}
                                    Named::Charged if !late => charged = true,
                                    Named::Other(value, flag) if !late => {
                                        enter!(value, flag, false, first, count, to);
                                    }
                                    _ => return abort("rebound builtin with late arguments"),
                                }
                            }
                            call_builtin!(
                                u16::from(code),
                                charged,
                                count as usize,
                                to,
                                |position: usize| window[first as usize + position]
                            );
                        }
                        Op::ForRange {
                            count,
                            late,
                            name,
                            base,
                        } => {
                            if !self.ready[builtin::RANGE as usize] {
                                let name = &unit.names[name as usize];
                                let named = self.named(globals, name, builtin::RANGE as usize)?;
                                if late || matches!(named, Named::Other(..)) {
                                    return abort("rebound range");
                                }
                            }
                            let number =
                                |position: u16| match window[(base + position) as usize].number() {
                                    Some(number) => Ok(number),
                                    None => abort("error_wrong_args"),
                                };
                            let (start, end, step) = match count {
                                1 => (0.0, number(0)?, 1.0),
                                2 => (number(0)?, number(1)?, 1.0),
                                _ => (number(0)?, number(1)?, number(2)?),
                            };
                            drone
                                .iterators
                                .push(ValueIterator::range(start, end, step)?);
                            // The call to range, then the loop's setup.
                            branch!(None, 2_u8, pc);
                        }
                        Op::For { from } => {
                            let iterator = self.vm.heap.iterator(get!(from))?;
                            drone.iterators.push(iterator);
                            charge!(1);
                        }
                        Op::Next { to, exit } => next!(to, exit),
                        Op::NextPair {
                            first,
                            second,
                            exit,
                        } => next_pair!(first, second, exit, at),
                        Op::Break { leave, target } => {
                            if leave {
                                drone.iterators.pop();
                            }
                            pc = target as usize;
                            if EDGE {
                                drone.pending = Pending {
                                    zeros: 1,
                                    ..Pending::default()
                                };
                                leave!(Settle);
                            }
                            continue;
                        }
                        Op::Unpack { from, base, count } => {
                            let value = get!(from);
                            let start = base as usize;
                            let charge =
                                self.unpack(value, &mut window[start..start + count as usize])?;
                            if charge {
                                charge!(1);
                            }
                        }
                        Op::UnpackPair {
                            from,
                            first,
                            second,
                        } => {
                            let (a, b, charge) = self.pair_of(get!(from))?;
                            set!(first, a);
                            set!(second, b);
                            if charge {
                                charge!(1);
                            }
                        }
                        Op::DefineGlobal {
                            stable,
                            name,
                            function,
                        } => {
                            let name = &unit.names[name as usize];
                            let value = self.define(module, drone.frame.scope, name, function);
                            let callee = if unit.hops == 0 {
                                let first = self.modules[module as usize].first;
                                Flags::callee_of(first + function)
                            } else {
                                0
                            };
                            let flags = Flags::new(stable, callee);
                            let heap = &mut self.vm.heap;
                            heap.set_field(globals, name.symbol, &name.hint, value, flags);
                            charge!(1);
                        }
                        Op::DefineScope {
                            stable,
                            slot,
                            name,
                            function,
                        } => {
                            let scope = drone.frame.scope;
                            let value =
                                self.define(module, scope, &unit.names[name as usize], function);
                            self.vm.scopes[scope as usize].locals[slot as usize] = Local {
                                value,
                                is_static: stable,
                            };
                            charge!(1);
                        }
                        Op::Return { from } => {
                            // Its zero charge comes before it leaves the function.
                            if EDGE && !std::mem::take(&mut drone.skip) {
                                drone.skip = true;
                                pc = at;
                                drone.pending = Pending {
                                    zeros: 1,
                                    ..Pending::default()
                                };
                                leave!(Settle);
                            }
                            drone.skip = false;
                            finish_call!(get!(from));
                        }
                        Op::End => finish_call!(Value::None),
                        Op::Import { site, index } => {
                            match self.import(&mut drone, window, site as usize, index as usize)? {
                                None => {}
                                Some(mut frame) => {
                                    frame.base = end as u32;
                                    frame.iterators = drone.iterators.len() as u32;
                                    // The statement runs again afterwards.
                                    drone.frame.pc = at as u32;
                                    let caller = std::mem::replace(&mut drone.frame, frame);
                                    drone.frames.push(caller);
                                    continue 'frame;
                                }
                            }
                        }
                        Op::Move2 { to, a, b } => {
                            set!(to, get!(a));
                            set!(to + 1, get!(b));
                            pc = at + 2;
                        }
                        Op::Move3 { to, a, b, c } => {
                            set!(to, get!(a));
                            set!(to + 1, get!(b));
                            set!(to + 2, get!(c));
                            pc = at + 3;
                        }
                        Op::ForCount { name, from } => {
                            if !self.ready[builtin::RANGE as usize] {
                                let name = &unit.names[name as usize];
                                let named = self.named(globals, name, builtin::RANGE as usize)?;
                                if matches!(named, Named::Other(..)) {
                                    return abort("rebound range");
                                }
                            }
                            let Some(end) = get!(from).number() else {
                                return abort("error_wrong_args");
                            };
                            let iterator = ValueIterator::range(0.0, end, 1.0)?;
                            drone.iterators.push(iterator);
                            branch!(None, 2_u8, at + 2);
                        }
                        Op::CompareGlobal {
                            op,
                            then_charges,
                            else_charges,
                            name,
                            other,
                            then,
                            otherwise,
                        } => {
                            let (value, _) = load_global!(name & !LEFT);
                            let other = get!(other);
                            let (left, right) = if name & LEFT != 0 {
                                (value, other)
                            } else {
                                (other, value)
                            };
                            let (truth, steps) = self.compare(op, left, right)?;
                            let (units, to) = if truth {
                                (then_charges, then)
                            } else {
                                (else_charges, otherwise)
                            };
                            branch!(Some(i64::from(steps)), units, to);
                        }
                        Op::TestGlobal {
                            then_charges,
                            else_charges,
                            name,
                            then,
                            otherwise,
                        } => {
                            let (value, _) = load_global!(name);
                            let (units, to) = if self.truth(value)? {
                                (then_charges, then)
                            } else {
                                (else_charges, otherwise)
                            };
                            branch!(None, units, to);
                        }
                        Op::IndexGlobal { to, name, key } => {
                            let (object, _) = load_global!(name);
                            pc = at + 2;
                            index!(to, object, key, at + 1);
                        }
                        Op::MoveGlobal2 {
                            to,
                            from,
                            next,
                            other,
                        } => {
                            move_global!(to, from);
                            move_global!(next, other);
                            pc = at + 2;
                        }
                        Op::StoreGlobal2 {
                            name,
                            from,
                            next,
                            other,
                        } => {
                            store_global!(name, from);
                            store_global!(next, other);
                            pc = at + 2;
                        }
                        Op::RepeatFrom { target } => {
                            drone.trail.turns = drone.trail.turns.wrapping_add(1);
                            pc = target as usize;
                            yield_times!(1)
                        }
                        Op::NextAgain { to, body } => {
                            next!(to, at + 1);
                            pc = body as usize;
                        }
                        Op::NextPairAgain {
                            first,
                            second,
                            body,
                        } => {
                            pc = body as usize;
                            next_pair!(first, second, at + 1, body as usize - 1);
                        }
                        Op::Terminate => {
                            let round = turn!(ops);
                            drone.request = Request {
                                code: builtin::TERMINATED,
                                to: 0,
                            };
                            leave!(Request, round);
                        }
                        Op::RootEnd => {
                            let Some(caller) = drone.frames.pop() else {
                                drone.result = Value::None;
                                leave!(Finished);
                            };
                            if let Some(module) = drone.importing.pop()
                                && let Some(Object::Module(module)) = self.vm.heap.get_mut(module)
                            {
                                module.fully_initialized = true;
                            }
                            drone.iterators.truncate(drone.frame.iterators as usize);
                            drone.frame = caller;
                            continue 'frame;
                        }
                    }
                    after!();
                }
            }
            // Drones that are due run up to their next request first.
            if limit == UNKNOWN && self.due != 0 {
                let Some(next) = self.upcoming() else {
                    return Ok(Exit::Idle);
                };
                drone = next;
                if (drone.ops == target) != EDGE {
                    return Ok(Exit::Settle(drone));
                }
            } else {
                if limit == UNKNOWN || limit == NONE {
                    return Ok(Exit::Idle);
                }
                let id = drone_of(limit);
                self.keys.0[id] = NONE;
                drone = self.drones[id].take().expect("requesting drone");
                if self.waiting.drones >> id & 1 != 0 {
                    self.resume(&mut drone, limit);
                }
                if (drone.ops == target) != EDGE {
                    return Ok(Exit::Granted(drone));
                }
                drone.yields = 0;
                limit = GRANTED;
            }
            self.vm.heap.space = drone.space;
            registers = std::mem::take(&mut drone.registers);
            ops = drone.ops;
            yields = drone.yields;
        }
    }
    /// The answer of a request that only the drone's own actions change, or
    /// others' that change the speed or the world itself.
    #[inline(always)]
    fn private(&self, id: usize, code: u16, made: i64) -> Option<Value> {
        let position = || {
            let drone = self.world.drones.get(id)?.as_ref()?;
            Some(drone.position)
        };
        Some(Value::Number(match code {
            builtin::GET_TIME => self.time(made).seconds(),
            builtin::GET_POS_X => f64::from(position()?.x),
            builtin::GET_POS_Y => f64::from(position()?.y),
            builtin::GET_WORLD_SIZE => f64::from(self.world.size.height),
            _ => return None,
        }))
    }
    /// Whether a request only involves the world and its own drone.
    #[inline(always)]
    fn is_plain(code: u16) -> bool {
        !matches!(
            code,
            builtin::PRINT
                | builtin::CLEAR
                | builtin::UNLOCK
                | builtin::LEADERBOARD_RUN
                | builtin::SIMULATE
                | builtin::SET_EXECUTION_SPEED
                | builtin::SET_WORLD_SIZE
                | builtin::SPAWN_DRONE
                | builtin::WAIT_FOR
                | builtin::JUMP
        )
    }
    /// The elements of a pair being unpacked, and whether that costs an
    /// operation.
    #[inline(always)]
    fn pair_of(&self, value: Value) -> Fallible<(Value, Value, bool)> {
        match self.vm.heap.get(value) {
            Some(Object::Tuple(values)) if let Some([first, second]) = values.pair() => {
                Ok((*first, *second, false))
            }
            Some(Object::List(values)) if values.len() == 2 => Ok((values[0], values[1], true)),
            _ => {
                let mut pair = [Value::Null; 2];
                let charge = self.unpack(value, &mut pair)?;
                Ok((pair[0], pair[1], charge))
            }
        }
    }
    fn unpack(&self, value: Value, targets: &mut [Value]) -> Fallible<bool> {
        let heap = &self.vm.heap;
        match heap.get(value) {
            Some(Object::Tuple(values)) if values.len() == targets.len() => {
                targets.copy_from_slice(values);
                Ok(false)
            }
            Some(Object::List(values)) if values.len() == targets.len() => {
                targets.copy_from_slice(values);
                Ok(true)
            }
            _ => {
                if !heap.is_sequence(value) || heap.sequence_count(value)? as usize != targets.len()
                {
                    return abort("cannot unpack");
                }
                targets.copy_from_slice(&heap.materialize(value)?);
                Ok(false)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Finishes in the interpreter.
    Local,
    /// Goes through the scheduler.
    Request,
}
const BUILTIN_KIND: [Kind; ast::BUILTINS.len()] = {
    let mut kinds = [Kind::Request; ast::BUILTINS.len()];
    let local = [
        builtin::RANGE,
        builtin::LEN,
        builtin::ABS,
        builtin::GET_TICK_COUNT,
        builtin::RANDOM,
        builtin::LIST,
        builtin::SET,
        builtin::DICT,
        builtin::STR,
        builtin::QUICK_PRINT,
        builtin::MIN,
        builtin::MAX,
        builtin::APPEND,
        builtin::ADD,
        builtin::REMOVE,
        builtin::INSERT,
        builtin::POP,
    ];
    let mut index = 0;
    while index < local.len() {
        kinds[local[index] as usize] = Kind::Local;
        index += 1;
    }
    kinds
};
