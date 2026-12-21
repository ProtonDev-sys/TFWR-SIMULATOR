use super::*;
use ast::builtin;

fn length(arguments: &[Value], expected: usize) -> Result<()> {
    if arguments.len() == expected {
        Ok(())
    } else {
        Err(ValueError::new("error_wrong_number_args"))
    }
}
fn number(value: &Value) -> Result<f64> {
    value
        .number()
        .ok_or_else(|| ValueError::new("error_wrong_args"))
}

impl Vm {
    pub(super) fn builtin(
        &mut self,
        thread: &mut Thread,
        code: u16,
        mut arguments: Vec<Value>,
        host: &mut impl Host,
    ) -> Result<f64> {
        let name = ast::BUILTINS[code as usize];
        if code == builtin::TAP {
            self.validate_request(code, &mut arguments, host)?;
            if let Some(operations) = host.tap_charge(thread.drone_id)? {
                // Native tap leaves its evaluated InternalPySequence in the
                // accumulator; even an empty sequence is observable in str/UI.
                thread.recycle_arguments(arguments);
                return Ok(operations);
            }
        }
        let result = match code {
            builtin::GET_TICK_COUNT => {
                if !arguments.is_empty() {
                    return Err(ValueError::new("error_expected_no_args"));
                }
                value::Costed {
                    value: Value::Number(thread.op_count - thread.start_ops),
                    steps: 0,
                }
            }
            builtin::RANDOM => {
                if !arguments.is_empty() {
                    return Err(ValueError::new("error_expected_no_args"));
                }
                value::Costed {
                    value: Value::Number(host.script_random(thread)?),
                    steps: 1,
                }
            }
            builtin::PRINT => {
                let text = self.joined(&arguments, host)?;
                let text = self.heap.text(text);
                thread.request = Some(Request {
                    name,
                    code,
                    arguments: vec![text],
                });
                return Ok(0.0);
            }
            _ => {
                if let Some(result) = self.compute(code, &arguments, host)? {
                    thread.active.value = result.value;
                    thread.recycle_arguments(arguments);
                    return Ok(f64::from(result.steps));
                }
                if code == builtin::SIMULATE && !thread.is_main {
                    return Err(ValueError::new(
                        "simulate can only be called from the main execution",
                    ));
                }
                self.validate_request(code, &mut arguments, host)?;
                thread.request = Some(Request {
                    name,
                    code,
                    arguments,
                });
                return Ok(0.0);
            }
        };
        thread.active.value = result.value;
        thread.recycle_arguments(arguments);
        Ok(f64::from(result.steps))
    }
    /// The printed text of a `print` or `quick_print` call.
    pub(super) fn joined(&self, arguments: &[Value], host: &impl Host) -> Result<Vec<u16>> {
        let mut text = vec![];
        for (index, value) in arguments.iter().enumerate() {
            if index > 0 {
                text.push(32);
            }
            text.extend(self.heap.nice_string(*value, host)?);
        }
        Ok(text)
    }
    /// Builtins that touch neither the calling drone nor the world. None for
    /// any other builtin.
    pub(super) fn compute(
        &mut self,
        code: u16,
        arguments: &[Value],
        host: &mut impl Host,
    ) -> Result<Option<value::Costed>> {
        Ok(Some(match code {
            builtin::RANGE => {
                let (start, end, step) = match arguments {
                    [end] => (0.0, number(end)?, 1.0),
                    [start, end] => (number(start)?, number(end)?, 1.0),
                    [start, end, step] => (number(start)?, number(end)?, number(step)?),
                    _ => return Err(ValueError::new("error_wrong_number_args")),
                };
                value::Costed {
                    value: self.heap.range(start, end, step)?,
                    steps: 1,
                }
            }
            builtin::LEN => {
                if arguments.first().is_some_and(|value| {
                    matches!(
                        self.heap.get(*value),
                        Some(Object::List(_) | Object::Dict(_) | Object::Set(_))
                    )
                }) {
                    value::Costed {
                        value: Value::Number(f64::from(self.heap.count(arguments[0])?)),
                        steps: 1,
                    }
                } else {
                    length(arguments, 1)?;
                    if !self.heap.is_sequence(arguments[0]) {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                    value::Costed {
                        value: Value::Number(f64::from(self.heap.count(arguments[0])?)),
                        steps: 1,
                    }
                }
            }
            builtin::ABS => {
                length(arguments, 1)?;
                value::Costed {
                    value: Value::Number(number(&arguments[0])?.abs()),
                    steps: 1,
                }
            }
            builtin::LIST | builtin::SET | builtin::DICT => {
                if arguments.len() > 1 {
                    return Err(ValueError::new("error_wrong_number_args"));
                }
                let input = arguments.first().copied();
                match code {
                    builtin::LIST => self.heap.list_constructor(input)?,
                    builtin::SET => self.heap.set_constructor(input)?,
                    _ => self.heap.dict_constructor(input)?,
                }
            }
            builtin::STR => {
                if arguments.len() > 1 {
                    return Err(ValueError::new("error_wrong_number_args"));
                }
                let units = if let Some(value) = arguments.first() {
                    if matches!(*value, Value::Null) {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                    self.heap.nice_string(*value, host)?
                } else {
                    vec![]
                };
                value::Costed {
                    value: self.heap.text(units),
                    steps: 1,
                }
            }
            builtin::QUICK_PRINT => {
                let text = self.joined(arguments, host)?;
                host.output(&text)?;
                value::Costed {
                    value: Value::None,
                    steps: 0,
                }
            }
            builtin::MIN | builtin::MAX => {
                let key = if code == builtin::MAX {
                    "error_wrong_use_of_max"
                } else {
                    "error_wrong_use_of_min"
                };
                if arguments.is_empty() {
                    return Err(ValueError::new(key));
                }
                if arguments.len() == 1
                    && let Some(value::Object::Range(range)) = self.heap.get(arguments[0])
                    && let Some((value, steps)) = range.bounded_extremum(code == builtin::MAX)
                {
                    return Ok(Some(value::Costed {
                        value: Value::Number(value),
                        steps,
                    }));
                }
                let mut iterator = if arguments.len() == 1 {
                    Some(
                        self.heap
                            .iterator(arguments[0])
                            .map_err(|_| ValueError::new("error_wrong_args"))?,
                    )
                } else {
                    None
                };
                let first = if let Some(iterator) = iterator.as_mut() {
                    self.heap
                        .next(iterator)?
                        .ok_or_else(|| ValueError::new(key))?
                } else {
                    arguments[0]
                };
                let mut best = first;
                let mut steps = 0;
                let mut next = Some(first);
                let mut index = 1;
                while let Some(value) = next {
                    let ordering = self.heap.compare_with(value, best, &mut steps, host)?;
                    if (code == builtin::MAX && ordering > 0)
                        || (code == builtin::MIN && ordering < 0)
                    {
                        best = value;
                    }
                    next = if let Some(iterator) = iterator.as_mut() {
                        self.heap.next(iterator)?
                    } else {
                        let value = arguments.get(index).copied();
                        index += 1;
                        value
                    };
                }
                value::Costed {
                    value: best,
                    steps: steps.max(1),
                }
            }
            builtin::APPEND => {
                length(arguments, 2)?;
                self.heap.append(arguments[0], arguments[1])?
            }
            builtin::ADD => {
                length(arguments, 2)?;
                self.heap.add(arguments[0], arguments[1])?
            }
            builtin::REMOVE => {
                if !arguments.first().is_some_and(|value| {
                    matches!(
                        self.heap.get(*value),
                        Some(Object::List(_) | Object::Set(_))
                    )
                }) {
                    return Err(ValueError::new("error_remove_on_non_list_or_set"));
                }
                length(arguments, 2)?;
                self.heap.remove(arguments[0], arguments[1])?
            }
            builtin::INSERT => {
                length(arguments, 3)?;
                let index = arguments[1]
                    .number()
                    .ok_or_else(|| ValueError::new("error_wrong_args"))?;
                self.heap.insert(arguments[0], index, arguments[2])?
            }
            builtin::POP => {
                if !arguments.first().is_some_and(|value| {
                    matches!(
                        self.heap.get(*value),
                        Some(Object::List(_) | Object::Dict(_))
                    )
                }) {
                    return Err(ValueError::new("error_pop_on_non_dict_or_list"));
                }
                if matches!(self.heap.get(arguments[0]), Some(Object::List(_))) {
                    if arguments.len() > 1 {
                        length(arguments, 2)?;
                    }
                    self.heap.pop(arguments[0], arguments.get(1).copied())?
                } else {
                    length(arguments, 2)?;
                    self.heap.pop(arguments[0], Some(arguments[1]))?
                }
            }
            _ => return Ok(None),
        }))
    }
    pub(super) fn validate_request(
        &self,
        code: u16,
        arguments: &mut Vec<Value>,
        host: &impl Host,
    ) -> Result<()> {
        let resource = |value: Value, category: u8| {
            value
                .resource()
                .is_some_and(|(actual, _)| actual == category)
        };
        let direction = |value: Value| matches!(value.kind(), Is::Direction(_));
        match code {
            builtin::HARVEST
            | builtin::CAN_HARVEST
            | builtin::TILL
            | builtin::GET_POS_X
            | builtin::GET_POS_Y
            | builtin::GET_WORLD_SIZE
            | builtin::GET_TIME
            | builtin::GET_WATER
            | builtin::DO_A_FLIP
            | builtin::CLEAR
            | builtin::GET_COMPANION
            | builtin::NUM_DRONES
            | builtin::MAX_DRONES
            | builtin::PET_THE_PIGGY
            | builtin::TAP
            | builtin::DIG
            | builtin::GET_HOVER => {
                if !arguments.is_empty() {
                    return Err(ValueError::new("error_expected_no_args"));
                }
            }
            builtin::GET_POS_Z
            | builtin::GET_ENTITY_TYPE
            | builtin::GET_GROUND_TYPE
            | builtin::MEASURE => {
                if arguments.is_empty() || (arguments.len() == 1 && arguments[0] == Value::None) {
                    arguments.clear();
                } else {
                    length(arguments, 1)?;
                    if !direction(arguments[0]) {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                }
            }
            builtin::GET_HARDNESS | builtin::GET_STABILITY => {
                if !arguments.is_empty() {
                    length(arguments, 1)?;
                    if !direction(arguments[0]) {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                }
            }
            builtin::SWAP
            | builtin::MOVE
            | builtin::CAN_MOVE
            | builtin::PUSH
            | builtin::CAN_PUSH => {
                length(arguments, 1)?;
                if !direction(arguments[0]) {
                    return Err(ValueError::new("error_wrong_args"));
                }
            }
            builtin::PLANT
            | builtin::NUM_ITEMS
            | builtin::CHANGE_HAT
            | builtin::UNLOCK
            | builtin::PLACE
            | builtin::JUMP => {
                length(arguments, 1)?;
                let category = match code {
                    builtin::PLANT => 1,
                    builtin::NUM_ITEMS => 0,
                    builtin::CHANGE_HAT => 5,
                    builtin::UNLOCK | builtin::JUMP => 3,
                    _ => 2,
                };
                if !resource(arguments[0], category) {
                    return Err(ValueError::new("error_wrong_args"));
                }
            }
            builtin::SET_EXECUTION_SPEED | builtin::SET_WORLD_SIZE | builtin::HOVER => {
                length(arguments, 1)?;
                number(&arguments[0])?;
            }
            builtin::USE_ITEM => {
                if arguments.len() == 1 {
                    arguments.push(Value::Number(1.0));
                }
                length(arguments, 2)?;
                if !resource(arguments[0], 0) || arguments[1].number().is_none() {
                    return Err(ValueError::new("error_wrong_args"));
                }
                let number = crate::numeric::mono_i32(arguments[1].number().unwrap());
                if number < 1 {
                    return Err(ValueError::new("error_negative_use_item"));
                }
                arguments[1] = Value::Number(number as f64);
            }
            builtin::GET_COST => {
                if arguments.first().is_some_and(|value| resource(*value, 3)) {
                    length(arguments, if arguments.len() == 1 { 1 } else { 2 })?;
                    if arguments.len() == 2 && arguments[1].number().is_none() {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                } else {
                    length(arguments, 1)?;
                    if !resource(arguments[0], 1) {
                        return Err(ValueError::new("error_wrong_args"));
                    }
                }
            }
            builtin::NUM_UNLOCKED => {
                length(arguments, 1)?;
                if !matches!(
                    arguments[0].kind(),
                    Is::Resource {
                        category: 0 | 1 | 3 | 5,
                        ..
                    }
                ) {
                    return Err(ValueError::new("error_wrong_args"));
                }
            }
            builtin::SPAWN_DRONE => {
                if arguments.is_empty() {
                    return Err(ValueError::new("error_wrong_number_args"));
                }
                let Some(Object::Function(function)) = self.heap.get(arguments[0]) else {
                    return Err(ValueError::new("error_wrong_args"));
                };
                if matches!(function.implementation, Implementation::Builtin { .. }) {
                    return Err(ValueError::new("error_spawn_drone_builtin"));
                }
            }
            builtin::WAIT_FOR | builtin::HAS_FINISHED => {
                length(arguments, 1)?;
                if !matches!(self.heap.get(arguments[0]), Some(Object::Drone(_))) {
                    return Err(ValueError::new("error_wrong_args"));
                }
            }
            builtin::PROSPECT_IRON | builtin::PROSPECT_QUARTZ => length(arguments, 0)?,
            builtin::LEADERBOARD_RUN => {
                length(arguments, 3)?;
                if !resource(arguments[0], 4)
                    || !self.heap.is_string(arguments[1])
                    || arguments[2].number().is_none()
                {
                    return Err(ValueError::new("error_wrong_args"));
                }
            }
            builtin::SIMULATE => {
                length(arguments, 6)?;
                if !self.heap.is_string(arguments[0])
                    || self.heap.iterator(arguments[1]).is_err()
                    || !matches!(self.heap.get(arguments[2]), Some(Object::Dict(_)))
                    || !matches!(self.heap.get(arguments[3]), Some(Object::Dict(_)))
                    || arguments[4].number().is_none()
                    || arguments[5].number().is_none()
                {
                    return Err(ValueError::new("error_wrong_args"));
                }
                let mut iterator = self.heap.iterator(arguments[1])?;
                let dict = matches!(self.heap.get(arguments[1]), Some(Object::Dict(_)));
                while let Some(value) = self.heap.next(&mut iterator)? {
                    if dict {
                        let Is::Resource { category: 3, index } = value.kind() else {
                            return Err(ValueError::new("error_invalid_sim_unlocks"));
                        };
                        let _max = host.unlock_max_level(index)?;
                        let amount = self
                            .heap
                            .dict_get(arguments[1], value)?
                            .and_then(Value::number)
                            .ok_or_else(|| ValueError::new("error_invalid_sim_unlocks"))?;
                        let _ = amount;
                    } else if resource(value, 3) {
                    } else if let Some(Object::Tuple(values)) = self.heap.get(value) {
                        if values.len() != 2 {
                            return Err(ValueError::new("error_invalid_sim_unlocks"));
                        }
                        let Is::Resource { category: 3, index } = values[0].kind() else {
                            return Err(ValueError::new("error_invalid_sim_unlocks"));
                        };
                        let max = host.unlock_max_level(index)?;
                        if !values[1]
                            .number()
                            .is_some_and(|amount| amount >= 1.0 && amount <= max as f64)
                        {
                            return Err(ValueError::new("error_invalid_sim_unlocks"));
                        }
                    } else {
                        return Err(ValueError::new("error_invalid_sim_unlocks"));
                    }
                }
                let mut iterator = self.heap.iterator(arguments[2])?;
                while let Some(key) = self.heap.next(&mut iterator)? {
                    if !resource(key, 0)
                        || self
                            .heap
                            .dict_get(arguments[2], key)?
                            .and_then(Value::number)
                            .is_none()
                    {
                        return Err(ValueError::new("error_invalid_sim_items"));
                    }
                }
                let mut iterator = self.heap.iterator(arguments[3])?;
                while let Some(key) = self.heap.next(&mut iterator)? {
                    if !self.heap.is_string(key)
                        || self.heap.dict_get(arguments[3], key)? == Some(Value::Null)
                    {
                        return Err(ValueError::new("error_invalid_sim_globals"));
                    }
                }
            }
            _ => return Err(ValueError::new("unsupported_builtin")),
        }
        Ok(())
    }
}
