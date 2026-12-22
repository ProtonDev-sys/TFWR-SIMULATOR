//! Fast indexing for private namespace names. Script dictionaries and sets keep
//! their original game hashes; namespace enumeration uses the ordered fields.
use std::hash::Hasher;

#[derive(Clone, Debug)]
pub(super) struct NameHasher(u64);

impl Default for NameHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for NameHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Whole-word mixing avoids a dependent multiply for every character.
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.0 = (self.0 ^ u64::from_le_bytes(*chunk))
                .rotate_left(23)
                .wrapping_mul(0x9e37_79b1_85eb_ca87);
        }
        for byte in remainder {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
}

/// Interned namespace symbols are dense integers; one multiply spreads them.
#[derive(Clone, Debug, Default)]
pub(super) struct SymbolHasher(u64);

impl Hasher for SymbolHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = u64::from(value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

#[cfg(test)]
mod tests {
    use crate::value::{Heap, Value};

    #[test]
    fn names_keep_borrowed_lookup_updates_and_insertion_order() {
        let mut heap = Heap::new();
        let store = heap.new_store();
        let names: Vec<_> = (0..2048)
            .map(|index| format!("prefix_{index}_\u{03b1}\u{1f680}"))
            .collect();
        for (index, name) in names.iter().enumerate() {
            heap.store_set(store, name.clone(), Value::Number(index as f64), false);
        }
        for (index, name) in names.iter().enumerate().rev() {
            assert_eq!(
                heap.store_get(store, name),
                Some((Value::Number(index as f64), false))
            );
            heap.store_set(store, name.clone(), Value::Bool(true), true);
        }
        for (binding, expected) in heap.store(store).fields().zip(&names) {
            assert_eq!(heap.symbol_name(binding.symbol), expected);
            assert_eq!(
                heap.store_get(store, expected.as_str()),
                Some((Value::Bool(true), true))
            );
        }
        assert!(heap.store_get(store, "missing").is_none());
    }
}
