//! Engine-internal random streams. No prediction/state API is exposed to scripts.
//! Crop entropy is shared at refill boundaries, matching the headless fixture's
//! single provider; simulation streams remain SHA-derived System.Random streams.
use crate::{numeric::mono_i32, random::MonoRandom};
use chacha20::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    InvalidRange,
    InvalidBufferSize,
    Allocation,
    Entropy(String),
    ReplayExhausted,
    Poisoned,
}
impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for StreamError {}
pub type Result<T> = std::result::Result<T, StreamError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntropyKind {
    NativeOs,
    SeededSurrogate { seed: i32 },
    Replay,
}
/// Native entropy is generated in blocks this large (whole 64-byte blocks).
const NATIVE_POOL_BYTES: usize = 4096;
/// Bytes that a seeded surrogate draws ahead for short requests.
const SEEDED_POOL_BYTES: usize = 1024;

/// Generator for native entropy: one OS read keys a ChaCha8 keystream, so
/// blocks need no system call and no kernel copy. The cipher picks its AVX2
/// or SSE2 backend at run time. Native runs are not reproducible anyway, so
/// only the quality of the stream matters, not its layout.
struct NativeGenerator {
    cipher: chacha20::ChaCha8,
}
impl NativeGenerator {
    fn from_os() -> Result<Self> {
        Ok(Self::from_key(Entropy::native_key()?))
    }
    fn from_key(key: [u8; 32]) -> Self {
        Self {
            cipher: chacha20::ChaCha8::new(&key.into(), &[0_u8; 12].into()),
        }
    }
    fn fill(&mut self, output: &mut [u8]) {
        output.fill(0);
        self.cipher.apply_keystream(output);
    }
}

