//! Loops over random draws, with the widest vectors the processor has.
//!
//! This is the crate's only unsafe code: loads and stores through references
//! to arrays of the vector's size, a shuffle that the compiler would replace,
//! and calls behind a test for the features they need. Every loop also exists
//! without vectors, and must give the same.
#![allow(unsafe_code)]

/// The draws before a block that the vectors keep. They ignore the first 13.
const KEPT: usize = 2 * BLOCK;
/// Draws that depend only on earlier ones, at least 34 before them.
const BLOCK: usize = 34;

/// Fills `output` with the low bytes of draws that each subtract the draws 34
/// and 55 before it, modulo `i32::MAX`. `last` holds the latest 55 draws,
/// oldest first.
pub fn lagged_draws(last: &mut [i32; 55], output: &mut [u8]) {
    let mut line = [0_i32; KEPT + BLOCK];
    line[KEPT - 55..KEPT].copy_from_slice(last);
    let mut done = 0;
    // All of them, which takes no branches.
    let whole = |all: bool, &draw: &i32| all & (0..i32::MAX).contains(&draw);
    #[cfg(target_arch = "x86_64")]
    if output.len() >= 128 && last.iter().fold(true, whole) {
        let kept = line.first_chunk_mut().expect("kept draws");
        if is_x86_feature_detected!("avx512f") {
            // SAFETY: the processor has the feature.
            done = unsafe { wide::draws_512(kept, output) };
        } else if is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has the feature.
            done = unsafe { wide::draws_256(kept, output) };
        }
    }
    loop {
        let (past, next) = line.split_at_mut(KEPT);
        let next: &mut [i32; BLOCK] = next.try_into().expect("a block");
        // Draws past the end are made too and ignored.
        for (index, next) in next.iter_mut().enumerate() {
            *next = draw(past[KEPT - 55 + index], past[KEPT - 34 + index]);
        }
        let bytes = &mut output[done..];
        for (byte, &mut value) in bytes.iter_mut().zip(next) {
            *byte = value as u8;
        }
        if bytes.len() <= BLOCK {
            let start = KEPT - 55 + bytes.len();
            *last = *line[start..].first_chunk().expect("latest draws");
            return;
        }
        line.copy_within(BLOCK.., 0);
        done += BLOCK;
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

/// How four draws compare: whether, in this order, the second is less than
/// the first, the third than the first, the fourth than the first, the third
/// than the second, the fourth than the second and the fourth than the third.
/// `words` are the bytes that `BufferedCrypto::next_i32` makes them from.
#[inline(always)]
pub fn ranks(words: &[u8; 16]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: every such processor has these instructions, and the array
        // has the vector's size.
        unsafe {
            let maximum = _mm_set1_epi32(i32::MAX);
            let words = _mm_loadu_si128(words.as_ptr().cast());
            let draws = _mm_and_si128(words, maximum);
            // The largest draw becomes the one before it.
            let draws = _mm_add_epi32(draws, _mm_cmpeq_epi32(draws, maximum));
            let earlier = _mm_shuffle_epi32::<0b01_00_00_00>(draws);
            let later = _mm_shuffle_epi32::<0b10_11_10_01>(draws);
            let first = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpgt_epi32(earlier, later)));
            let earlier = _mm_shuffle_epi32::<0b10_01_10_01>(draws);
            let later = _mm_shuffle_epi32::<0b11_11_11_11>(draws);
            let second = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpgt_epi32(earlier, later)));
            (first | (second & 3) << 4) as usize
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain_ranks(words)
}
#[cfg(any(test, not(target_arch = "x86_64")))]
fn plain_ranks(words: &[u8; 16]) -> usize {
    let draw = |index: usize| {
        let word: [u8; 4] = words[4 * index..][..4].try_into().unwrap();
        (u32::from_le_bytes(word) & 0x7fff_ffff).min(0x7fff_fffe)
    };
    let [a, b, c, d] = [0, 1, 2, 3].map(draw);
    let less = |later: u32, earlier: u32| usize::from(later < earlier);
    less(b, a)
        | less(c, a) << 1
        | less(d, a) << 2
        | less(c, b) << 3
        | less(d, b) << 4
        | less(d, c) << 5
}

