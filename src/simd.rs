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

/// Rounds towards zero. Anything that does not fit is the least number.
#[inline(always)]
pub fn truncate_i64(value: f64) -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: every such processor has these instructions.
        unsafe { _mm_cvttsd_si64(_mm_set_sd(value)) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain_truncate_i64(value)
}
/// Rounds towards zero. Anything that does not fit is the least number.
#[inline(always)]
pub fn truncate_i32(value: f64) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: every such processor has these instructions.
        unsafe { _mm_cvttsd_si32(_mm_set_sd(value)) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain_truncate_i32(value)
}
#[cfg(any(test, not(target_arch = "x86_64")))]
fn plain_truncate_i64(value: f64) -> i64 {
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
        i64::MIN
    } else {
        value as i64
    }
}
#[cfg(any(test, not(target_arch = "x86_64")))]
fn plain_truncate_i32(value: f64) -> i32 {
    if !(-2_147_483_648.0..2_147_483_648.0).contains(&value) {
        i32::MIN
    } else {
        value as i32
    }
}

/// How four draws compare: whether, in this order, the second is less than
/// the first, the third than the first, the fourth than the first, the third
/// than the second, the fourth than the second and the fourth than the third.
/// `words` are the bytes that `BufferedCrypto::next_i32` makes each four from.
pub fn ranks(words: &[[u8; 16]], output: &mut [u8]) {
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx512f") {
        // SAFETY: the processor has the feature.
        done = unsafe { wide::ranks_512(words, output) };
    } else if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has the feature.
        done = unsafe { wide::ranks_256(words, output) };
    }
    for (rank, words) in output[done..].iter_mut().zip(&words[done..]) {
        *rank = rank_of(words);
    }
}
#[inline(always)]
fn rank_of(words: &[u8; 16]) -> u8 {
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
            (first | (second & 3) << 4) as u8
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain_rank(words)
}
#[cfg(any(test, not(target_arch = "x86_64")))]
fn plain_rank(words: &[u8; 16]) -> u8 {
    let draw = |index: usize| {
        let word: [u8; 4] = words[4 * index..][..4].try_into().unwrap();
        (u32::from_le_bytes(word) & 0x7fff_ffff).min(0x7fff_fffe)
    };
    let [a, b, c, d] = [0, 1, 2, 3].map(draw);
    let less = |later: u32, earlier: u32| u8::from(later < earlier);
    less(b, a)
        | less(c, a) << 1
        | less(d, a) << 2
        | less(c, b) << 3
        | less(d, b) << 4
        | less(d, c) << 5
}