enum EntropyState {
    NativeOs {
        pool: Vec<u8>,
        position: usize,
        generator: Option<Box<NativeGenerator>>,
    },
    /// Every byte is a draw of its own, so many are made at once for short
    /// requests, such as 16-byte seeds.
    Seeded {
        random: Box<MonoRandom>,
        pool: Vec<u8>,
        position: usize,
    },
    Replay {
        bytes: Vec<u8>,
        position: usize,
    },
}
struct EntropyInner {
    state: EntropyState,
    filled: u64,
    refills: u64,
}
#[derive(Clone)]
pub struct Entropy {
    kind: EntropyKind,
    inner: Arc<Mutex<EntropyInner>>,
}
impl fmt::Debug for Entropy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entropy")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}
impl Entropy {
    fn new(kind: EntropyKind, state: EntropyState) -> Self {
        Self {
            kind,
            inner: Arc::new(Mutex::new(EntropyInner {
                state,
                filled: 0,
                refills: 0,
            })),
        }
    }
    pub fn native() -> Self {
        Self::new(
            EntropyKind::NativeOs,
            EntropyState::NativeOs {
                pool: vec![],
                position: 0,
                generator: None,
            },
        )
    }
    /// One OS read: the key of a native entropy stream.
    pub fn native_key() -> Result<[u8; 32]> {
        let mut key = [0_u8; 32];
        getrandom::fill(&mut key).map_err(|error| StreamError::Entropy(error.to_string()))?;
        Ok(key)
    }
    /// Native entropy from a key read in advance, so that the same stream
    /// can be produced again.
    pub fn native_keyed(key: [u8; 32]) -> Self {
        Self::new(
            EntropyKind::NativeOs,
            EntropyState::NativeOs {
                pool: vec![],
                position: 0,
                generator: Some(Box::new(NativeGenerator::from_key(key))),
            },
        )
    }
    pub fn seeded(seed: i32) -> Self {
        Self::new(
            EntropyKind::SeededSurrogate { seed },
            EntropyState::Seeded {
                random: Box::new(MonoRandom::new(seed)),
                pool: vec![],
                position: 0,
            },
        )
    }
    pub fn replay(bytes: Vec<u8>) -> Self {
        Self::new(
            EntropyKind::Replay,
            EntropyState::Replay { bytes, position: 0 },
        )
    }
    pub fn kind(&self) -> &EntropyKind {
        &self.kind
    }
    pub fn counters(&self) -> Result<(u64, u64)> {
        let state = self.inner.lock().map_err(|_| StreamError::Poisoned)?;
        Ok((state.filled, state.refills))
    }
    pub fn fill(&self, output: &mut [u8]) -> Result<()> {
        let mut inner = self.inner.lock().map_err(|_| StreamError::Poisoned)?;
        match &mut inner.state {
            EntropyState::NativeOs {
                pool,
                position,
                generator,
            } => {
                let generator = match generator {
                    Some(generator) => generator,
                    None => generator.insert(Box::new(NativeGenerator::from_os()?)),
                };
                // Leftover pool bytes first, whole blocks straight into the
                // output, and a fresh pool for any tail.
                let take = output.len().min(pool.len() - *position);
                let (head, rest) = output.split_at_mut(take);
                head.copy_from_slice(&pool[*position..*position + take]);
                *position += take;
                let whole = rest.len() / 64 * 64;
                let (blocks, tail) = rest.split_at_mut(whole);
                generator.fill(blocks);
                if !tail.is_empty() {
                    pool.resize(NATIVE_POOL_BYTES, 0);
                    generator.fill(pool);
                    tail.copy_from_slice(&pool[..tail.len()]);
                    *position = tail.len();
                }
            }
            EntropyState::Seeded {
                random,
                pool,
                position,
            } => {
                let take = output.len().min(pool.len() - *position);
                let (head, rest) = output.split_at_mut(take);
                head.copy_from_slice(&pool[*position..*position + take]);
                *position += take;
                if rest.len() >= SEEDED_POOL_BYTES {
                    random.fill_bytes(rest);
                } else if !rest.is_empty() {
                    pool.resize(SEEDED_POOL_BYTES, 0);
                    random.fill_bytes(pool);
                    rest.copy_from_slice(&pool[..rest.len()]);
                    *position = rest.len();
                }
            }
            EntropyState::Replay { bytes, position } => {
                let end = position
                    .checked_add(output.len())
                    .ok_or(StreamError::ReplayExhausted)?;
                let source = bytes
                    .get(*position..end)
                    .ok_or(StreamError::ReplayExhausted)?;
                output.copy_from_slice(source);
                *position = end;
            }
        }
        inner.filled = inner.filled.wrapping_add(output.len() as u64);
        inner.refills = inner.refills.wrapping_add(1);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CryptoSnapshot {
    pub buffer: Vec<u8>,
    pub position: usize,
    pub salt_state: u64,
    pub instance: i32,
    pub salt: i32,
}
#[derive(Clone)]
pub struct BufferedCrypto {
    buffer: Vec<u8>,
    position: usize,
    salt_state: u64,
    instance: i32,
    salt: i32,
    entropy: Entropy,
}
impl fmt::Debug for BufferedCrypto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferedCrypto")
            .field("position", &self.position)
            .field("instance", &self.instance)
            .field("entropy", &self.entropy)
            .finish_non_exhaustive()
    }
}
impl BufferedCrypto {
    pub fn new(salt: i32, buffer_bytes: i32, instance: i32, entropy: Entropy) -> Result<Self> {
        if buffer_bytes > 2_147_483_640 {
            return Err(StreamError::InvalidBufferSize);
        }
        let length = ((buffer_bytes.max(8) + 7) & !7) as usize;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(length)
            .map_err(|_| StreamError::Allocation)?;
        buffer.resize(length, 0);
        Ok(Self {
            position: length,
            buffer,
            salt_state: ((instance as u32 as u64) << 32) | (salt as u32 as u64),
            instance,
            salt,
            entropy,
        })
    }
    pub fn salt_bytes(&mut self, bytes: &mut [u8]) {
        Self::salt_bytes_with(&mut self.salt_state, bytes);
    }
    fn salt_bytes_with(salt_state: &mut u64, bytes: &mut [u8]) {
        let (chunks, tail) = bytes.as_chunks_mut::<8>();
        crate::simd::mix_words(salt_state, chunks);
        if !tail.is_empty() {
            let mask = crate::simd::mix(salt_state).to_le_bytes();
            for (index, byte) in tail.iter_mut().enumerate() {
                *byte ^= mask[index];
            }
        }
    }
    #[inline]
    pub fn next_i32_x4(&mut self) -> Result<[i32; 4]> {
        let pos = self.position;
        if pos + 16 <= self.buffer.len() {
            let mut out = [0_i32; 4];
            let slice = &self.buffer[pos..pos + 16];
            let (chunks, _) = slice.as_chunks::<4>();
            for (dst, bytes) in out.iter_mut().zip(chunks) {
                let value = (u32::from_le_bytes(*bytes) & 0x7fff_ffff) as i32;
                *dst = if value == i32::MAX { value - 1 } else { value };
            }
            self.position = pos + 16;
            return Ok(out);
        }
        Ok([
            self.next_i32()?,
            self.next_i32()?,
            self.next_i32()?,
            self.next_i32()?,
        ])
    }
    #[inline]
    pub fn next_i32(&mut self) -> Result<i32> {
        if self.position >= self.buffer.len() {
            self.refill()?;
        }
        let pos = self.position;
        let bytes: &[u8; 4] = self.buffer[pos..pos + 4]
            .try_into()
            .expect("aligned 4-byte stream buffer");
        let value = (u32::from_le_bytes(*bytes) & 0x7fff_ffff) as i32;
        self.position = pos + 4;
        Ok(if value == i32::MAX { value - 1 } else { value })
    }
    #[cold]
    fn refill(&mut self) -> Result<()> {
        self.entropy.fill(&mut self.buffer)?;
        Self::salt_bytes_with(&mut self.salt_state, &mut self.buffer);
        self.position = 0;
        Ok(())
    }
    pub fn next_double(&mut self) -> Result<f64> {
        Ok(self.next_i32()? as f64 * (1.0 / i32::MAX as f64))
    }
    /// The bytes of the current refill, and those not drawn yet.
    #[inline]
    pub(crate) fn buffer(&self) -> &[u8] {
        &self.buffer
    }
    #[inline]
    pub(crate) fn buffered(&self) -> &[u8] {
        &self.buffer[self.position..]
    }
    /// Draws `bytes` of the buffered ones.
    #[inline]
    pub(crate) fn consume(&mut self, bytes: usize) {
        debug_assert!(bytes.is_multiple_of(4) && self.position + bytes <= self.buffer.len());
        self.position += bytes;
    }
    /// Tells refills of this stream apart.
    #[inline]
    pub(crate) fn refill_id(&self) -> u64 {
        self.salt_state
    }
    /// The draw behind `next_i32`.
    #[inline]
    pub(crate) fn next_word(&mut self) -> Result<u32> {
        if self.position >= self.buffer.len() {
            self.refill()?;
        }
        let word: &[u8; 4] = self.buffer[self.position..][..4].try_into().unwrap();
        self.position += 4;
        Ok(u32::from_le_bytes(*word))
    }
    /// What `next_double` makes of a word.
    #[inline(always)]
    pub(crate) fn double_of(word: u32) -> f64 {
        let value = (word & 0x7fff_ffff) as i32;
        let value = value - i32::from(value == i32::MAX);
        value as f64 * (1.0 / i32::MAX as f64)
    }
    /// Advance by `count` `next_i32` draws without returning them.
    pub fn skip_draws(&mut self, mut count: usize) -> Result<()> {
        while count > 0 {
            if self.position >= self.buffer.len() {
                self.refill()?;
            }
            let available = (self.buffer.len() - self.position) / 4;
            let take = count.min(available);
            self.position += take * 4;
            count -= take;
        }
        Ok(())
    }
    /// Exact integer cutoff such that for any `v in 0..i32::MAX`,
    /// `(v as f64) * (1.0 / i32::MAX as f64) < threshold` iff `v < limit`.
    #[inline]
    pub fn limit_below(threshold: f64) -> i32 {
        const INV: f64 = 1.0 / i32::MAX as f64;
        if threshold.is_nan() || threshold <= 0.0 {
            return 0;
        }
        if threshold >= 1.0 {
            return i32::MAX;
        }
        let mut limit = (threshold * (i32::MAX as f64)) as i32;
        limit = limit.clamp(0, i32::MAX);
        while limit > 0 && ((limit - 1) as f64) * INV >= threshold {
            limit -= 1;
        }
        while limit < i32::MAX && (limit as f64) * INV < threshold {
            limit += 1;
        }
        limit
    }
    /// Which of the next draws are less than `limit`, a bit for each, and how
    /// many draws that is: some, but no more than `count`. Draws none.
    #[inline]
    fn next_below(&mut self, count: usize, limit: i32) -> Result<(u64, usize)> {
        if self.position >= self.buffer.len() {
            self.refill()?;
        }
        let words = self.buffered().as_chunks::<4>().0;
        let count = count.min(words.len()).min(64);
        Ok((crate::simd::below(&words[..count], limit), count))
    }
    /// `RandomStream::first_below_limit` for this stream.
    #[inline]
    fn first_below_limit(&mut self, mut count: usize, limit: i32) -> Result<Option<usize>> {
        if limit <= 0 {
            self.skip_draws(count)?;
            return Ok(None);
        }
        let mut checked = 0;
        while count > 0 {
            if self.position >= self.buffer.len() {
                self.refill()?;
            }
            let pos = self.position;
            let available = (self.buffer.len() - pos) / 4;
            let take = count.min(available);
            let slice = &self.buffer[pos..pos + take * 4];
            let (chunks, _) = slice.as_chunks::<4>();
            for (offset, bytes) in chunks.iter().enumerate() {
                let mut value = (u32::from_le_bytes(*bytes) & 0x7fff_ffff) as i32;
                if value == i32::MAX {
                    value -= 1;
                }
                if value < limit {
                    self.position = pos + (offset + 1) * 4;
                    return Ok(Some(checked + offset));
                }
            }
            self.position = pos + take * 4;
            checked += take;
            count -= take;
        }
        Ok(None)
    }
    #[inline]
    pub fn below(&mut self, max: i32) -> Result<i32> {
        if max < 0 {
            return Err(StreamError::InvalidRange);
        }
        Ok(mono_i32(self.next_double()? * max as f64))
    }
    #[inline]
    pub fn between(&mut self, min: i32, max: i32) -> Result<i32> {
        if min > max {
            return Err(StreamError::InvalidRange);
        }
        let width = max as i64 - min as i64;
        Ok(mono_i32(self.next_double()? * width as f64).wrapping_add(min))
    }
    pub fn fill_bytes(&mut self, output: &mut [u8]) -> Result<()> {
        self.entropy.fill(output)?;
        self.salt_bytes(output);
        Ok(())
    }
    pub fn snapshot(&self) -> CryptoSnapshot {
        CryptoSnapshot {
            buffer: self.buffer.clone(),
            position: self.position,
            salt_state: self.salt_state,
            instance: self.instance,
            salt: self.salt,
        }
    }
    /// Restore a checkpoint only when its constructor identity and buffer shape
    /// agree; entropy provider remains the world's original shared provider.
    pub fn restore(&mut self, snapshot: &CryptoSnapshot) -> Result<()> {
        if snapshot.salt != self.salt
            || snapshot.instance != self.instance
            || snapshot.buffer.len() != self.buffer.len()
            || snapshot.position > snapshot.buffer.len()
            || !snapshot.position.is_multiple_of(4)
        {
            return Err(StreamError::InvalidBufferSize);
        }
        self.buffer.clone_from(&snapshot.buffer);
        self.position = snapshot.position;
        self.salt_state = snapshot.salt_state;
        Ok(())
    }
}

