//! Unlock/resource rules shared by the full world and focused compatibility probes.
use crate::{
    assets::{Catalogue, UnlockDef},
    numeric::{floor, mono_i32, round_even},
    stock::Stock,
};
use std::{borrow::Cow, fmt};

fn canonical_key(key: &str) -> Cow<'_, str> {
    if key
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
    {
        Cow::Borrowed(key)
    } else {
        Cow::Owned(crate::case::lower(key, crate::case::Culture::EnGb))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

/// Inject a verified math implementation. No host powf fallback is installed.
pub trait Math: Send + Sync {
    fn pow(&self, value: f64, exponent: f64) -> Result<f64>;
    fn log10(&self, value: f64) -> Result<f64>;
    fn log(&self, _value: f64, _base: f64) -> Result<f64> {
        Err(Error("exact_math_log_unavailable".into()))
    }
    fn pow_single(&self, value: f32, exponent: f32) -> Result<f32> {
        Ok(self.pow(value as f64, exponent as f64)? as f32)
    }
    fn round_significant(&self, value: f64, digits: i32) -> Result<f64> {
        let exponent = mono_i32(floor(self.log10(value.abs())?));
        let unit = self.pow(10.0, exponent.wrapping_sub(digits).wrapping_add(1) as f64)?;
        Ok(round_even(value / unit) * unit)
    }
}

pub struct UnavailableMath;
impl Math for UnavailableMath {
    fn pow(&self, _: f64, _: f64) -> Result<f64> {
        Err(Error("exact_math_pow_unavailable".into()))
    }
    fn log10(&self, _: f64) -> Result<f64> {
        Err(Error("exact_math_log10_unavailable".into()))
    }
}

#[derive(Clone, Debug)]
pub struct Unlocks {
    entries: Vec<(String, i32)>,
    /// Each entry's level as `num` reports it: zero when the DLC its key
    /// belongs to is not installed. Fixed per key, as `installed_dlcs` is.
    effective: Vec<i32>,
    indices: crate::fxhash::FxHashMap<String, usize>,
    /// `num` of each catalogue unlock, indexed by `UnlockDef::id`.
    by_id: Vec<i32>,
    installed_dlcs: u32,
    pub speed_upgrades: i32,
    pub digging_upgrades: i32,
    /// The speed factor at a level, as `max_speed` last worked it out.
    speed: std::cell::Cell<(i32, f64)>,
    /// Static unlock names already proven unlocked; cleared by every change.
    proven: std::cell::RefCell<Vec<(usize, usize)>>,
    /// Incremented by every unlock change.
    pub generation: u64,
}

impl Unlocks {
    pub fn new(installed_dlcs: u32) -> Self {
        Self {
            entries: vec![],
            effective: vec![],
            indices: crate::fxhash::FxHashMap::default(),
            by_id: vec![],
            installed_dlcs,
            speed_upgrades: 0,
            digging_upgrades: 0,
            speed: (0, 1.0).into(),
            proven: Default::default(),
            generation: 0,
        }
    }
    pub fn proven(&self, name: &'static str) -> bool {
        let key = (name.as_ptr() as usize, name.len());
        self.proven.borrow().contains(&key)
    }
    pub fn prove(&self, name: &'static str) {
        self.proven
            .borrow_mut()
            .push((name.as_ptr() as usize, name.len()));
    }
    pub fn entries(&self) -> impl Iterator<Item = (&str, i32)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), *value))
    }
    pub fn raw(&self, key: &str) -> i32 {
        self.indices
            .get(key)
            .map_or(0, |index| self.entries[*index].1)
    }
    pub fn installed_dlcs(&self) -> u32 {
        self.installed_dlcs
    }
    pub fn num(&self, key: &str, _catalogue: &Catalogue) -> i32 {
        self.indices
            .get(key)
            .map_or(0, |index| self.effective[*index])
    }
    /// `num` of the catalogue unlock with this `UnlockDef::id`.
    #[inline]
    pub fn num_id(&self, id: usize) -> i32 {
        self.by_id.get(id).copied().unwrap_or(0)
    }
    pub fn num_definition(&self, definition: &UnlockDef) -> i32 {
        if definition.dlc.allowed(self.installed_dlcs) {
            self.raw(&definition.name)
        } else {
            0
        }
    }
    pub fn is_unlocked(&self, key: &str, catalogue: &Catalogue) -> bool {
        self.num(canonical_key(key).as_ref(), catalogue) > 0
    }
    /// Returns whether the original Unlock method reaches its switch body.
    pub fn set(&mut self, key: &str, level: i32, catalogue: &Catalogue) -> bool {
        let key = canonical_key(key);
        if self.num(key.as_ref(), catalogue) == level {
            return false;
        }
        self.proven.borrow_mut().clear();
        self.generation += 1;
        let speed = key == "speed";
        let mining = key == "mining";
        let effective = if catalogue
            .dlc_for_key(key.as_ref())
            .allowed(self.installed_dlcs)
        {
            level
        } else {
            0
        };
        if let Some(definition) = catalogue.unlocks.get(key.as_ref()) {
            if self.by_id.len() <= definition.id {
                self.by_id.resize(definition.id + 1, 0);
            }
            self.by_id[definition.id] = effective;
        }
        if let Some(index) = self.indices.get(key.as_ref()) {
            self.entries[*index].1 = level;
            self.effective[*index] = effective;
        } else {
            let index = self.entries.len();
            let key = key.into_owned();
            self.entries.push((key.clone(), level));
            self.effective.push(effective);
            self.indices.insert(key, index);
        }
        if speed {
            self.speed_upgrades = level;
        } else if mining {
            self.digging_upgrades = level;
        }
        true
    }
    #[inline]
    pub fn max_speed(&self, power: f64, math: &dyn Math) -> Result<f64> {
        let (level, mut factor) = self.speed.get();
        if level != self.speed_upgrades {
            factor = self.new_speed(math)?;
        }
        if power > 0.0 {
            factor *= 2.0;
        }
        Ok(factor)
    }
    #[cold]
    fn new_speed(&self, math: &dyn Math) -> Result<f64> {
        let factor = math.pow(1.5, self.speed_upgrades as f64)?;
        self.speed.set((self.speed_upgrades, factor));
        Ok(factor)
    }
    pub fn digging_speed(&self, math: &dyn Math, current_game_rules: bool) -> Result<f64> {
        if current_game_rules {
            let upgrades = self.digging_upgrades.saturating_sub(1).max(0);
            Ok(math.pow(1.5, f64::from(upgrades))? * 1.5)
        } else {
            math.pow(1.5, f64::from(self.digging_upgrades))
        }
    }
    pub fn max_drones(&self, catalogue: &Catalogue) -> i32 {
        1_i32.wrapping_shl(self.num("megafarm", catalogue) as u32)
    }
    pub fn cost(
        &self,
        definition: &UnlockDef,
        override_level: i32,
        catalogue: &Catalogue,
        math: &dyn Math,
    ) -> Result<Stock> {
        let level = if override_level >= 0 {
            override_level
        } else {
            self.num(&definition.name, catalogue)
        };
        self.cost_at(definition, level, catalogue.items.len(), math)
    }
    pub fn cost_at(
        &self,
        definition: &UnlockDef,
        level: i32,
        item_count: usize,
        math: &dyn Math,
    ) -> Result<Stock> {
        if level >= definition.max_level {
            return Ok(Stock::empty(item_count));
        }
        if definition.max_level > 1 && level > 0 {
            let count = definition.multi_costs.len() as i32;
            if count < level {
                let base = definition
                    .multi_costs
                    .last()
                    .ok_or_else(|| Error("empty_multi_unlock_cost".into()))?;
                let multiplier = math
                    .pow_single(definition.multi_factor, level.wrapping_sub(count) as f32)?
                    as f64;
                let mut stock = Stock {
                    items: base
                        .amounts
                        .iter()
                        .map(|value| value * multiplier)
                        .collect(),
                };
                let ids: Vec<_> = stock.ids().collect();
                for id in ids {
                    stock.items[id] = math.round_significant(stock.items[id], 3)?;
                }
                stock.truncate();
                return Ok(stock);
            }
            return Ok(Stock {
                items: definition.multi_costs[(level - 1) as usize].amounts.clone(),
            });
        }
        Ok(Stock {
            items: definition.cost.amounts.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_ascii_keys_borrow_and_other_names_use_original_casing() {
        for key in ["", "speed", "get_pos_x", "expand_12", "-1"] {
            assert!(matches!(canonical_key(key), Cow::Borrowed(_)));
            assert_eq!(canonical_key(key), key);
        }
        assert_eq!(canonical_key("SPEED"), "speed");
        for key in ["SPEED", "İ", "ΟΣ", "𐐀"] {
            assert!(matches!(canonical_key(key), Cow::Owned(_)));
            assert_eq!(
                canonical_key(key),
                crate::case::lower(key, crate::case::Culture::EnGb)
            );
        }
    }
}
