//! The random streams' two loops, with the widest vectors the processor has.
//!
//! This is the crate's only unsafe code: loads and stores through references
//! to arrays of the vector's size, and calls behind a test for the features
//! they need. Both loops also exist without vectors, and must give the same.
#![allow(unsafe_code)]

/// Fills `output` with the low bytes of draws that each subtract the draws 34
/// and 55 before it, modulo `i32::MAX`. `last` holds the latest 55 draws,
/// oldest first.
pub fn lagged_draws(last: &mut [i32; 55], output: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    let output = if output.len() >= 128 && last.iter().all(|&draw| (0..i32::MAX).contains(&draw)) {
        // A few draws first: the vectors hold the latest 64.
        let mut line = [0; 64];
        line[..55].copy_from_slice(last);
        for index in 55..64 {
            line[index] = draw(line[index - 55], line[index - 34]);
            output[index - 55] = line[index] as u8;
        }
        let (blocks, _) = output[9..].as_chunks_mut::<32>();
        let done = if is_x86_feature_detected!("avx512f") {
            // SAFETY: the processor has the feature.
            unsafe { wide::draws_512(&mut line, blocks) }
            true
        } else if is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has the feature.
            unsafe { wide::draws_256(&mut line, blocks) }
            true
        } else {
            false
        };
        if done {
            let count = 9 + blocks.len() * 32;
            last.copy_from_slice(&line[9..]);
            &mut output[count..]
        } else {
            output
        }
    } else {
        output
    };
    const BLOCK: usize = 4096;
    let mut history = [0_i32; 55 + BLOCK + 32];
    for chunk in output.chunks_mut(BLOCK) {
        let count = chunk.len();
        history[..55].copy_from_slice(last);
        // Blocks of 32 depend only on earlier blocks. Whole blocks past the
        // end are computed too and ignored.
        let mut index = 55;
        while index < 55 + count {
            let (past, current) = history.split_at_mut(index);
            let older: &[i32; 32] = past[index - 55..index - 23].try_into().unwrap();
            let pairs: &[i32; 32] = past[index - 34..index - 2].try_into().unwrap();
            let current: &mut [i32; 32] = (&mut current[..32]).try_into().unwrap();
            for lane in 0..32 {
                current[lane] = draw(older[lane], pairs[lane]);
            }
            index += 32;
        }
        for (byte, &value) in chunk.iter_mut().zip(&history[55..55 + count]) {
            *byte = value as u8;
        }
        last.copy_from_slice(&history[count..count + 55]);
    }
}
#[inline(always)]
fn draw(older: i32, pair: i32) -> i32 {
    let value = older.wrapping_sub(pair);
    let value = value - i32::from(value == i32::MAX);
    value.wrapping_add((value >> 31) & i32::MAX)
}

const STEP: u64 = 0x9e37_79b9_7f4a_7c15;
const FIRST: u64 = 0xbf58_476d_1ce4_e5b9;
const SECOND: u64 = 0x94d0_49bb_1331_11eb;
/// The next number of a SplitMix64 stream.
#[inline(always)]
pub fn mix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(STEP);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(FIRST);
    value = (value ^ (value >> 27)).wrapping_mul(SECOND);
    value ^ (value >> 31)
}
/// Combines `words` with the stream's next numbers.
pub fn mix_words(state: &mut u64, words: &mut [[u8; 8]]) {
    #[cfg(target_arch = "x86_64")]
    let words = if words.len() >= 16 {
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512dq") {
            let (blocks, rest) = words.as_chunks_mut::<8>();
            // SAFETY: the processor has the features.
            unsafe { wide::mix_512(state, blocks) }
            rest
        } else if is_x86_feature_detected!("avx2") {
            let (blocks, rest) = words.as_chunks_mut::<4>();
            // SAFETY: the processor has the feature.
            unsafe { wide::mix_256(state, blocks) }
            rest
        } else {
            words
        }
    } else {
        words
    };
    for word in words {
        *word = (u64::from_le_bytes(*word) ^ mix(state)).to_le_bytes();
    }
}

#[cfg(target_arch = "x86_64")]
mod wide {
    use super::{FIRST, SECOND, STEP};
    use std::arch::x86_64::*;

