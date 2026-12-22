//! Names of grounds and hats as numbers. Every cell, tile and drone has one,
//! and they are copied and compared on every step.
use std::{fmt, sync::RwLock};

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Name(u16);

macro_rules! known {
    ($($constant:ident $text:literal)*) => {
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        enum Number { NONE, $($constant),* }
        const KNOWN: &[&str] = &["", $($text),*];
        impl Name {
            /// No name at all.
            pub const NONE: Self = Self(Number::NONE as u16);
            $(pub const $constant: Self = Self(Number::$constant as u16);)*
        }
    };
}
known! {
    ALL "all"
    BASALT "basalt"
    BEDROCK "bedrock"
    BLOCK_BLUE "block_blue"
    BLOCK_GREEN "block_green"
    BLOCK_RED "block_red"
    CLAY "clay"
    DIRT "dirt"
    DRY_RICE_TERRACE "dry_rice_terrace"
    DYNAMITE "dynamite"
    GRASSLAND "grassland"
    IRON "iron"
    LIMESTONE "limestone"
    MUSHROOM "mushroom"
    PETRIFIED_PUMPKIN "petrified_pumpkin"
    QUARTZ "quartz"
    RICE_TERRACE "rice_terrace"
    ROCK "rock"
    SAND "sand"
    SOIL "soil"
    SOOT "soot"
    TREASURE_GOAL "treasure_goal"
    TREASURE_MAP "treasure_map"
    TREASURE_PATH "treasure_path"
    DINOSAUR_HAT "dinosaur_hat"
    EXPLOSIVE_DRILL "explosive_drill"
    MINING_HAT "mining_hat"
    STRAW_HAT "straw_hat"
}
/// Names the code does not mention, in the order they were first seen.
static OTHERS: RwLock<Vec<&str>> = RwLock::new(Vec::new());

impl Name {
    pub fn new(text: &str) -> Self {
        let find = |names: &[&str]| names.iter().position(|name| *name == text);
        let other = |index: usize| Self((KNOWN.len() + index) as u16);
        if let Some(index) = find(KNOWN) {
            return Self(index as u16);
        }
        if let Some(index) = find(&OTHERS.read().expect("names")) {
            return other(index);
        }
        let mut others = OTHERS.write().expect("names");
        let index = find(&others).unwrap_or_else(|| {
            assert!(KNOWN.len() + others.len() < usize::from(u16::MAX));
            others.push(Box::leak(text.into()));
            others.len() - 1
        });
        other(index)
    }
    pub fn as_str(self) -> &'static str {
        let index = self.index();
        match KNOWN.get(index) {
            Some(name) => name,
            None => OTHERS.read().expect("names")[index - KNOWN.len()],
        }
    }
    /// The name, if there is one.
    pub fn get(self) -> Option<&'static str> {
        (self != Self::NONE).then(|| self.as_str())
    }
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}
impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}
impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Things looked up by their name's number.
#[derive(Clone, Debug)]
pub struct ByName<T>(Vec<Option<T>>);
impl<T> Default for ByName<T> {
    fn default() -> Self {
        Self(vec![])
    }
}
impl<T> ByName<T> {
    pub fn insert(&mut self, name: Name, value: T) {
        if self.0.len() <= name.index() {
            self.0.resize_with(name.index() + 1, || None);
        }
        self.0[name.index()] = Some(value);
    }
    #[inline]
    pub fn get(&self, name: Name) -> Option<&T> {
        self.0.get(name.index())?.as_ref()
    }
}

/// A set of names. The first ones, which are all that the code mentions, are
/// bits of a number.
#[derive(Clone, Debug, Default)]
pub struct Names {
    first: u64,
    others: Vec<Name>,
}
impl Names {
    #[inline]
    pub fn contains(&self, name: Name) -> bool {
        match name.index() {
            index @ ..64 => self.first >> index & 1 != 0,
            _ => self.others.contains(&name),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.first == 0 && self.others.is_empty()
    }
}
impl FromIterator<Name> for Names {
    fn from_iter<I: IntoIterator<Item = Name>>(names: I) -> Self {
        let mut set = Self::default();
        for name in names {
            match name.index() {
                index @ ..64 => set.first |= 1 << index,
                _ => set.others.push(name),
            }
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_hold_their_names() {
        let others: Vec<_> = (0..80)
            .map(|index| Name::new(&format!("a name of sets {index}")))
            .collect();
        let known = [Name::SOIL, Name::STRAW_HAT];
        let every_other = others.iter().copied().step_by(2);
        let set: Names = known.into_iter().chain(every_other).collect();
        assert!(known.into_iter().all(|name| set.contains(name)));
        assert!(!set.contains(Name::NONE) && !set.contains(Name::GRASSLAND));
        for (index, name) in others.into_iter().enumerate() {
            assert_eq!(set.contains(name), index % 2 == 0);
        }
        assert!(!set.is_empty() && Names::default().is_empty());
    }

    #[test]
    fn names_keep_their_text_and_number() {
        assert_eq!(Name::new("soil"), Name::SOIL);
        assert_eq!(Name::new(""), Name::NONE);
        assert_eq!(Name::NONE.get(), None);
        assert_eq!(Name::STRAW_HAT.as_str(), "straw_hat");
        let first = Name::new("a ground of tests");
        let second = Name::new("another ground of tests");
        assert_ne!(first, second);
        assert_eq!(Name::new("a ground of tests"), first);
        assert_eq!(second.get(), Some("another ground of tests"));
    }
}
