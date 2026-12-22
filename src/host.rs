//! Version-bound services used by script code. Culture and numeric formatting
//! are explicit compatibility providers, rather than host-platform defaults.
use crate::{
    assets::Catalogue,
    ast,
    value::{Collation, Heap, Object, Result, Value, ValueError, ValueFormatter},
    vm::Host,
};
use std::sync::Arc;

pub trait NumericFormat {
    fn number(&self, value: f64) -> Result<Vec<u16>>;
    fn general_number(&self, value: f64) -> Result<Vec<u16>>;
}
pub struct UnavailableFormat;
pub struct OriginalFormat;
impl NumericFormat for OriginalFormat {
    fn number(&self, value: f64) -> Result<Vec<u16>> {
        Ok(crate::format::nice(value).encode_utf16().collect())
    }
    fn general_number(&self, value: f64) -> Result<Vec<u16>> {
        Ok(crate::format::general(value).encode_utf16().collect())
    }
}
impl NumericFormat for UnavailableFormat {
    fn number(&self, _: f64) -> Result<Vec<u16>> {
        Err(ValueError::new("unsupported_numeric_format"))
    }
    fn general_number(&self, _: f64) -> Result<Vec<u16>> {
        Err(ValueError::new("unsupported_numeric_format"))
    }
}
pub struct UnavailableCollation;
impl Collation for UnavailableCollation {
    fn compare(&self, _: &[u16], _: &[u16]) -> Result<i32> {
        Err(ValueError::new("unsupported_mono_collation"))
    }
}
pub struct OriginalCollation {
    pub culture: crate::case::Culture,
}
impl Collation for OriginalCollation {
    fn compare(&self, left: &[u16], right: &[u16]) -> Result<i32> {
        Ok(crate::collation::compare_utf16(left, right, self.culture))
    }
}

pub struct Services {
    #[cfg(feature = "ordinary-farm")]
    pub(crate) controller_events: crate::live::events::ControllerEvents,
    pub catalogue: Arc<Catalogue>,
    pub collation: Box<dyn Collation>,
    pub formatting: Box<dyn NumericFormat>,
    pub output: Vec<Vec<u16>>,
}
impl Services {
    pub fn new(
        catalogue: Arc<Catalogue>,
        collation: Box<dyn Collation>,
        formatting: Box<dyn NumericFormat>,
    ) -> Self {
        Self {
            catalogue,
            collation,
            formatting,
            output: vec![],
            #[cfg(feature = "ordinary-farm")]
            controller_events: Default::default(),
        }
    }
    pub fn resource_name(&self, category: u8, index: u32) -> Result<&str> {
        let index = index as usize;
        let name = match category {
            0 => self
                .catalogue
                .items
                .get(index)
                .map(|definition| definition.name.as_str()),
            1 => self.catalogue.entity_order.get(index).map(String::as_str),
            2 => self.catalogue.ground_order.get(index).map(String::as_str),
            3 => self.catalogue.unlock_order.get(index).map(String::as_str),
            4 => self.catalogue.board_order.get(index).map(String::as_str),
            5 => self.catalogue.hat_order.get(index).map(String::as_str),
            _ => None,
        };
        name.ok_or_else(|| ValueError::new("error_invalid_resource_handle"))
    }
}
impl Collation for Services {
    fn compare(&self, left: &[u16], right: &[u16]) -> Result<i32> {
        self.collation.compare(left, right)
    }
}
impl ValueFormatter for Services {
    fn number(&self, value: f64) -> Result<Vec<u16>> {
        self.formatting.number(value)
    }
    fn general_number(&self, value: f64) -> Result<Vec<u16>> {
        self.formatting.general_number(value)
    }
    fn resource(&self, category: u8, index: u32) -> Result<Vec<u16>> {
        let name = self.resource_name(category, index)?;
        let mut units: Vec<_> = name.encode_utf16().collect();
        for index in 0..units.len() {
            if index == 0 || units[index - 1] == 95 {
                units[index] = crate::case::upper_unit(units[index], crate::case::Culture::EnGb);
            }
        }
        let mut result: Vec<_> = ast::BAGS[category as usize].encode_utf16().collect();
        result.push(46);
        result.extend(units);
        Ok(result)
    }
}
impl Host for Services {
    #[cfg(feature = "ordinary-farm")]
    fn achievement(&mut self, key: &str) -> Result<()> {
        self.controller_events.emit(
            || serde_json::json!({"kind":"achievement","key":key}),
            false,
        );
        Ok(())
    }
    fn resource_value(&self, bag: &str, name: &str, heap: &mut Heap) -> Result<Value> {
        let category = ast::BAGS
            .iter()
            .position(|candidate| *candidate == bag)
            .ok_or_else(|| ValueError::new("error_invalid_const"))? as u8;
        let index = match category {
            0 => self
                .catalogue
                .items
                .iter()
                .position(|definition| definition.name == name),
            1 => self
                .catalogue
                .entity_order
                .iter()
                .position(|candidate| candidate == name),
            2 => self
                .catalogue
                .ground_order
                .iter()
                .position(|candidate| candidate == name),
            3 => self
                .catalogue
                .unlock_order
                .iter()
                .position(|candidate| candidate == name),
            4 => self
                .catalogue
                .board_order
                .iter()
                .position(|candidate| candidate == name),
            5 => self
                .catalogue
                .hat_order
                .iter()
                .position(|candidate| candidate == name),
            _ => None,
        }
        .ok_or_else(|| ValueError::new("error_invalid_const"))?;
        if category == 2 {
            return Ok(heap.ground(index as u32, 0, name));
        }
        Ok(Value::Resource(category, index as u32))
    }
    fn constant_bag(&self, name: &str, heap: &mut Heap) -> Result<Value> {
        let category = ast::BAGS
            .iter()
            .position(|candidate| *candidate == name)
            .ok_or_else(|| ValueError::new("error_invalid_const"))? as u8;
        let fields = heap.new_store();
        let hidden = if category == 5 {
            Some(heap.new_store())
        } else {
            None
        };
        let count = match category {
            0 => self.catalogue.items.len(),
            1 => self.catalogue.entity_order.len(),
            2 => self.catalogue.ground_order.len(),
            3 => self.catalogue.unlock_order.len(),
            4 => self.catalogue.board_order.len(),
            5 => self.catalogue.hat_order.len(),
            _ => unreachable!(),
        };
        for index in 0..count {
            let key = self.resource_name(category, index as u32)?;
            if category == 0 && !self.catalogue.items[index].enabled
                || category == 3 && !self.catalogue.unlocks[key].enabled
            {
                continue;
            }
            let target = if category == 5 && self.catalogue.hats[key].hidden {
                hidden.unwrap()
            } else {
                fields
            };
            let value = if category == 2 {
                heap.ground(index as u32, 0, key)
            } else {
                Value::Resource(category, index as u32)
            };
            heap.store_set(target, key.into(), value, true);
        }
        Ok(heap.alloc(Object::Bag {
            name: name.into(),
            fields,
            hidden,
        }))
    }
    fn pow(&self, left: f64, right: f64) -> Result<f64> {
        Ok(crate::exact_math::pow(left, right))
    }
    fn lines(&self) -> usize {
        self.output.len()
    }
    fn output(&mut self, text: &[u16]) -> Result<()> {
        self.output.push(text.to_vec());
        Ok(())
    }
    fn unlock_max_level(&self, index: u32) -> Result<i32> {
        let name = self.resource_name(3, index)?;
        Ok(self.catalogue.unlocks[name].max_level)
    }
}