#[derive(Clone)]
pub enum RandomStream {
    Seeded(MonoRandom),
    Crypto(BufferedCrypto),
}
impl fmt::Debug for RandomStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Seeded(_) => f.write_str("Seeded(MonoRandom)"),
            Self::Crypto(value) => value.fmt(f),
        }
    }
}
impl RandomStream {
    /// Engine checkpoint/debug state only; the script API cannot access it.
    pub fn seeded_snapshot(&self) -> Option<(usize, usize, [i32; 56])> {
        match self {
            Self::Seeded(random) => Some(random.snapshot()),
            Self::Crypto(_) => None,
        }
    }
    #[inline]
    pub fn next_i32_x4(&mut self) -> Result<[i32; 4]> {
        match self {
            Self::Seeded(random) => Ok([
                random.next_i32(),
                random.next_i32(),
                random.next_i32(),
                random.next_i32(),
            ]),
            Self::Crypto(random) => random.next_i32_x4(),
        }
    }
    pub fn next_i32(&mut self) -> Result<i32> {
        match self {
            Self::Seeded(random) => Ok(random.next_i32()),
            Self::Crypto(random) => random.next_i32(),
        }
    }
    pub fn next_double(&mut self) -> Result<f64> {
        match self {
            Self::Seeded(random) => Ok(random.next_double()),
            Self::Crypto(random) => random.next_double(),
        }
    }
    /// Advance by `count` `next_i32` draws without returning them.
    pub fn skip_draws(&mut self, count: usize) -> Result<()> {
        match self {
            Self::Seeded(random) => {
                random.skip_draws(count);
                Ok(())
            }
            Self::Crypto(random) => random.skip_draws(count),
        }
    }
    /// Exact integer cutoff for `first_below_limit`.
    #[inline]
    pub fn limit_below(threshold: f64) -> i32 {
        BufferedCrypto::limit_below(threshold)
    }
    /// Which of the next draws are less than `limit`, a bit for each, and how
    /// many draws that is: some, but no more than `count`. Draws none. A
    /// seeded stream says nothing.
    #[inline]
    pub(crate) fn next_below(&mut self, count: usize, limit: i32) -> Result<Option<(u64, usize)>> {
        match self {
            Self::Seeded(_) => Ok(None),
            Self::Crypto(random) => random.next_below(count, limit).map(Some),
        }
    }
    /// Draws what `next_below` told of.
    #[inline]
    pub(crate) fn consume(&mut self, draws: usize) {
        if let Self::Crypto(random) = self {
            random.consume(4 * draws);
        }
    }
    /// Changes with every draw from a stream that is not seeded.
    #[inline]
    pub(crate) fn place(&self) -> (u64, usize) {
        match self {
            Self::Seeded(_) => (0, 0),
            Self::Crypto(random) => (random.refill_id(), random.buffered().len()),
        }
    }
    /// Draws up to `count` values and stops after the first `< limit`.
    #[inline]
    pub fn first_below_limit(&mut self, count: usize, limit: i32) -> Result<Option<usize>> {
        match self {
            Self::Seeded(random) => {
                if limit <= 0 {
                    random.skip_draws(count);
                    Ok(None)
                } else {
                    Ok(random.first_below_limit(count, limit))
                }
            }
            Self::Crypto(random) => random.first_below_limit(count, limit),
        }
    }
    /// Draws `count` values and tells which of them are `< limit`.
    pub(crate) fn each_below_limit(
        &mut self,
        count: usize,
        limit: i32,
        mut each: impl FnMut(usize),
    ) -> Result<()> {
        let mut drawn = 0;
        while drawn < count {
            if let Some((mut low, some)) = self.next_below(count - drawn, limit)? {
                while low != 0 {
                    each(drawn + low.trailing_zeros() as usize);
                    low &= low - 1;
                }
                self.consume(some);
                drawn += some;
            } else if let Some(skipped) = self.first_below_limit(count - drawn, limit)? {
                each(drawn + skipped);
                drawn += skipped + 1;
            } else {
                break;
            }
        }
        Ok(())
    }
    /// Draws up to `count` doubles and stops after the first below
    /// `threshold`, returning its index: the same draws as calling
    /// `next_double` until then.
    pub fn first_below(&mut self, count: usize, threshold: f64) -> Result<Option<usize>> {
        self.first_below_limit(count, Self::limit_below(threshold))
    }
    #[inline]
    pub fn below(&mut self, max: i32) -> Result<i32> {
        match self {
            Self::Seeded(random) => random.below(max).map_err(|_| StreamError::InvalidRange),
            Self::Crypto(random) => random.below(max),
        }
    }
    #[inline]
    pub fn between(&mut self, min: i32, max: i32) -> Result<i32> {
        match self {
            Self::Seeded(random) => random
                .between(min, max)
                .map_err(|_| StreamError::InvalidRange),
            Self::Crypto(random) => random.between(min, max),
        }
    }
    pub fn fill_bytes(&mut self, output: &mut [u8]) -> Result<()> {
        match self {
            Self::Seeded(random) => {
                random.fill_bytes(output);
                Ok(())
            }
            Self::Crypto(random) => random.fill_bytes(output),
        }
    }
}