    /// In each block, draw `n` needs the draws 55 and 34 before it. Taking
    /// them from registers instead of the memory just written is what makes
    /// this fast.
    #[target_feature(enable = "avx512f")]
    pub fn draws_512(line: &mut [i32; 64], blocks: &mut [[u8; 32]]) {
        // SAFETY: 64 numbers are four vectors, and a block is two halves.
        let vectors = unsafe { &mut *line.as_mut_ptr().cast::<[[i32; 16]; 4]>() };
        let load = |numbers: &[i32; 16]| unsafe { _mm512_loadu_si512(numbers.as_ptr().cast()) };
        let [mut a, mut b, mut c, mut d] = [0, 1, 2, 3].map(|index| load(&vectors[index]));
        let maximum = _mm512_set1_epi32(i32::MAX);
        for block in blocks {
            let first = _mm512_sub_epi32(
                _mm512_alignr_epi32::<9>(b, a),
                _mm512_alignr_epi32::<14>(c, b),
            );
            let second = _mm512_sub_epi32(
                _mm512_alignr_epi32::<9>(c, b),
                _mm512_alignr_epi32::<14>(d, c),
            );
            // Of a negative number and its positive counterpart, the latter
            // is smaller without a sign.
            let first = _mm512_min_epu32(first, _mm512_add_epi32(first, maximum));
            let second = _mm512_min_epu32(second, _mm512_add_epi32(second, maximum));
            let (low, high) = block.split_at_mut(16);
            // SAFETY: each half takes 16 bytes.
            unsafe {
                _mm_storeu_si128(low.as_mut_ptr().cast(), _mm512_cvtepi32_epi8(first));
                _mm_storeu_si128(high.as_mut_ptr().cast(), _mm512_cvtepi32_epi8(second));
            }
            (a, b, c, d) = (c, d, first, second);
        }
        for (numbers, vector) in vectors.iter_mut().zip([a, b, c, d]) {
            // SAFETY: the array has the vector's size.
            unsafe { _mm512_storeu_si512(numbers.as_mut_ptr().cast(), vector) }
        }
    }
    #[target_feature(enable = "avx2")]
    pub fn draws_256(line: &mut [i32; 64], blocks: &mut [[u8; 32]]) {
        // SAFETY: 64 numbers are eight vectors.
        let vectors = unsafe { &mut *line.as_mut_ptr().cast::<[[i32; 8]; 8]>() };
        let load = |numbers: &[i32; 8]| unsafe { _mm256_loadu_si256(numbers.as_ptr().cast()) };
        let mut v = [0, 1, 2, 3, 4, 5, 6, 7].map(|index| load(&vectors[index]));
        let maximum = _mm256_set1_epi32(i32::MAX);
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        for block in blocks {
            // Lanes 1 to 8, and 6 to 13, of two vectors.
            let one = |low: __m256i, high: __m256i| {
                _mm256_alignr_epi8::<4>(_mm256_permute2x128_si256::<0x21>(low, high), low)
            };
            let six = |low: __m256i, high: __m256i| {
                _mm256_alignr_epi8::<8>(high, _mm256_permute2x128_si256::<0x21>(low, high))
            };
            let mut next = [maximum; 4];
            for lane in 0..4 {
                let older = one(v[1 + lane], v[2 + lane]);
                let pair = six(v[3 + lane], v[4 + lane]);
                let value = _mm256_sub_epi32(older, pair);
                next[lane] = _mm256_min_epu32(value, _mm256_add_epi32(value, maximum));
            }
            let mask = _mm256_set1_epi32(0xff);
            let [a, b, c, d] = next.map(|vector| _mm256_and_si256(vector, mask));
            let bytes = _mm256_packus_epi16(_mm256_packus_epi32(a, b), _mm256_packus_epi32(c, d));
            let bytes = _mm256_permutevar8x32_epi32(bytes, order);
            // SAFETY: a block has the vector's size.
            unsafe { _mm256_storeu_si256(block.as_mut_ptr().cast(), bytes) }
            v = [v[4], v[5], v[6], v[7], next[0], next[1], next[2], next[3]];
        }
        for (numbers, vector) in vectors.iter_mut().zip(v) {
            // SAFETY: the array has the vector's size.
            unsafe { _mm256_storeu_si256(numbers.as_mut_ptr().cast(), vector) }
        }
    }