/// The draw before the least one of each offset of -3 to 3.
const UNDER: [i32; 7] = {
    let mut under = [-1; 7];
    let mut index = 1;
    while index < 7 {
        under[index] = (index as u64 * 0x7fff_ffff).div_ceil(7) as i32 - 1;
        index += 1;
    }
    under
};
/// What a draw means as part of the choice of a companion: `between(-3, 4) + 3
/// | below(4) << 3`. The products of a draw below 2^31 - 1 with 7 and 4 over
/// 2^31 - 1 are never close enough to an integer for the original's floating
/// point to round differently, and 2^31 - 1 means what the draw before does.
#[inline(always)]
pub fn kind(word: u32) -> u8 {
    let draw = (word & 0x7fff_ffff) as i32;
    let mut offset = -1;
    for under in UNDER {
        offset += i32::from(draw > under);
    }
    (offset | draw >> 29 << 3) as u8
}
/// Kinds of no draws after the others, so that whole vectors can be read. As
/// an offset they are never near.
pub const PADDING: usize = 64;
/// The kinds of all draws.
pub fn kinds(words: &[[u8; 4]], output: &mut Vec<u8>) {
    output.clear();
    output.resize(words.len() + PADDING, 7);
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx512f") {
        // SAFETY: the processor has the feature.
        done = unsafe { wide::kinds_512(words, output) };
    } else if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has the feature.
        done = unsafe { wide::kinds_256(words, output) };
    }
    for (own, word) in output[done..].iter_mut().zip(&words[done..]) {
        *own = kind(u32::from_le_bytes(*word));
    }
}
/// A bit for each of `kinds`, with padding: whether it makes an offset of one
/// to three steps with the next one.
pub fn near(kinds: &[u8], output: &mut Vec<u8>) {
    output.clear();
    output.resize(kinds.len() / 8, 0);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has the feature.
        return unsafe { wide::near_256(kinds, output) };
    }
    plain_near(kinds, output);
}
/// A bit for each of `kinds`, with padding: whether it is another plant.
pub fn others(kinds: &[u8], own: usize, output: &mut Vec<u8>) {
    output.clear();
    output.resize(kinds.len() / 8, 0);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has the feature.
        return unsafe { wide::others_256(kinds, own, output) };
    }
    plain_others(kinds, own, output);
}
const fn all(byte: u64) -> u64 {
    byte * 0x0101_0101_0101_0101
}
/// The top bits of eight bytes.
fn tops(bytes: u64) -> u8 {
    ((bytes >> 7 & all(1)).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}
fn plain_near(kinds: &[u8], output: &mut [u8]) {
    let steps = |kinds: &[u8; 8]| {
        let offsets = u64::from_le_bytes(*kinds) & all(7);
        // The distance from 3.
        let far = offsets >> 2 & all(1);
        (offsets ^ all(3) ^ (far * 7)) + far
    };
    let (kinds, _) = kinds.as_chunks::<8>();
    for (bits, pair) in output.iter_mut().zip(kinds.windows(2)) {
        let own = steps(&pair[0]);
        let sums = own + (own >> 8 | steps(&pair[1]) << 56);
        // At least one, and not four.
        *bits = tops((sums + all(0x7f)) & !(sums + all(0x7c)));
    }
}
fn plain_others(kinds: &[u8], own: usize, output: &mut [u8]) {
    for (bits, kinds) in output.iter_mut().zip(kinds.as_chunks::<8>().0) {
        let plants = u64::from_le_bytes(*kinds) >> 3 & all(3);
        *bits = tops((plants ^ all(own as u64)) + all(0x7f));
    }
}

/// For the bits of four draws in the maps of `near` and `others`, and each
/// place before them, the place after them and, from bit 4 on, how many
/// choices end between. The place is 0 or 1 when an offset begins at the next
/// draw or the one after it, and 2 or 3 when a plant does.
const RUNS: [[u8; 4]; 256] = {
    let mut runs = [[0; 4]; 256];
    let mut index = 0;
    while index < 256 * 4 {
        let (near, others) = (index / 4 % 16, index / 4 / 16);
        let mut at = index % 2;
        let mut plant = index / 2 % 2;
        let mut ends = 0;
        while at < 4 {
            if plant == 0 {
                plant = near >> at & 1;
                at += 2;
            } else {
                plant = 1 - (others >> at & 1);
                ends += 1 - plant;
                at += 1;
            }
        }
        runs[index / 4][index % 4] = (at - 4 + 2 * plant + 16 * ends) as u8;
        index += 1;
    }
    runs
};
/// The indices into `RUNS` of 64 draws: those of the first four, the third
/// four and so on, and those of the others.
#[inline(always)]
fn runs(near: [u8; 8], others: [u8; 8]) -> [u64; 2] {
    let (near, others) = (u64::from_le_bytes(near), u64::from_le_bytes(others));
    let low = all(0x0f);
    [
        near & low | (others & low) << 4,
        near >> 4 & low | others & !low,
    ]
}
/// Follows `left` choices from a place (see `RUNS`) through groups of 16
/// draws, of which each takes four bytes of `near` and `others` at a time,
/// while a group cannot end all of them. Returns how many groups that is, the
/// place after them and how many choices are left.
pub fn follow(
    near: &[[u8; 8]],
    others: &[[u8; 8]],
    place: usize,
    left: usize,
) -> (usize, usize, usize) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has the feature.
        return unsafe { wide::follow_128(near, others, place, left) };
    }
    plain_follow(near, others, place, left)
}
/// The most choices that can end in a group.
const ENDS: usize = 6;
fn plain_follow(
    near: &[[u8; 8]],
    others: &[[u8; 8]],
    mut place: usize,
    mut left: usize,
) -> (usize, usize, usize) {
    let mut groups = 0;
    for (near, others) in near.iter().zip(others) {
        let [low, high] = runs(*near, *others);
        for group in 0..4 {
            if left <= ENDS {
                return (groups, place, left);
            }
            for shift in [16 * group, 16 * group + 8] {
                for index in [low >> shift & 0xff, high >> shift & 0xff] {
                    let run = usize::from(RUNS[index as usize][place]);
                    place = run % 16;
                    left -= run / 16;
                }
            }
            groups += 1;
        }
    }
    (groups, place, left)
}