/// The least draw of each offset of -3 to 3 from the second on.
const LEAST: [i32; 6] = {
    let mut least = [0; 6];
    let mut index = 0;
    while index < 6 {
        least[index] = ((index as u64 + 1) * 0x7fff_ffff).div_ceil(7) as i32;
        index += 1;
    }
    least
};
/// Sixteen draws as part of the choice of a companion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meanings {
    /// `between(-3, 4) + 3 | below(4) << 3` of each draw.
    pub kinds: [u8; 16],
    /// Draws that, with the next one, make an offset of one to three steps.
    pub near: u16,
    /// Draws of another plant than each.
    pub others: [u16; 4],
}
/// What draws mean. The products of a draw below 2^31 - 1 with 7 and 4 over
/// 2^31 - 1 are never close enough to an integer for the original's floating
/// point to round differently.
pub fn meanings(words: &[[u8; 4]], output: &mut Vec<Meanings>) {
    output.clear();
    let (blocks, rest) = words.as_chunks::<16>();
    #[cfg(target_arch = "x86_64")]
    if rest.is_empty() && is_x86_feature_detected!("avx512f") {
        // SAFETY: the processor has the feature.
        unsafe { wide::meanings_512(blocks, output) }
        return;
    }
    plain_meanings(blocks, rest, output);
}
fn plain_meanings(blocks: &[[[u8; 4]; 16]], rest: &[[u8; 4]], output: &mut Vec<Meanings>) {
    let kind_of = |word: [u8; 4]| {
        let draw = (u32::from_le_bytes(word) & 0x7fff_ffff) as i32;
        let draw = draw - i32::from(draw == i32::MAX);
        let mut offset = 0;
        for least in LEAST {
            offset += i32::from(draw >= least);
        }
        (offset | draw >> 29 << 3) as u8
    };
    output.extend(blocks.iter().map(|block| Meanings {
        kinds: block.map(kind_of),
        ..Meanings::default()
    }));
    if !rest.is_empty() {
        // Offset 7 is never near.
        let mut kinds = [7; 16];
        for (kind, word) in kinds.iter_mut().zip(rest) {
            *kind = kind_of(*word);
        }
        output.push(Meanings {
            kinds,
            ..Meanings::default()
        });
    }
    let all = |byte: u64| byte * 0x0101_0101_0101_0101;
    // Eight bytes that are zero or one, as bits.
    let pack = |flags: u64| (flags.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u16;
    // Bytes of up to eight that are not zero, and those of at least four.
    let any = |bytes: u64| (bytes + all(0x7f)) >> 7 & all(1);
    let four = |bytes: u64| (bytes + all(0x7c)) >> 7 & all(1);
    let mut next = 4;
    for meaning in output.iter_mut().rev() {
        let halves = *meaning.kinds.as_chunks::<8>().0.as_array::<2>().unwrap();
        for half in [1, 0] {
            let kinds = u64::from_le_bytes(halves[half]);
            let offsets = kinds & all(7);
            // The distance from 3.
            let far = offsets >> 2 & all(1);
            let steps = (offsets ^ all(3) ^ (far * 7)) + far;
            let sums = steps + (steps >> 8 | next << 56);
            next = steps & 0xff;
            meaning.near |= pack(any(sums) & !four(sums)) << (8 * half);
            let plants = kinds >> 3 & all(3);
            for (own, others) in meaning.others.iter_mut().enumerate() {
                *others |= pack(any(plants ^ all(own as u64))) << (8 * half);
            }
        }
    }
}

/// Which of up to 64 draws are less than `limit` without their top bit.
#[inline]
pub fn below(words: &[[u8; 4]], limit: i32) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx512f") {
        // SAFETY: the processor has the feature.
        return unsafe { wide::below_512(words, limit) };
    }
    plain_below(words, limit)
}
fn plain_below(words: &[[u8; 4]], limit: i32) -> u64 {
    words.iter().rev().fold(0, |bits, word| {
        let value = u32::from_le_bytes(*word) & 0x7fff_ffff;
        bits << 1 | u64::from((value as i32) < limit)
    })
}