pub(crate) fn hash_seed(bytes: &[u8; 16]) -> i32 {
    let hash = Sha256::digest(bytes);
    i32::from_le_bytes(hash[..4].try_into().expect("SHA-256 output prefix")) & i32::MAX
}
fn derived_seed(random: &mut MonoRandom) -> i32 {
    let mut bytes = [0; 16];
    random.fill_bytes(&mut bytes);
    hash_seed(&bytes)
}
pub fn sha_seed(random: &mut RandomStream) -> Result<i32> {
    let mut bytes = [0; 16];
    random.fill_bytes(&mut bytes)?;
    Ok(hash_seed(&bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamMode {
    Simulation,
    Leaderboard,
}
pub struct StreamFactory {
    pub entropy: Entropy,
    instances: i32,
    default_global: Option<MonoRandom>,
    default_thread: Option<MonoRandom>,
}
impl StreamFactory {
    pub fn new(entropy: Entropy) -> Self {
        Self {
            entropy,
            instances: 0,
            default_global: None,
            default_thread: None,
        }
    }
    pub fn instance_count(&self) -> i32 {
        self.instances
    }
    pub fn crypto(&mut self, salt: i32, buffer_bytes: i32) -> Result<BufferedCrypto> {
        let next = self.instances.wrapping_add(1);
        let stream = BufferedCrypto::new(salt, buffer_bytes, next, self.entropy.clone())?;
        self.instances = next;
        Ok(stream)
    }
    /// Reproduce the shipped System.Random() global/thread seed lifecycle.
    /// This provider is separate from surrogate crop entropy, like the host.
    pub fn default_seed(&mut self) -> Result<i32> {
        if self.default_global.is_none() {
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes).map_err(|error| StreamError::Entropy(error.to_string()))?;
            self.default_global = Some(MonoRandom::new(i32::from_le_bytes(bytes)));
        }
        if self.default_thread.is_none() {
            let seed = self.default_global.as_mut().unwrap().next_i32();
            self.default_thread = Some(MonoRandom::new(seed));
        }
        Ok(self.default_thread.as_mut().unwrap().next_i32())
    }
}

#[derive(Clone)]
pub struct WorldRandoms {
    pub mode: StreamMode,
    pub requested_seed: i32,
    pub resolved_primary_seed: i32,
    pub primary: MonoRandom,
    pub various: RandomStream,
    pub maze: RandomStream,
    pub snake: RandomStream,
    pub cactus: RandomStream,
    pub sunflower: RandomStream,
    pub pumpkin: RandomStream,
    pub poly: RandomStream,
    pub random: RandomStream,
    pub worldgen: RandomStream,
    pub bamboo: RandomStream,
}
impl fmt::Debug for WorldRandoms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorldRandoms")
            .field("mode", &self.mode)
            .field("requested_seed", &self.requested_seed)
            .field("resolved_primary_seed", &self.resolved_primary_seed)
            .finish_non_exhaustive()
    }
}
impl WorldRandoms {
    pub fn new(seed: i32, mode: StreamMode, factory: &mut StreamFactory) -> Result<Self> {
        Self::with_resolved_seed(seed, None, mode, factory)
    }
    pub fn with_resolved_seed(
        seed: i32,
        resolved: Option<i32>,
        mode: StreamMode,
        factory: &mut StreamFactory,
    ) -> Result<Self> {
        let resolved_primary_seed = if seed >= 0 {
            if resolved.is_some_and(|value| value != seed) {
                return Err(StreamError::InvalidRange);
            }
            seed
        } else if let Some(value) = resolved {
            value
        } else {
            factory.default_seed()?
        };
        let mut primary = MonoRandom::new(resolved_primary_seed);
        fn crop(
            primary: &mut MonoRandom,
            seed: i32,
            mode: StreamMode,
            factory: &mut StreamFactory,
        ) -> Result<RandomStream> {
            match mode {
                StreamMode::Simulation => {
                    Ok(RandomStream::Seeded(MonoRandom::new(derived_seed(primary))))
                }
                StreamMode::Leaderboard => Ok(RandomStream::Crypto(factory.crypto(seed, 4096)?)),
            }
        }
        let various = crop(&mut primary, seed, mode, factory)?;
        let maze = crop(&mut primary, seed, mode, factory)?;
        let snake = crop(&mut primary, seed, mode, factory)?;
        let cactus = crop(&mut primary, seed, mode, factory)?;
        let sunflower = crop(&mut primary, seed, mode, factory)?;
        let pumpkin = crop(&mut primary, seed, mode, factory)?;
        let poly = crop(&mut primary, seed, mode, factory)?;
        let random = crop(&mut primary, seed, mode, factory)?;
        let worldgen = RandomStream::Seeded(MonoRandom::new(derived_seed(&mut primary)));
        let bamboo = crop(&mut primary, seed, mode, factory)?;
        Ok(Self {
            mode,
            requested_seed: seed,
            resolved_primary_seed,
            primary,
            various,
            maze,
            snake,
            cactus,
            sunflower,
            pumpkin,
            poly,
            random,
            worldgen,
            bamboo,
        })
    }
    pub fn next_leaderboard_seed(&mut self) -> Result<i32> {
        let mut sum = 0_i32;
        for stream in [
            &mut self.various,
            &mut self.sunflower,
            &mut self.snake,
            &mut self.random,
            &mut self.pumpkin,
            &mut self.poly,
            &mut self.maze,
            &mut self.cactus,
            &mut self.worldgen,
        ] {
            sum = sum.wrapping_add(stream.next_i32()?);
        }
        Ok(sum.wrapping_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_entropy_streams_differ() {
        let entropy = Entropy::native();
        let (mut a, mut b) = ([0_u8; 64], [0_u8; 64]);
        entropy.fill(&mut a).unwrap();
        entropy.fill(&mut b).unwrap();
        assert_ne!(a, b);
    }
    #[test]
    fn seeded_entropy_draws_the_same_bytes_whatever_is_requested() {
        let entropy = Entropy::seeded(77);
        let mut random = MonoRandom::new(77);
        for length in [
            16, 1, 0, 1023, 16, 4096, 7, 1024, 1016, 1025, 16, 3000, 2, 8,
        ] {
            let mut actual = vec![0; length];
            entropy.fill(&mut actual).unwrap();
            let expected: Vec<u8> = (0..length).map(|_| random.next_i32() as u8).collect();
            assert_eq!(actual, expected, "{length}");
        }
        assert_eq!(entropy.counters().unwrap().1, 14);
    }
    #[test]
    fn failed_replay_refill_does_not_advance_stream_or_entropy() {
        let entropy = Entropy::replay(vec![1, 2, 3, 4, 5, 6, 7]);
        let mut stream = BufferedCrypto::new(11, 8, 1, entropy.clone()).unwrap();
        let before = stream.snapshot();
        assert_eq!(stream.next_i32(), Err(StreamError::ReplayExhausted));
        let after = stream.snapshot();
        assert_eq!(after.buffer, before.buffer);
        assert_eq!(after.position, before.position);
        assert_eq!(after.salt_state, before.salt_state);
        assert_eq!(entropy.counters().unwrap(), (0, 0));
        let mut remaining = [0; 7];
        entropy.fill(&mut remaining).unwrap();
        assert_eq!(remaining, [1, 2, 3, 4, 5, 6, 7]);
    }
    #[test]
    fn first_below_draws_like_next_double() {
        let streams = || {
            [
                RandomStream::Seeded(MonoRandom::new(7)),
                RandomStream::Crypto(BufferedCrypto::new(11, 64, 1, Entropy::seeded(5)).unwrap()),
            ]
        };
        for (mut fast, mut slow) in streams().into_iter().zip(streams()) {
            for (count, threshold) in [(1000, 0.1), (3, 0.01), (50, 0.5), (0, 0.9), (400, 0.0)] {
                let found = fast.first_below(count, threshold).unwrap();
                let expected = (0..count).find(|_| slow.next_double().unwrap() < threshold);
                assert_eq!(found, expected);
                assert_eq!(fast.next_i32().unwrap(), slow.next_i32().unwrap());
            }
        }
    }
    #[test]
    fn each_low_draw_is_found() {
        let streams = || {
            [
                RandomStream::Seeded(MonoRandom::new(7)),
                RandomStream::Crypto(BufferedCrypto::new(11, 200, 1, Entropy::seeded(5)).unwrap()),
            ]
        };
        for (mut fast, mut slow) in streams().into_iter().zip(streams()) {
            for (count, most) in [(1000, 0.1), (3, 0.01), (64, 0.5), (0, 0.9), (4000, 0.002)] {
                let limit = RandomStream::limit_below(f64::next_up(most));
                let mut found = vec![];
                fast.each_below_limit(count, limit, |draw| found.push(draw))
                    .unwrap();
                let expected: Vec<_> = (0..count)
                    .filter(|_| slow.next_double().unwrap() <= most)
                    .collect();
                assert_eq!(found, expected);
                assert_eq!(fast.next_i32().unwrap(), slow.next_i32().unwrap());
            }
        }
    }
    #[test]
    fn failed_constructor_does_not_consume_an_instance_identity() {
        let mut factory = StreamFactory::new(Entropy::seeded(1));
        assert!(factory.crypto(0, i32::MAX).is_err());
        assert_eq!(factory.instance_count(), 0);
        assert_eq!(factory.crypto(0, 8).unwrap().snapshot().instance, 1);
    }
    #[test]
    fn restore_rejects_different_constructor_identity() {
        let entropy = Entropy::seeded(9);
        let mut first = BufferedCrypto::new(3, 8, 1, entropy.clone()).unwrap();
        let second = BufferedCrypto::new(3, 8, 2, entropy).unwrap();
        assert!(first.restore(&second.snapshot()).is_err());
        assert_eq!(first.snapshot().instance, 1);
    }
}