    #[target_feature(enable = "avx512f,avx512dq")]
    pub fn mix_512(state: &mut u64, blocks: &mut [[[u8; 8]; 8]]) {
        let every = |number: u64| _mm512_set1_epi64(number as i64);
        let steps = _mm512_setr_epi64(1, 2, 3, 4, 5, 6, 7, 8);
        let mut states = _mm512_add_epi64(every(*state), _mm512_mullo_epi64(steps, every(STEP)));
        let (first, second) = (every(FIRST), every(SECOND));
        let stride = every(STEP.wrapping_mul(8));
        for block in blocks.iter_mut() {
            let mut value = states;
            value = _mm512_xor_si512(value, _mm512_srli_epi64::<30>(value));
            value = _mm512_mullo_epi64(value, first);
            value = _mm512_xor_si512(value, _mm512_srli_epi64::<27>(value));
            value = _mm512_mullo_epi64(value, second);
            value = _mm512_xor_si512(value, _mm512_srli_epi64::<31>(value));
            let place = block.as_mut_ptr();
            // SAFETY: a block has the vector's size.
            unsafe {
                let words = _mm512_loadu_si512(place.cast());
                _mm512_storeu_si512(place.cast(), _mm512_xor_si512(words, value));
            }
            states = _mm512_add_epi64(states, stride);
        }
        *state = state.wrapping_add(STEP.wrapping_mul(8 * blocks.len() as u64));
    }
    #[target_feature(enable = "avx2")]
    pub fn mix_256(state: &mut u64, blocks: &mut [[[u8; 8]; 4]]) {
        let every = |number: u64| _mm256_set1_epi64x(number as i64);
        let times = |value: __m256i, factor: u64| {
            let low = _mm256_mul_epu32(value, every(factor));
            let crossed = _mm256_add_epi64(
                _mm256_mul_epu32(_mm256_srli_epi64::<32>(value), every(factor)),
                _mm256_mul_epu32(value, every(factor >> 32)),
            );
            _mm256_add_epi64(low, _mm256_slli_epi64::<32>(crossed))
        };
        let step = |count: u64| STEP.wrapping_mul(count) as i64;
        let mut states = _mm256_add_epi64(
            every(*state),
            _mm256_setr_epi64x(step(1), step(2), step(3), step(4)),
        );
        let stride = every(STEP.wrapping_mul(4));
        for block in blocks.iter_mut() {
            let mut value = states;
            value = _mm256_xor_si256(value, _mm256_srli_epi64::<30>(value));
            value = times(value, FIRST);
            value = _mm256_xor_si256(value, _mm256_srli_epi64::<27>(value));
            value = times(value, SECOND);
            value = _mm256_xor_si256(value, _mm256_srli_epi64::<31>(value));
            let place = block.as_mut_ptr();
            // SAFETY: a block has the vector's size.
            unsafe {
                let words = _mm256_loadu_si256(place.cast());
                _mm256_storeu_si256(place.cast(), _mm256_xor_si256(words, value));
            }
            states = _mm256_add_epi64(states, stride);
        }
        *state = state.wrapping_add(STEP.wrapping_mul(4 * blocks.len() as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plain_draws(last: &mut [i32; 55], count: usize) -> Vec<u8> {
        let mut line = last.to_vec();
        for index in 55..55 + count {
            line.push(draw(line[index - 55], line[index - 34]));
        }
        last.copy_from_slice(&line[count..]);
        line[55..].iter().map(|&value| value as u8).collect()
    }
    #[test]
    fn vectors_draw_what_single_steps_draw() {
        let mut state = 7;
        let start: [i32; 55] =
            std::array::from_fn(|_| (mix(&mut state) % (i32::MAX as u64 - 1)) as i32);
        let sizes = [1, 54, 128, 129, 159, 160, 161, 4095, 4096, 5000, 9999];
        for count in sizes {
            for edge in [None, Some(0), Some(i32::MAX - 1), Some(i32::MAX)] {
                let mut last = start;
                last[3] = edge.unwrap_or(last[3]);
                last[24] = 0;
                let mut expected_last = last;
                let expected = plain_draws(&mut expected_last, count);
                let mut output = vec![0; count];
                lagged_draws(&mut last, &mut output);
                assert_eq!((output, last), (expected.clone(), expected_last));
                #[cfg(target_arch = "x86_64")]
                if is_x86_feature_detected!("avx2") && count >= 128 && edge != Some(i32::MAX) {
                    let mut line = [0; 64];
                    line[..55].copy_from_slice(&start);
                    line[3] = edge.unwrap_or(line[3]);
                    line[24] = 0;
                    for index in 55..64 {
                        line[index] = draw(line[index - 55], line[index - 34]);
                    }
                    let mut output = vec![[0; 32]; (count - 9) / 32];
                    // SAFETY: the processor has the feature.
                    unsafe { wide::draws_256(&mut line, &mut output) }
                    assert_eq!(output.as_flattened(), &expected[9..9 + output.len() * 32]);
                }
            }
        }
    }
    #[test]
    fn vectors_mix_what_single_steps_mix() {
        for count in [0, 1, 15, 16, 17, 31, 64, 1023] {
            let words: Vec<[u8; 8]> = (0..count as u64).map(|word| word.to_le_bytes()).collect();
            let mut expected_state = u64::MAX - 5;
            let expected: Vec<[u8; 8]> = words
                .iter()
                .map(|word| (u64::from_le_bytes(*word) ^ mix(&mut expected_state)).to_le_bytes())
                .collect();
            let (mut state, mut mixed) = (u64::MAX - 5, words.clone());
            mix_words(&mut state, &mut mixed);
            assert_eq!((state, &mixed), (expected_state, &expected));
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                let (mut state, mut mixed) = (u64::MAX - 5, words);
                let (blocks, _) = mixed.as_chunks_mut::<4>();
                let whole = blocks.len() * 4;
                // SAFETY: the processor has the feature.
                unsafe { wide::mix_256(&mut state, blocks) }
                assert_eq!(mixed[..whole], expected[..whole]);
            }
        }
    }
}