/// The least of each last one of `every` words, 2 or 3, without its top bit.
/// Without any, the highest.
pub fn least(bytes: &[u8], every: usize) -> u32 {
    let (words, _) = bytes.as_chunks::<4>();
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // Each block begins with a first one again.
        let (blocks, rest) = words.as_chunks::<24>();
        // SAFETY: the processor has the feature.
        let words = unsafe { wide::least_256(blocks) };
        let least = words.into_iter().skip(every - 1).step_by(every).min();
        return plain_least(rest, every).min(least.unwrap_or(0x7fff_ffff));
    }
    plain_least(words, every)
}
fn plain_least(words: &[[u8; 4]], every: usize) -> u32 {
    let last = words.iter().skip(every - 1).step_by(every);
    let least = last
        .map(|word| u32::from_le_bytes(*word) & 0x7fff_ffff)
        .min();
    least.unwrap_or(0x7fff_ffff)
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
    use super::{BLOCK, FIRST, KEPT, SECOND, STEP, UNDER};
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

    /// Ranks draws sixteen times four at a time and returns how many that is.
    #[target_feature(enable = "avx512f")]
    pub fn ranks_512(words: &[[u8; 16]], output: &mut [u8]) -> usize {
        let every = |number: i32| _mm512_set1_epi32(number);
        // The first of each four are those of four vectors.
        let order = _mm_setr_epi8(0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15);
        let (blocks, _) = words.as_chunks::<4>();
        let (blocks, _) = blocks.as_chunks::<4>();
        for (block, output) in blocks.iter().zip(output.as_chunks_mut::<16>().0) {
            let [a, b, c, d] = block.each_ref().map(|words| {
                // SAFETY: the words have the vector's size.
                let words = unsafe { _mm512_loadu_si512(words.as_ptr().cast()) };
                // The largest draw becomes the one before it.
                let draws = _mm512_and_si512(words, every(i32::MAX));
                _mm512_min_epu32(draws, every(i32::MAX - 1))
            });
            let (e, f) = (_mm512_unpacklo_epi32(a, b), _mm512_unpackhi_epi32(a, b));
            let (g, h) = (_mm512_unpacklo_epi32(c, d), _mm512_unpackhi_epi32(c, d));
            let (a, b) = (_mm512_unpacklo_epi64(e, g), _mm512_unpackhi_epi64(e, g));
            let (c, d) = (_mm512_unpacklo_epi64(f, h), _mm512_unpackhi_epi64(f, h));
            let mut ranks = _mm512_setzero_si512();
            for (bit, (earlier, later)) in [(a, b), (a, c), (a, d), (b, c), (b, d), (c, d)]
                .into_iter()
                .enumerate()
            {
                let less = _mm512_cmpgt_epi32_mask(earlier, later);
                ranks = _mm512_mask_or_epi32(ranks, less, ranks, every(1 << bit));
            }
            let ranks = _mm_shuffle_epi8(_mm512_cvtepi32_epi8(ranks), order);
            // SAFETY: the ranks take 16 bytes.
            unsafe { _mm_storeu_si128(output.as_mut_ptr().cast(), ranks) }
        }
        blocks.len() * 16
    }
    #[target_feature(enable = "avx2")]
    pub fn ranks_256(words: &[[u8; 16]], output: &mut [u8]) -> usize {
        let every = |number: i32| _mm256_set1_epi32(number);
        let (blocks, _) = words.as_chunks::<2>();
        let (blocks, _) = blocks.as_chunks::<4>();
        let (blocks, _) = blocks.as_chunks::<2>();
        for (block, output) in blocks.iter().zip(output.as_chunks_mut::<16>().0) {
            let [low, high] = block.each_ref().map(|half| {
                let [a, b, c, d] = half.each_ref().map(|words| {
                    // SAFETY: the words have the vector's size.
                    let words = unsafe { _mm256_loadu_si256(words.as_ptr().cast()) };
                    // The largest draw becomes the one before it.
                    let draws = _mm256_and_si256(words, every(i32::MAX));
                    _mm256_min_epu32(draws, every(i32::MAX - 1))
                });
                let (e, f) = (_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b));
                let (g, h) = (_mm256_unpacklo_epi32(c, d), _mm256_unpackhi_epi32(c, d));
                let (a, b) = (_mm256_unpacklo_epi64(e, g), _mm256_unpackhi_epi64(e, g));
                let (c, d) = (_mm256_unpacklo_epi64(f, h), _mm256_unpackhi_epi64(f, h));
                // From the highest bit on. What is less counts as -1.
                let mut ranks = _mm256_cmpgt_epi32(c, d);
                for (earlier, later) in [(b, d), (b, c), (a, d), (a, c), (a, b)] {
                    let less = _mm256_cmpgt_epi32(earlier, later);
                    ranks = _mm256_add_epi32(_mm256_add_epi32(ranks, ranks), less);
                }
                ranks
            });
            // The second and all others after it are in the high half.
            let ranks = _mm256_abs_epi16(_mm256_packs_epi32(low, high));
            let odd = _mm_slli_epi16::<8>(_mm256_extracti128_si256::<1>(ranks));
            let ranks = _mm_or_si128(_mm256_castsi256_si128(ranks), odd);
            // SAFETY: the ranks take 16 bytes.
            unsafe { _mm_storeu_si128(output.as_mut_ptr().cast(), ranks) }
        }
        blocks.len() * 16
    }
    /// Writes the kinds of whole vectors and returns how many that is.
    #[target_feature(enable = "avx512f")]
    pub fn kinds_512(words: &[[u8; 4]], output: &mut [u8]) -> usize {
        let every = |number: i32| _mm512_set1_epi32(number);
        // An eighth of the draws' range has the least of at most one offset,
        // and none of the last eighth has offset 7.
        let [a, b, c, d, e, f, g] = UNDER;
        let last = i32::MAX;
        let under = _mm512_setr_epi32(a, b, c, d, e, f, g, last, 0, 0, 0, 0, 0, 0, 0, 0);
        let (blocks, _) = words.as_chunks::<16>();
        for (block, kinds) in blocks.iter().zip(output.as_chunks_mut::<16>().0) {
            // SAFETY: a block has the vector's size.
            let words = unsafe { _mm512_loadu_si512(block.as_ptr().cast()) };
            let draws = _mm512_and_si512(words, every(i32::MAX));
            let eighths = _mm512_srli_epi32::<28>(draws);
            let below = _mm512_cmple_epi32_mask(draws, _mm512_permutexvar_epi32(eighths, under));
            let offsets = _mm512_mask_sub_epi32(eighths, below, eighths, every(1));
            let plants = _mm512_and_si512(_mm512_slli_epi32::<2>(eighths), every(3 << 3));
            let own = _mm512_cvtepi32_epi8(_mm512_or_si512(offsets, plants));
            // SAFETY: the kinds take 16 bytes.
            unsafe { _mm_storeu_si128(kinds.as_mut_ptr().cast(), own) }
        }
        blocks.len() * 16
    }
    #[target_feature(enable = "avx2")]
    pub fn kinds_256(words: &[[u8; 4]], output: &mut [u8]) -> usize {
        let every = |number: i32| _mm256_set1_epi32(number);
        let [a, b, c, d, e, f, g] = UNDER;
        let under = _mm256_setr_epi32(a, b, c, d, e, f, g, i32::MAX);
        // For each eighth, with 8 more when it is not below its offset.
        const KINDS: [u8; 16] = {
            let mut kinds = [0; 16];
            let mut index = 1;
            while index < 16 {
                let (eighth, above) = (index % 8, index / 8);
                kinds[index] = (eighth + above).saturating_sub(1) as u8 | (eighth as u8 / 2) << 3;
                index += 1;
            }
            kinds
        };
        // SAFETY: the array has the vector's size.
        let kinds = unsafe { _mm_loadu_si128(KINDS.as_ptr().cast()) };
        let kinds = _mm256_broadcastsi128_si256(kinds);
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let (blocks, _) = words.as_chunks::<8>();
        let (blocks, _) = blocks.as_chunks::<4>();
        for (block, output) in blocks.iter().zip(output.as_chunks_mut::<32>().0) {
            let [a, b, c, d] = block.each_ref().map(|words| {
                // SAFETY: the words have the vector's size.
                let words = unsafe { _mm256_loadu_si256(words.as_ptr().cast()) };
                let draws = _mm256_and_si256(words, every(i32::MAX));
                let eighths = _mm256_srli_epi32::<28>(draws);
                let above = _mm256_cmpgt_epi32(draws, _mm256_permutevar8x32_epi32(under, eighths));
                _mm256_or_si256(eighths, _mm256_and_si256(above, every(8)))
            });
            let bytes = _mm256_packus_epi16(_mm256_packus_epi32(a, b), _mm256_packus_epi32(c, d));
            let bytes = _mm256_shuffle_epi8(kinds, _mm256_permutevar8x32_epi32(bytes, order));
            // SAFETY: the bytes have the vector's size.
            unsafe { _mm256_storeu_si256(output.as_mut_ptr().cast(), bytes) }
        }
        blocks.len() * 32
    }
    /// Writes what `bits` says of vectors of kinds and the kinds after them.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn maps_256(kinds: &[u8], output: &mut [u8], bits: impl Fn(__m256i, __m256i) -> __m256i) {
        let ends = kinds.len().saturating_sub(super::PADDING);
        for (start, map) in (0..ends).step_by(32).zip(output.as_chunks_mut::<4>().0) {
            let load = |start: usize| {
                let kinds: &[u8; 32] = kinds[start..].first_chunk().expect("padding");
                // SAFETY: the kinds have the vector's size.
                unsafe { _mm256_loadu_si256(kinds.as_ptr().cast()) }
            };
            *map = _mm256_movemask_epi8(bits(load(start), load(start + 1))).to_le_bytes();
        }
    }
    #[target_feature(enable = "avx2")]
    pub fn near_256(kinds: &[u8], output: &mut [u8]) {
        // Of an offset, whatever the plant, and of the sum of two.
        let steps = _mm256_broadcastsi128_si256(_mm_setr_epi8(
            3, 2, 1, 0, 1, 2, 3, 4, 3, 2, 1, 0, 1, 2, 3, 4,
        ));
        let near = _mm256_broadcastsi128_si256(_mm_setr_epi8(
            0, -1, -1, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ));
        maps_256(kinds, output, |own, next| {
            let own = _mm256_shuffle_epi8(steps, own);
            let next = _mm256_shuffle_epi8(steps, next);
            _mm256_shuffle_epi8(near, _mm256_add_epi8(own, next))
        });
    }
    #[target_feature(enable = "avx2")]
    pub fn others_256(kinds: &[u8], own: usize, output: &mut [u8]) {
        let own = _mm256_set1_epi8((own as i8) << 3);
        maps_256(kinds, output, |kinds, _| {
            let plants = _mm256_and_si256(kinds, _mm256_set1_epi8(3 << 3));
            // Not zero.
            _mm256_cmpgt_epi8(_mm256_xor_si256(plants, own), _mm256_setzero_si256())
        });
    }
    /// The place is in the first byte, with the choices that end above it,
    /// which `_mm_shuffle_epi8` ignores.
    #[target_feature(enable = "avx2")]
    pub fn follow_128(
        near: &[[u8; 8]],
        others: &[[u8; 8]],
        place: usize,
        mut left: usize,
    ) -> (usize, usize, usize) {
        let mut place = _mm_cvtsi32_si128(place as i32);
        let mut groups = 0;
        'all: for (near, others) in near.iter().zip(others) {
            let [low, high] = super::runs(*near, *others);
            for group in 0..4 {
                if left <= super::ENDS {
                    break 'all;
                }
                let mut ends = _mm_setzero_si128();
                for shift in [16 * group, 16 * group + 8] {
                    for index in [low >> shift & 0xff, high >> shift & 0xff] {
                        let run = i32::from_le_bytes(super::RUNS[index as usize]);
                        place = _mm_shuffle_epi8(_mm_cvtsi32_si128(run), place);
                        // The places add up to 12 at most.
                        ends = _mm_add_epi8(ends, place);
                    }
                }
                left -= (_mm_cvtsi128_si32(ends) >> 4 & 0xf) as usize;
                groups += 1;
            }
        }
        (groups, _mm_cvtsi128_si32(place) as usize % 4, left)
    }
    /// The least word at each place of the blocks, without its top bit.
    #[target_feature(enable = "avx2")]
    pub fn least_256(blocks: &[[[u8; 4]; 24]]) -> [u32; 24] {
        let highest = _mm256_set1_epi32(i32::MAX);
        let mut least = [highest; 3];
        for block in blocks {
            for (least, words) in least.iter_mut().zip(block.as_chunks::<8>().0) {
                // SAFETY: the words have the vector's size.
                let words = unsafe { _mm256_loadu_si256(words.as_ptr().cast()) };
                *least = _mm256_min_epu32(*least, _mm256_and_si256(words, highest));
            }
        }
        let mut words = [0; 24];
        for (words, least) in words.as_chunks_mut::<8>().0.iter_mut().zip(least) {
            // SAFETY: the words have the vector's size.
            unsafe { _mm256_storeu_si256(words.as_mut_ptr().cast(), least) }
        }
        words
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
    fn numbers_are_truncated_like_the_plain_conversion() {
        let powers = (0..64).flat_map(|power| {
            let number = 2_f64.powi(power);
            [-1.0, -0.5, 0.0, 0.5, 1.0].map(|more| number + more)
        });
        let special = [
            0.0,
            f64::NAN,
            f64::INFINITY,
            f64::MAX,
            1e300,
            5e-324,
            0.999_999,
        ];
        for value in powers.chain(special) {
            for value in [value, value.next_up(), value.next_down()] {
                for value in [value, -value] {
                    assert_eq!(truncate_i64(value), plain_truncate_i64(value), "{value}");
                    assert_eq!(truncate_i32(value), plain_truncate_i32(value), "{value}");
                }
            }
        }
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
        for round in 0..2000 {
            // Narrow, and at the top of the range.
            let mut word =
                || ((mix(&mut state) % 7) as u32).wrapping_sub(3) << (mix(&mut state) & 8);
            let bytes: Vec<u8> = (0..4 * (round % 70))
                .flat_map(|_| word().to_le_bytes())
                .collect();
            let (words, _) = bytes.as_chunks::<16>();
            let plain: Vec<u8> = words.iter().map(plain_rank).collect();
            let mut actual = vec![0; words.len()];
            ranks(words, &mut actual);
            assert_eq!(actual, plain);
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                // SAFETY: the processor has the feature.
                let done = unsafe { wide::ranks_256(words, &mut actual) };
                assert_eq!((done, &actual), (words.len() / 16 * 16, &plain));
            }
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
        for count in [bytes.len(), 1024, 40, 39, 1, 0] {
            let (mut actual, mut map, mut plain) = (vec![], vec![], vec![]);
            super::kinds(&bytes[..count], &mut actual);
            for (index, &(offset, plant)) in kinds[..count].iter().enumerate() {
                assert_eq!(actual[index], (offset | plant << 3) as u8);
                assert_eq!(actual[index], kind(words[index]));
            }
            assert_eq!(actual[count..], [7; PADDING]);
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                plain.resize(actual.len(), 0);
                // SAFETY: the processor has the feature.
                let done = unsafe { wide::kinds_256(&bytes[..count], &mut plain) };
                assert_eq!(done, count / 32 * 32);
                assert_eq!(plain[..done], actual[..done]);
            }
            let check = |map: &[u8], expected: &dyn Fn(usize) -> bool| {
                assert_eq!(map.len(), count / 8 + 8);
                for index in 0..count {
                    assert_eq!(map[index / 8] >> (index % 8) & 1 != 0, expected(index));
                }
            };
            let is_near = |index: usize| {
                kinds[..count].get(index + 1).is_some_and(|next| {
                    let steps = (kinds[index].0 - 3).abs() + (next.0 - 3).abs();
                    (1..=3).contains(&steps)
                })
            };
            near(&actual, &mut map);
            check(&map, &is_near);
            plain.resize(map.len(), 0);
            plain_near(&actual, &mut plain);
            check(&plain, &is_near);
            for own in 0..4 {
                others(&actual, own, &mut map);
                check(&map, &|index| kinds[index].1 != own as i32);
                plain_others(&actual, own, &mut plain);
                check(&plain, &|index| kinds[index].1 != own as i32);
            }
        }
    }
    #[test]
    fn groups_of_choices_end_where_single_ones_do() {
        let mut state = 5;
        for round in 0..2000 {
            // Few and many draws that end something.
            let mut map = |rare: bool| -> Vec<[u8; 8]> {
                let mut word = || mix(&mut state) & if rare { mix(&mut state) } else { !0 };
                (0..round % 5).map(|_| word().to_le_bytes()).collect()
            };
            let (near, others) = (map(round % 2 == 0), map(round % 3 == 0));
            let bit = |map: &[[u8; 8]], at: usize| map[at / 64][at % 64 / 8] >> (at % 8) & 1 != 0;
            for first in 0..4 {
                let left = round % 97;
                let (groups, place, after) = follow(&near, &others, first, left);
                assert_eq!(
                    plain_follow(&near, &others, first, left),
                    (groups, place, after)
                );
                let (mut at, mut plant, mut ends) = (first % 2, first >= 2, 0);
                while at < 16 * groups {
                    if plant {
                        plant = !bit(&others, at);
                        ends += usize::from(!plant);
                        at += 1;
                    } else {
                        plant = bit(&near, at);
                        at += 2;
                    }
                }
                assert_eq!(16 * groups + place, at + 2 * usize::from(plant));
                assert_eq!(left - after, ends);
                assert!(after > 0 || left == 0);
                assert!(after <= ENDS || groups == 4 * near.len());
            }
        }
    }
    #[test]
    fn the_least_of_every_few_words_is_found() {
        let mut state = 9;
        for count in (0..80).chain([1024]) {
            for every in [2, 3] {
                let words: Vec<_> = (0..count * every).map(|_| mix(&mut state) as u32).collect();
                let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
                let own = words
                    .chunks(every)
                    .map(|words| words[every - 1] & 0x7fff_ffff);
                let expected = own.min().unwrap_or(0x7fff_ffff);
                assert_eq!(least(&bytes, every), expected);
                assert_eq!(plain_least(bytes.as_chunks().0, every), expected);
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
