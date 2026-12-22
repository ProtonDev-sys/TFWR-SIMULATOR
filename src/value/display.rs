use super::*;
use std::collections::HashSet;

pub trait ValueFormatter {
    fn number(&self, value: f64) -> Result<Vec<u16>>;
    fn general_number(&self, value: f64) -> Result<Vec<u16>>;
    fn resource(&self, category: u8, index: u32) -> Result<Vec<u16>>;
}

impl Heap {
    pub fn graph_shape(&self, value: Value) -> Result<String> {
        self.graph_at(value, &mut HashMap::new())
    }
    fn graph_at(&self, value: Value, seen: &mut HashMap<ObjId, usize>) -> Result<String> {
        if self.is_string(value) {
            let units = self.text_units(value).unwrap();
            return Ok(format!(
                "S{}",
                if units.is_empty() {
                    "-".into()
                } else {
                    units
                        .iter()
                        .map(|unit| format!("{unit:04X}"))
                        .collect::<String>()
                }
            ));
        }
        Ok(match value.kind() {
            Is::Null => "Q".into(),
            Is::None => "Z".into(),
            Is::Number(number) => format!("N{:016X}", number.to_bits()),
            Is::Bool(value) => format!("B{}", u8::from(value)),
            Is::Direction(direction) => format!("D{direction}"),
            Is::Unassigned => "U".into(),
            Is::Resource { category, index } => format!("A{category}:{index}"),
            Is::Ground { index, .. } => format!("A2:{index}"),
            Is::Object(id) => {
                match self.get(value).unwrap() {
                    Object::Range(range) => {
                        let (a, b, c) = range.parameters();
                        return Ok(format!(
                            "R{:016X}:{:016X}:{:016X}",
                            a.to_bits(),
                            b.to_bits(),
                            c.to_bits()
                        ));
                    }
                    Object::Function(function) => {
                        return Ok(format!(
                            "F{}",
                            function
                                .name
                                .encode_utf16()
                                .map(|unit| format!("{unit:04X}"))
                                .collect::<String>()
                        ));
                    }
                    Object::Drone(drone) => {
                        return Ok(format!("H{}:{}", drone.id, drone.generation));
                    }
                    Object::Bag { name, .. } => {
                        return Ok(format!(
                            "C{}",
                            name.encode_utf16()
                                .map(|unit| format!("{unit:04X}"))
                                .collect::<String>()
                        ));
                    }
                    _ => (),
                }
                if let Some(index) = seen.get(&id) {
                    return Ok(format!("@{index}"));
                }
                let index = seen.len();
                seen.insert(id, index);
                match self.get(value).unwrap() {
                    object @ (Object::List(_) | Object::Tuple(_) | Object::Sequence(_)) => {
                        let values = object.elements().unwrap_or_default();
                        let kind = match object {
                            Object::List(_) => "L",
                            Object::Tuple(_) => "T",
                            _ => "I",
                        };
                        let children = values
                            .iter()
                            .map(|value| self.graph_at(*value, seen))
                            .collect::<Result<Vec<_>>>()?;
                        format!("{kind}{index}[{}]", children.join(","))
                    }
                    Object::Dict(table) | Object::Set(table) => {
                        let mut children = vec![];
                        for entry in table.entries.iter().flatten() {
                            let key = self.graph_at(entry.key, seen)?;
                            children.push(if table.is_set {
                                key
                            } else {
                                format!("{key}:{}", self.graph_at(entry.value, seen)?)
                            });
                        }
                        format!(
                            "{}{index}[{}]",
                            if table.is_set { "E" } else { "M" },
                            children.join(",")
                        )
                    }
                    Object::Module(module) => {
                        let mut children = vec![];
                        for binding in self.store(module.fields).fields() {
                            children.push(format!(
                                "{}:{}:{}",
                                self.symbol_name(binding.symbol)
                                    .encode_utf16()
                                    .map(|unit| format!("{unit:04X}"))
                                    .collect::<String>(),
                                self.graph_at(binding.value, seen)?,
                                u8::from(binding.is_static)
                            ));
                        }
                        format!("O{index}[{}]", children.join(","))
                    }
                    Object::Bag { name, .. } => format!(
                        "C{}",
                        name.encode_utf16()
                            .map(|unit| format!("{unit:04X}"))
                            .collect::<String>()
                    ),
                    _ => unreachable!(),
                }
            }
            Is::Char(_) => unreachable!(),
        })
    }
    pub fn nice_string(&self, value: Value, formatter: &impl ValueFormatter) -> Result<Vec<u16>> {
        self.nice_at(value, formatter, 0, false, &mut HashSet::new())
    }
    fn nice_at(
        &self,
        value: Value,
        formatter: &impl ValueFormatter,
        depth: usize,
        sequence_element: bool,
        seen: &mut HashSet<ObjId>,
    ) -> Result<Vec<u16>> {
        if depth > 100 {
            return Ok(vec![]);
        }
        if let Some(id) = value.object()
            && seen.contains(&id)
        {
            return Ok("...".encode_utf16().collect());
        }
        if self.is_string(value) {
            let mut text = self.text_units(value).unwrap();
            if sequence_element {
                text.insert(0, 39);
                text.push(39);
            }
            return Ok(text);
        }
        let simple = match value.kind() {
            Is::Null | Is::None => "None".into(),
            Is::Unassigned => "PyUnassigned".into(),
            Is::Bool(value) => {
                if value {
                    "True".into()
                } else {
                    "False".into()
                }
            }
            Is::Number(value) => return formatter.number(value),
            Is::Direction(value) => ["North", "East", "South", "West"]
                .get(value as usize)
                .unwrap_or(&"")
                .to_string(),
            Is::Resource { category, index } => return formatter.resource(category, index),
            Is::Ground { index, .. } => return formatter.resource(2, index),
            Is::Object(id) => match self.get(value).unwrap() {
                object @ (Object::List(_) | Object::Tuple(_)) => {
                    let values = object.elements().unwrap_or_default();
                    let list = matches!(object, Object::List(_));
                    if list {
                        seen.insert(id);
                    }
                    let (mut output, close) =
                        (vec![if list { 91 } else { 40 }], if list { 93 } else { 41 });
                    for (index, item) in values.iter().enumerate() {
                        if index > 0 {
                            output.push(44);
                        }
                        output.extend(self.nice_at(*item, formatter, depth + 1, true, seen)?);
                    }
                    output.push(close);
                    return Ok(output);
                }
                Object::Dict(table) | Object::Set(table) => {
                    let dict = !table.is_set;
                    if dict {
                        seen.insert(id);
                    }
                    let mut output = vec![123];
                    let mut first = true;
                    for entry in table.entries.iter().flatten() {
                        if !first {
                            output.push(44);
                        }
                        first = false;
                        output.extend(self.nice_at(entry.key, formatter, depth + 1, true, seen)?);
                        if dict {
                            output.push(58);
                            output.extend(self.nice_at(
                                entry.value,
                                formatter,
                                depth + 1,
                                true,
                                seen,
                            )?);
                        }
                    }
                    output.push(125);
                    return Ok(output);
                }
                Object::Range(range) => {
                    let (start, end, step) = range.parameters();
                    let mut text: Vec<u16> = "range(".encode_utf16().collect();
                    text.extend(formatter.general_number(start)?);
                    text.push(44);
                    text.extend(formatter.general_number(end)?);
                    if step != 1.0 {
                        text.push(44);
                        text.extend(formatter.general_number(step)?);
                    }
                    text.push(41);
                    return Ok(text);
                }
                Object::Bag { name, .. } => name.clone(),
                Object::Function(function) => function.name.to_string(),
                Object::Module(module) => format!("<Module {}>", module.name),
                Object::Drone(drone) => format!("<drone {}>", drone.generation),
                Object::Sequence(_) => "InternalPySequence".into(),
                Object::Text(_) => unreachable!(),
            },
            Is::Char(_) => unreachable!(),
        };
        Ok(simple.encode_utf16().collect())
    }
}