/// What `noise` needs to know of three-dimensional OpenSimplex noise.
pub struct Lattice {
    /// For each kind of place, what each of its corners is along x, y and z,
    /// a byte per corner: its offset and one more in two bits, how often it
    /// is squished in two bits, and in the first number a high bit if there
    /// is such a corner. The last kind has none.
    pub corners: [[u64; 3]; 25],
    /// How far a corner is from the base, by those four bits.
    pub deltas: [f64; 16],
    /// The gradients' components along x, y and z.
    pub gradients: [[i8; 64]; 3],
}
/// Noise at eight points: `evaluate3` of a permutation, and of it modulo 24.
/// None where the processor cannot, or for points that take more care.
#[inline]
pub fn noise(
    lattice: &Lattice,
    lookup: &[u8; 2048],
    permutations: [&[u8; 256]; 2],
    points: [&[f64; 8]; 3],
) -> Option<[f64; 8]> {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx512vbmi")
        && is_x86_feature_detected!("avx512bw")
        && is_x86_feature_detected!("avx512dq")
        && is_x86_feature_detected!("avx512f")
    {
        // SAFETY: the processor has the features.
        return unsafe { wide::noise_512(lattice, lookup, permutations, points) };
    }
    None
}

#[cfg(target_arch = "x86_64")]
mod wide {
    use super::{BLOCK, FIRST, KEPT, LEAST, Meanings, SECOND, STEP};
    use std::arch::x86_64::*;

