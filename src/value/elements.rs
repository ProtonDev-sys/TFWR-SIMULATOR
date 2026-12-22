//! The elements of lists and tuples. Most have few, which are kept in the
//! object itself: they need no memory of their own, and whoever has the object
//! at hand has them too.
use super::Value;
use std::cell::Cell;

/// So many still fit in a list.
pub(super) const FEW: usize = 6;
const FEW_IN_TUPLE: usize = 5;

/// A count of them. That it can be nothing else leaves room to tell the kinds
/// of elements apart.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Count {
    Zero,
    One,
    Two,
    Three,
    Four,
    Five,
    Six,
}
impl Count {
    #[inline(always)]
    fn new(count: usize) -> Self {
        const COUNTS: [Count; 8] = [
            Count::Zero,
            Count::One,
            Count::Two,
            Count::Three,
            Count::Four,
            Count::Five,
            Count::Six,
            Count::Six,
        ];
        COUNTS[count & 7]
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Few<const MOST: usize> {
    count: Count,
    values: [Value; MOST],
}
impl<const MOST: usize> Few<MOST> {
    const NONE: Self = Self {
        count: Count::Zero,
        values: [Value::Null; MOST],
    };
    #[inline(always)]
    fn new(elements: &[Value]) -> Option<Self> {
        if elements.len() > MOST {
            return None;
        }
        let mut few = Self::NONE;
        few.count = Count::new(elements.len());
        for (place, element) in few.values.iter_mut().zip(elements) {
            *place = *element;
        }
        Some(few)
    }
    #[inline(always)]
    fn elements(&self) -> &[Value] {
        self.values.get(..self.count as usize).unwrap_or_default()
    }
    #[inline(always)]
    fn elements_mut(&mut self) -> &mut [Value] {
        let count = self.count as usize;
        self.values.get_mut(..count).unwrap_or_default()
    }
}

/// The elements of a list.
#[derive(Clone, Debug)]
pub enum Items {
    Few(Few<FEW>),
    Many(Vec<Value>),
}
impl Items {
    pub const NONE: Self = Self::Few(Few::NONE);
    /// None yet, with room for `count`.
    pub fn with_capacity(count: usize) -> Self {
        if count > FEW {
            Self::Many(Vec::with_capacity(count))
        } else {
            Self::NONE
        }
    }
    #[inline]
    pub fn push(&mut self, value: Value) {
        match self {
            Self::Few(few) => {
                let count = few.count as usize;
                if let Some(place) = few.values.get_mut(count) {
                    *place = value;
                    few.count = Count::new(count + 1);
                } else {
                    self.many().push(value);
                }
            }
            Self::Many(values) => values.push(value),
        }
    }
    /// Inserts at `index`, which is at most the count.
    pub fn insert(&mut self, index: usize, value: Value) {
        self.push(value);
        self[index..].rotate_right(1);
    }
    pub fn remove(&mut self, index: usize) -> Value {
        match self {
            Self::Few(few) => {
                let elements = few.elements_mut();
                let value = elements[index];
                elements.copy_within(index + 1.., index);
                few.count = Count::new(few.count as usize - 1);
                value
            }
            Self::Many(values) => values.remove(index),
        }
    }
    pub fn extend(&mut self, values: &[Value]) {
        if let Self::Few(few) = self
            && few.count as usize + values.len() <= FEW
        {
            for value in values {
                self.push(*value);
            }
            return;
        }
        self.many().extend_from_slice(values);
    }
    /// Moves the elements out of the object, with room for more.
    #[cold]
    fn many(&mut self) -> &mut Vec<Value> {
        if let Self::Few(few) = self {
            let mut values = Vec::with_capacity(2 * FEW);
            values.extend_from_slice(few.elements());
            *self = Self::Many(values);
        }
        match self {
            Self::Many(values) => values,
            Self::Few(_) => unreachable!(),
        }
    }
}
impl From<Vec<Value>> for Items {
    #[inline]
    fn from(elements: Vec<Value>) -> Self {
        match Few::new(&elements) {
            Some(few) => Self::Few(few),
            None => Self::Many(elements),
        }
    }
}
impl From<&[Value]> for Items {
    #[inline]
    fn from(elements: &[Value]) -> Self {
        match Few::new(elements) {
            Some(few) => Self::Few(few),
            None => Self::Many(elements.to_vec()),
        }
    }
}
impl std::ops::Deref for Items {
    type Target = [Value];
    #[inline(always)]
    fn deref(&self) -> &[Value] {
        match self {
            Self::Few(few) => few.elements(),
            Self::Many(values) => values,
        }
    }
}
impl std::ops::DerefMut for Items {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        match self {
            Self::Few(few) => few.elements_mut(),
            Self::Many(values) => values,
        }
    }
}

/// What is known of a tuple that was a key, or part of one: what a table asks
/// of it, which a tuple never changes. Tuples in tuples would have to be gone
/// through for it each time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Digest(u64);
impl Digest {
    const NONE: Self = Self(0);
    const KNOWN: u64 = 1 << 63;
    const EQUAL: u64 = 1 << 62;
    /// None if the size is too large to be kept.
    #[inline]
    pub fn new(hash: i32, size: i32, equal: bool) -> Option<Self> {
        let equal = if equal { Self::EQUAL } else { 0 };
        (0..1 << 30)
            .contains(&size)
            .then(|| Self(Self::KNOWN | equal | (size as u64) << 32 | u64::from(hash as u32)))
    }
    #[inline(always)]
    pub fn hash(self) -> i32 {
        self.0 as i32
    }
    #[inline(always)]
    pub fn size(self) -> i32 {
        (self.0 >> 32) as i32 & ((1 << 30) - 1)
    }
    /// Whether the tuple equals itself, as one with a NaN in it does not.
    #[inline(always)]
    pub fn equals_itself(self) -> bool {
        self.0 & Self::EQUAL != 0
    }
}

/// The elements of a tuple.
#[derive(Clone, Debug)]
pub struct Elements {
    held: Held,
    digest: Cell<Digest>,
}
#[derive(Clone, Debug)]
enum Held {
    /// Most tuples are pairs, and always this.
    Pair([Value; 2]),
    Few(Few<FEW_IN_TUPLE>),
    Many(Vec<Value>),
}
impl Elements {
    #[inline(always)]
    fn new(held: Held) -> Self {
        Self {
            held,
            digest: Cell::new(Digest::NONE),
        }
    }
    #[inline(always)]
    pub fn pair(&self) -> Option<&[Value; 2]> {
        match &self.held {
            Held::Pair(pair) => Some(pair),
            _ => None,
        }
    }
    /// Whether they have memory of their own.
    #[inline(always)]
    pub(super) fn apart(&self) -> bool {
        matches!(self.held, Held::Many(_))
    }
    #[inline(always)]
    pub(super) fn digest(&self) -> Option<Digest> {
        Some(self.digest.get()).filter(|digest| *digest != Digest::NONE)
    }
    #[inline(always)]
    pub(super) fn set_digest(&self, digest: Digest) {
        self.digest.set(digest);
    }
}
impl From<[Value; 2]> for Elements {
    #[inline(always)]
    fn from(pair: [Value; 2]) -> Self {
        Self::new(Held::Pair(pair))
    }
}
impl From<Vec<Value>> for Elements {
    #[inline]
    fn from(elements: Vec<Value>) -> Self {
        if elements.len() <= FEW_IN_TUPLE {
            return elements[..].into();
        }
        Self::new(Held::Many(elements))
    }
}
impl From<&[Value]> for Elements {
    #[inline]
    fn from(elements: &[Value]) -> Self {
        Self::new(match *elements {
            [first, second] => Held::Pair([first, second]),
            _ => match Few::new(elements) {
                Some(few) => Held::Few(few),
                None => Held::Many(elements.to_vec()),
            },
        })
    }
}
impl From<Items> for Elements {
    #[inline]
    fn from(items: Items) -> Self {
        match items {
            Items::Few(few) => few.elements().into(),
            Items::Many(elements) => elements.into(),
        }
    }
}
impl From<Elements> for Items {
    fn from(elements: Elements) -> Self {
        match elements.held {
            Held::Many(elements) => elements.into(),
            _ => elements[..].into(),
        }
    }
}
impl std::ops::Deref for Elements {
    type Target = [Value];
    #[inline(always)]
    fn deref(&self) -> &[Value] {
        match &self.held {
            Held::Pair(elements) => elements,
            Held::Few(few) => few.elements(),
            Held::Many(elements) => elements,
        }
    }
}
impl std::ops::DerefMut for Elements {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        self.digest.set(Digest::NONE);
        match &mut self.held {
            Held::Pair(elements) => elements,
            Held::Few(few) => few.elements_mut(),
            Held::Many(elements) => elements,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_do_what_a_vector_does() {
        let mut random = 1_u32;
        let mut next = |bound: usize| {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 8) as usize % bound
        };
        for _ in 0..200 {
            let (mut items, mut known) = (Items::NONE, vec![]);
            for step in 0..40 {
                let value = Value::Number(step as f64);
                match next(6) {
                    0 | 1 => {
                        items.push(value);
                        known.push(value);
                    }
                    2 => {
                        let index = next(known.len() + 1);
                        items.insert(index, value);
                        known.insert(index, value);
                    }
                    3 if !known.is_empty() => {
                        let index = next(known.len());
                        assert_eq!(items.remove(index), known.remove(index));
                    }
                    4 => {
                        let more = vec![value; next(4)];
                        items.extend(&more);
                        known.extend(&more);
                    }
                    _ => {
                        items = Items::from(known.as_slice());
                        assert_eq!(Items::from(known.clone())[..], items[..]);
                        assert_eq!(Elements::from(known.clone())[..], items[..]);
                        assert_eq!(Elements::from(known.as_slice())[..], items[..]);
                        let elements = Elements::from(items.clone());
                        assert_eq!(elements[..], items[..]);
                        assert_eq!(Items::from(elements)[..], items[..]);
                    }
                }
                assert_eq!(items[..], known[..]);
            }
        }
    }
}