    /// Fills whole blocks of `output` with draws and returns how many it made.
    /// `kept` holds the draws before them.
    ///
    /// Vectors that begin where those of the block before began have the draw
    /// 34 before each in the same lane. So what the next block waits for
    /// first takes no shuffles, and those for the draw 55 before have longer.
    /// The last vector overlaps the one before it.
    #[target_feature(enable = "avx512f")]
    pub fn draws_512(kept: &mut [i32; KEPT], output: &mut [u8]) -> usize {
        const STARTS: [usize; 3] = [0, 16, BLOCK - 16];
        let maximum = _mm512_set1_epi32(i32::MAX);
        let load = |start: usize| {
            let numbers: &[i32; 16] = kept[start..].first_chunk().expect("a vector");
            // SAFETY: the array has the vector's size.
            unsafe { _mm512_loadu_si512(numbers.as_ptr().cast()) }
        };
        let mut older = STARTS.map(load);
        let mut last = STARTS.map(|start| load(BLOCK + start));
        let (blocks, _) = output.as_chunks_mut::<BLOCK>();
        for block in blocks.iter_mut() {
            let lagged = [
                _mm512_alignr_epi32::<13>(older[1], older[0]),
                _mm512_alignr_epi32::<11>(last[0], older[2]),
                _mm512_alignr_epi32::<13>(last[0], older[2]),
            ];
            let mut next = last;
            for index in 0..3 {
                // Of a negative number and its positive counterpart, the
                // latter is smaller without a sign.
                let value = _mm512_sub_epi32(lagged[index], last[index]);
                next[index] = _mm512_min_epu32(value, _mm512_add_epi32(value, maximum));
                let bytes: &mut [u8; 16] = block[STARTS[index]..].first_chunk_mut().unwrap();
                // SAFETY: the bytes take 16 bytes.
                unsafe {
                    _mm_storeu_si128(bytes.as_mut_ptr().cast(), _mm512_cvtepi32_epi8(next[index]))
                }
            }
            (older, last) = (last, next);
        }
        for (half, vectors) in kept
            .as_chunks_mut::<BLOCK>()
            .0
            .iter_mut()
            .zip([older, last])
        {
            for (start, vector) in STARTS.into_iter().zip(vectors) {
                let numbers: &mut [i32; 16] = half[start..].first_chunk_mut().unwrap();
                // SAFETY: the array has the vector's size.
                unsafe { _mm512_storeu_si512(numbers.as_mut_ptr().cast(), vector) }
            }
        }
        blocks.len() * BLOCK
    }
    #[target_feature(enable = "avx2")]
    pub fn draws_256(kept: &mut [i32; KEPT], output: &mut [u8]) -> usize {
        const STARTS: [usize; 5] = [0, 8, 16, 24, BLOCK - 8];
        let maximum = _mm256_set1_epi32(i32::MAX);
        let low = _mm256_set1_epi32(0xff);
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let ends = _mm_set1_epi16(0x0c08);
        let load = |start: usize| {
            let numbers: &[i32; 8] = kept[start..].first_chunk().expect("a vector");
            // SAFETY: the array has the vector's size.
            unsafe { _mm256_loadu_si256(numbers.as_ptr().cast()) }
        };
        let mut older = STARTS.map(load);
        let mut last = STARTS.map(|start| load(BLOCK + start));
        // Lanes 3 to 10, and 5 to 12, of two vectors.
        let three = |a: __m256i, b: __m256i| _mm256_alignr_epi8::<12>(across(a, b), a);
        let five = |a: __m256i, b: __m256i| _mm256_alignr_epi8::<4>(b, across(a, b));
        let (blocks, _) = output.as_chunks_mut::<BLOCK>();
        for block in blocks.iter_mut() {
            let lagged = [
                five(older[1], older[2]),
                five(older[2], older[3]),
                three(older[4], last[0]),
                three(last[0], last[1]),
                five(last[0], last[1]),
            ];
            let mut next = last;
            for index in 0..5 {
                let value = _mm256_sub_epi32(lagged[index], last[index]);
                next[index] = _mm256_min_epu32(value, _mm256_add_epi32(value, maximum));
            }
            let [a, b, c, d, e] = next;
            let [a, b, c, d] = [a, b, c, d].map(|vector| _mm256_and_si256(vector, low));
            let bytes = _mm256_packus_epi16(_mm256_packus_epi32(a, b), _mm256_packus_epi32(c, d));
            let bytes = _mm256_permutevar8x32_epi32(bytes, order);
            let (most, rest) = block.split_first_chunk_mut::<32>().unwrap();
            // SAFETY: the bytes have the vector's size.
            unsafe { _mm256_storeu_si256(most.as_mut_ptr().cast(), bytes) }
            let end = _mm_shuffle_epi8(_mm256_extracti128_si256::<1>(e), ends);
            rest.copy_from_slice(&(_mm_cvtsi128_si32(end) as u16).to_le_bytes());
            (older, last) = (last, next);
        }
        for (half, vectors) in kept
            .as_chunks_mut::<BLOCK>()
            .0
            .iter_mut()
            .zip([older, last])
        {
            for (start, vector) in STARTS.into_iter().zip(vectors) {
                let numbers: &mut [i32; 8] = half[start..].first_chunk_mut().unwrap();
                // SAFETY: the array has the vector's size.
                unsafe { _mm256_storeu_si256(numbers.as_mut_ptr().cast(), vector) }
            }
        }
        blocks.len() * BLOCK
    }
    /// The high half of `a` and the low half of `b`. The compiler would put
    /// slower shuffles in the place of this one and the next.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn across(a: __m256i, b: __m256i) -> __m256i {
        let halves;
        // SAFETY: the instruction only reads and writes these registers.
        unsafe {
            std::arch::asm!(
                "vperm2i128 {}, {}, {}, 0x21",
                out(ymm_reg) halves, in(ymm_reg) a, in(ymm_reg) b,
                options(pure, nomem, nostack, preserves_flags)
            )
        }
        halves
    }

    #[target_feature(enable = "avx512f")]
    pub fn meanings_512(blocks: &[[[u8; 4]; 16]], output: &mut Vec<Meanings>) {
        let every = |number: i32| _mm512_set1_epi32(number);
        let maximum = every(i32::MAX);
        // An eighth of the draws' range holds the least of at most one offset.
        let [a, b, c, d, e, f] = LEAST;
        let least = _mm512_setr_epi32(0, a, b, c, d, e, f, i32::MAX, 0, 0, 0, 0, 0, 0, 0, 0);
        let mut after = every(4);
        output.resize(blocks.len(), Meanings::default());
        for (meaning, block) in output.iter_mut().zip(blocks).rev() {
            // SAFETY: a block has the vector's size.
            let words = unsafe { _mm512_loadu_si512(block.as_ptr().cast()) };
            let draws = _mm512_min_epu32(_mm512_and_si512(words, maximum), every(i32::MAX - 1));
            let eighths = _mm512_srli_epi32::<28>(draws);
            let below = _mm512_cmplt_epi32_mask(draws, _mm512_permutexvar_epi32(eighths, least));
            let offsets = _mm512_mask_sub_epi32(eighths, below, eighths, every(1));
            let plants = _mm512_srli_epi32::<29>(draws);
            let kinds = _mm512_or_si512(offsets, _mm512_slli_epi32::<3>(plants));
            // SAFETY: the kinds take 16 bytes.
            unsafe {
                let place = meaning.kinds.as_mut_ptr().cast();
                _mm_storeu_si128(place, _mm512_cvtepi32_epi8(kinds));
            }
            let steps = _mm512_abs_epi32(_mm512_sub_epi32(offsets, every(3)));
            let sums = _mm512_add_epi32(steps, _mm512_alignr_epi32::<1>(after, steps));
            meaning.near = _mm512_cmplt_epu32_mask(_mm512_sub_epi32(sums, every(1)), every(3));
            after = steps;
            for (own, others) in meaning.others.iter_mut().enumerate() {
                *others = _mm512_cmpneq_epi32_mask(plants, every(own as i32));
            }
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
    #[target_feature(enable = "avx512f")]
    pub fn below_512(words: &[[u8; 4]], limit: i32) -> u64 {
        let (limit, value) = (_mm512_set1_epi32(limit), _mm512_set1_epi32(i32::MAX));
        let mut bits = 0;
        for (index, block) in words.chunks(16).take(4).enumerate() {
            let own = (1_u32 << block.len()).wrapping_sub(1) as u16;
            // SAFETY: only as many words as there are.
            let words = unsafe { _mm512_maskz_loadu_epi32(own, block.as_ptr().cast()) };
            let less = _mm512_mask_cmplt_epi32_mask(own, _mm512_and_si512(words, value), limit);
            bits |= u64::from(less) << (16 * index);
        }
        bits
    }
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vbmi")]
    pub fn noise_512(
        lattice: &super::Lattice,
        lookup: &[u8; 2048],
        permutations: [&[u8; 256]; 2],
        points: [&[f64; 8]; 3],
    ) -> Option<[f64; 8]> {
        // SAFETY: each array has the vector's size.
        let bytes = |bytes: &[u8; 64]| unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) };
        let words = |words: &[u64; 8]| unsafe { _mm512_loadu_si512(words.as_ptr().cast()) };
        let gradients = |bytes: &[i8; 64]| unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) };
        let doubles = |numbers: &[f64; 8]| unsafe { _mm512_loadu_pd(numbers.as_ptr()) };
        let every = |number: f64| _mm512_set1_pd(number);

        // The base of the cell each point is in, and where in it that is.
        let points = points.map(doubles);
        let [x, y, z] = points;
        let stretch = _mm512_mul_pd(_mm512_add_pd(_mm512_add_pd(x, y), z), every(-1.0 / 6.0));
        let stretched = points.map(|along| _mm512_add_pd(along, stretch));
        for along in stretched {
            let far = _mm512_cmp_pd_mask::<_CMP_LT_OQ>(_mm512_abs_pd(along), every(1e9));
            if far != 0xFF {
                return None;
            }
        }
        const DOWN: i32 = _MM_FROUND_TO_NEG_INF | _MM_FROUND_NO_EXC;
        let bases = stretched.map(|along| _mm512_cvttpd_epi32(_mm512_roundscale_pd::<DOWN>(along)));
        let whole = bases.map(|base| _mm512_cvtepi32_pd(base));
        let sum = _mm256_add_epi32(_mm256_add_epi32(bases[0], bases[1]), bases[2]);
        let squish = _mm512_mul_pd(_mm512_cvtepi32_pd(sum), every(1.0 / 3.0));
        let from = |axis: usize| _mm512_sub_pd(points[axis], _mm512_add_pd(whole[axis], squish));
        let from = [from(0), from(1), from(2)];
        let inside = |axis: usize| _mm512_sub_pd(stretched[axis], whole[axis]);
        let [xi, yi, zi] = [inside(0), inside(1), inside(2)];

        // The kind of place that is.
        let sum = _mm512_add_pd(_mm512_add_pd(xi, yi), zi);
        let beyond = |left, right| {
            _mm512_cvttpd_epi32(_mm512_add_pd(_mm512_sub_pd(left, right), every(1.0)))
        };
        let beside = |own| _mm512_cvttpd_epi32(_mm512_add_pd(sum, own));
        let hash = [
            beyond(yi, zi),
            _mm256_slli_epi32::<1>(beyond(xi, yi)),
            _mm256_slli_epi32::<2>(beyond(xi, zi)),
            _mm256_slli_epi32::<3>(_mm512_cvttpd_epi32(sum)),
            _mm256_slli_epi32::<5>(beside(zi)),
            _mm256_slli_epi32::<7>(beside(yi)),
            _mm256_slli_epi32::<9>(beside(xi)),
        ];
        let hash = hash
            .into_iter()
            .reduce(|all, bits| _mm256_or_si256(all, bits))?;
        let mut hashes = [0_u32; 8];
        // SAFETY: the array has the vector's size.
        unsafe { _mm256_storeu_si256(hashes.as_mut_ptr().cast(), hash) }
        let mut corners = [[0_u64; 8]; 3];
        for (lane, hash) in hashes.into_iter().enumerate() {
            let kind = usize::from(*lookup.get(hash as usize)?).min(24);
            for (corners, own) in corners.iter_mut().zip(lattice.corners[kind]) {
                corners[lane] = own;
            }
        }
        // Byte `8 * corner + point` of each.
        const TURNED: [u8; 64] = {
            let mut turned = [0; 64];
            let mut index = 0;
            while index < 64 {
                turned[index] = (index % 8 * 8 + index / 8) as u8;
                index += 1;
            }
            turned
        };
        let turned = bytes(&TURNED);
        let corners =
            [0, 1, 2].map(|axis: usize| _mm512_permutexvar_epi8(turned, words(&corners[axis])));
        let exist = _mm512_movepi8_mask(corners[0]);

        // The gradients at all corners.
        let look = |table: &[u8; 256], index: __m512i| {
            let (parts, _) = table.as_chunks::<64>();
            let low = _mm512_permutex2var_epi8(bytes(&parts[0]), index, bytes(&parts[1]));
            let high = _mm512_permutex2var_epi8(bytes(&parts[2]), index, bytes(&parts[3]));
            _mm512_mask_blend_epi8(_mm512_movepi8_mask(index), low, high)
        };
        let along = |axis: usize| {
            let base = _mm512_cvtepi64_epi8(_mm512_cvtepi32_epi64(bases[axis]));
            let offset = _mm512_and_si512(corners[axis], _mm512_set1_epi8(3));
            let offset = _mm512_sub_epi8(offset, _mm512_set1_epi8(1));
            _mm512_add_epi8(_mm512_broadcastq_epi64(base), offset)
        };
        let place = look(permutations[0], along(0));
        let place = look(permutations[0], _mm512_add_epi8(place, along(1)));
        let place = look(permutations[1], _mm512_add_epi8(place, along(2)));
        let mut slopes = [[[0_i8; 8]; 8]; 3];
        let mut kinds = [[[0_u8; 8]; 8]; 3];
        for axis in 0..3 {
            let slope = _mm512_permutexvar_epi8(place, gradients(&lattice.gradients[axis]));
            // SAFETY: the arrays have the vector's size.
            unsafe {
                _mm512_storeu_si512(slopes[axis].as_mut_ptr().cast(), slope);
                _mm512_storeu_si512(kinds[axis].as_mut_ptr().cast(), corners[axis]);
            }
        }

        let (deltas, _) = lattice.deltas.as_chunks::<8>();
        let deltas = [doubles(&deltas[0]), doubles(&deltas[1])];
        let mut value = _mm512_setzero_pd();
        for corner in 0..8 {
            let delta = |axis: usize| {
                // SAFETY: eight bytes are read from as many.
                let kind = unsafe { _mm_loadl_epi64(kinds[axis][corner].as_ptr().cast()) };
                let kind = _mm512_cvtepu8_epi64(kind);
                let delta = _mm512_permutex2var_pd(deltas[0], kind, deltas[1]);
                _mm512_add_pd(from[axis], delta)
            };
            let slope = |axis: usize| {
                // SAFETY: eight bytes are read from as many.
                let slope = unsafe { _mm_loadl_epi64(slopes[axis][corner].as_ptr().cast()) };
                _mm512_cvtepi32_pd(_mm256_cvtepi8_epi32(slope))
            };
            let [dx, dy, dz] = [delta(0), delta(1), delta(2)];
            let fade = _mm512_sub_pd(every(2.0), _mm512_mul_pd(dx, dx));
            let fade = _mm512_sub_pd(fade, _mm512_mul_pd(dy, dy));
            let fade = _mm512_sub_pd(fade, _mm512_mul_pd(dz, dz));
            let near = _mm512_cmp_pd_mask::<_CMP_GT_OQ>(fade, _mm512_setzero_pd());
            let counts = near & (exist >> (8 * corner)) as u8;
            let part = _mm512_add_pd(
                _mm512_add_pd(_mm512_mul_pd(slope(0), dx), _mm512_mul_pd(slope(1), dy)),
                _mm512_mul_pd(slope(2), dz),
            );
            let fade = _mm512_mul_pd(fade, fade);
            let part = _mm512_mul_pd(_mm512_mul_pd(fade, fade), part);
            value = _mm512_mask_add_pd(value, counts, value, part);
        }
        let mut noise = [0.0; 8];
        // SAFETY: the array has the vector's size.
        unsafe { _mm512_storeu_pd(noise.as_mut_ptr(), _mm512_mul_pd(value, every(1.0 / 103.0))) }
        Some(noise)
    }
    #[target_feature(enable = "avx2")]
    pub fn mix_256(state: &mut u64, blocks: &mut [[[u8; 8]; 4]]) {
        let every = |number: u64| _mm256_set1_epi64x(number as i64);
        let high = every(0xffff_ffff_0000_0000);
        let times = |value: __m256i, factor: u64| {
            let low = _mm256_mul_epu32(value, every(factor));
            // Each half with the other one of the factor.
            let crossed = _mm256_mullo_epi32(value, every(factor.rotate_left(32)));
            let crossed = _mm256_add_epi32(crossed, _mm256_slli_epi64::<32>(crossed));
            _mm256_add_epi64(low, _mm256_and_si256(crossed, high))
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
        let sizes = [
            1, 34, 54, 68, 128, 129, 136, 160, 170, 4095, 4096, 5000, 9999,
        ];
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
                if is_x86_feature_detected!("avx2") && edge != Some(i32::MAX) {
                    let mut kept = [-1; KEPT];
                    kept[KEPT - 55..].copy_from_slice(&start);
                    kept[KEPT - 52] = edge.unwrap_or(start[3]);
                    kept[KEPT - 31] = 0;
                    let mut output = vec![0; count];
                    // SAFETY: the processor has the feature.
                    let done = unsafe { wide::draws_256(&mut kept, &mut output) };
                    assert_eq!(done, count / BLOCK * BLOCK);
                    assert_eq!(output[..done], expected[..done]);
                    let whole = done == count;
                    assert!(!whole || kept[KEPT - 55..] == expected_last);
                }
            }
        }
    }
    #[test]
    fn vectors_rank_draws_alike() {
        let mut state = 3;
        for _ in 0..50_000 {
            // Narrow, and at the top of the range.
            let word = |_| ((mix(&mut state) % 7) as u32).wrapping_sub(3) << (mix(&mut state) & 8);
            let words: [u32; 4] = std::array::from_fn(word);
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            let bytes = bytes.first_chunk().unwrap();
            assert_eq!(ranks(bytes), plain_ranks(bytes), "{words:?}");
        }
    }
    #[test]
    fn draws_mean_what_the_original_makes_of_them() {
        let mut words: Vec<u32> = vec![];
        for parts in [4_u64, 7] {
            for part in 0..=parts {
                let edge = part * 0x7fff_ffff / parts;
                let around = edge.saturating_sub(4)..=(edge + 3).min(0x7fff_ffff);
                words.extend(around.flat_map(|word| [word as u32, word as u32 | 1 << 31]));
            }
        }
        let mut state = 1;
        words.resize_with(65536, || mix(&mut state) as u32);
        let kinds: Vec<_> = words
            .iter()
            .map(|word| {
                let double = crate::streams::BufferedCrypto::double_of(*word);
                let offset = crate::numeric::mono_i32(double * 7.0);
                (offset, crate::numeric::mono_i32(double * 4.0))
            })
            .collect();
        let bytes: Vec<_> = words.iter().map(|word| word.to_le_bytes()).collect();
        for count in [bytes.len(), 1024, 40, 39, 1] {
            let mut output = vec![];
            meanings(&bytes[..count], &mut output);
            let mut plain = vec![];
            let (blocks, rest) = bytes[..count].as_chunks::<16>();
            plain_meanings(blocks, rest, &mut plain);
            assert_eq!(output, plain);
            for (index, &(offset, plant)) in kinds[..count].iter().enumerate() {
                let (meaning, bit) = (&output[index / 16], index % 16);
                assert_eq!(meaning.kinds[bit], (offset | plant << 3) as u8);
                let near = kinds[..count].get(index + 1).is_some_and(|next| {
                    let steps = (offset - 3).abs() + (next.0 - 3).abs();
                    (1..=3).contains(&steps)
                });
                assert_eq!(meaning.near >> bit & 1 != 0, near);
                for own in 0..4 {
                    let other = meaning.others[own as usize] >> bit & 1 != 0;
                    assert_eq!(other, plant != own);
                }
            }
        }
    }
    #[test]
    fn vectors_find_the_same_low_draws() {
        let mut state = 11;
        for count in (0..=64).chain([64; 200]) {
            let limit = 1 << (mix(&mut state) % 31);
            let word = |_| (mix(&mut state) as u32 >> (mix(&mut state) % 31)).to_le_bytes();
            let mut words: Vec<_> = (0..count).map(word).collect();
            words.extend_from_slice(&[(limit as u32).to_le_bytes(), [255; 4]]);
            let words = &words[words.len() - count..];
            assert_eq!(below(words, limit), plain_below(words, limit));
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
