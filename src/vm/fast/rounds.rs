//! When requests run, and what each round adds to the power count.
//!
//! The original scheduler works in rounds. Every drone runs to its next
//! request, the requests with the smallest operation counter run in drone
//! order, and the operations done since the last round are added to the power
//! count in one sum. The fast engine runs a drone on as soon as its request
//! is done, so the operations of rounds to come arrive early and out of
//! order. A window (one original Execute) spans less than 200 operations, so
//! `Rounds` simply keeps a sum for every round it can have.

/// Drones the game allows at once.
pub(super) const DRONES: usize = 32;
/// The most operations one window covers.
pub(super) const SPAN: i64 = 199;
/// Rounds one window can have at the same operation counter.
const REPEATS: i32 = 1 << REPEAT_BITS;
pub(super) const REPEAT_BITS: i32 = 3;

/// A round of the current window, in order: the operations since the window
/// began, then how many rounds came before at the same counter.
pub(super) type Round = i32;
/// Before the first round.
pub(super) const START: Round = -1;
/// The round of a request `offset` operations into the window by a drone
/// whose last step followed `event`. None when the window has too many
/// rounds at that counter.
#[inline(always)]
pub(super) fn round_at(offset: i64, event: Round) -> Option<Round> {
    let round = (offset as i32 * REPEATS).max(event + 1);
    if round >> REPEAT_BITS == offset as i32 {
        Some(round)
    } else {
        None
    }
}

/// A request's place in the window: its round, then the drone. Keys are
/// biased into signed numbers, whose minimum the processor finds fastest.
pub(super) type Key = i16;
/// No request, or no other drone.
pub(super) const NONE: Key = i16::MAX - 1;
/// As a limit, lets any request run: the scheduler chose this drone.
pub(super) const GRANTED: Key = i16::MAX;
/// As a limit, stops every request until the other drones are looked at.
pub(super) const UNKNOWN: Key = i16::MIN;
#[inline(always)]
pub(super) fn key(round: Round, drone: usize) -> Key {
    (round * DRONES as i32 + drone as i32 + i32::from(i16::MIN)) as Key
}
#[inline(always)]
pub(super) fn drone_of(key: Key) -> usize {
    key as usize % DRONES
}
pub(super) fn round_of(key: Key) -> Round {
    (i32::from(key) - i32::from(i16::MIN)) / DRONES as i32
}

/// The next request of each drone in the current window.
pub(super) struct Keys(pub [Key; DRONES]);
impl Keys {
    #[inline(always)]
    pub fn least(&self) -> Key {
        self.0
            .iter()
            .fold(NONE, |least, &key| if key < least { key } else { least })
    }
}

/// `operations / 200.0 / 30.0`, the power a round uses, for small rounds.
const POWER: [f64; 512] = {
    let mut power = [0.0; 512];
    let mut operations = 0;
    while operations < power.len() {
        power[operations] = operations as f64 / 200.0 / 30.0;
        operations += 1;
    }
    power
};
#[inline(always)]
fn power(operations: i64) -> f64 {
    match POWER.get(operations as usize) {
        Some(&power) => power,
        None => operations as f64 / 200.0 / 30.0,
    }
}

#[derive(Clone, Copy, Default)]
struct Sum {
    /// Operations of the round's own requests.
    requests: i64,
    /// Operations of the steps after it, which the next round adds.
    steps: i64,
}
/// Marks of rounds that are still to be kept.
#[derive(Default)]
pub(super) struct Row {
    word: usize,
    marks: u64,
}
/// The rounds of the current window and their operations.
pub(super) struct Rounds {
    /// One bit per operation counter, for each repeat.
    marks: [[u64; 4]; REPEATS as usize],
    /// The highest repeat in use.
    repeats: i32,
    sums: Box<[Sum; 256 * REPEATS as usize]>,
    /// Operations of steps since the last round already added.
    carry: i64,
}
impl Rounds {
    pub fn new() -> Self {
        Self {
            marks: [[0; 4]; REPEATS as usize],
            repeats: 0,
            sums: Box::new([Sum::default(); 256 * REPEATS as usize]),
            carry: 0,
        }
    }
    #[inline(always)]
    fn sum(&mut self, round: Round) -> &mut Sum {
        let slot = ((round % REPEATS) << 8 | round >> REPEAT_BITS) as usize;
        &mut self.sums[slot % (256 * REPEATS as usize)]
    }
    /// Counts operations of steps between `event` and the next round.
    #[inline(always)]
    pub fn step(&mut self, event: Round, operations: i64) {
        if event == START {
            self.carry += operations;
        } else {
            self.sum(event).steps += operations;
        }
    }
    /// Counts a request of `round`.
    #[inline(always)]
    pub fn request(&mut self, round: Round, operations: i64) {
        let (repeat, offset) = (round as u32 % REPEATS as u32, round as u32 / REPEATS as u32);
        self.marks[repeat as usize][offset as usize / 64 % 4] |= 1 << (offset % 64);
        if repeat != 0 {
            self.repeats = self.repeats.max(repeat as i32);
        }
        self.sum(round).requests += operations;
    }
    /// Counts a request of `round` and the steps its drone does next, for
    /// many rounds in order. The last is followed by `end`.
    #[inline(always)]
    pub fn turn(&mut self, row: &mut Row, round: Round, operations: i64, steps: i64) {
        if round % REPEATS != 0 {
            self.request(round, 0);
        } else {
            let offset = round as usize >> REPEAT_BITS;
            if offset / 64 != row.word {
                self.end(std::mem::take(row));
                row.word = offset / 64;
            }
            row.marks |= 1 << (offset % 64);
        }
        let sum = self.sum(round);
        sum.requests += operations;
        sum.steps += steps;
    }
    #[inline(always)]
    pub fn end(&mut self, row: Row) {
        self.marks[0][row.word % 4] |= row.marks;
    }
    /// The first round after `event`.
    pub fn after(&self, event: Round) -> Option<Round> {
        let first = event + 1;
        (0..=self.repeats)
            .filter_map(|repeat| {
                let marks = &self.marks[repeat as usize];
                // The first offset whose round with this repeat is not before.
                let offset = (first - repeat + REPEATS - 1).div_euclid(REPEATS).max(0);
                (offset..256)
                    .find(|offset| marks[*offset as usize / 64] >> (offset % 64) & 1 != 0)
                    .map(|offset| offset * REPEATS + repeat)
            })
            .min()
    }
    /// Drops the steps after `round` and all rounds that follow.
    pub fn truncate(&mut self, round: Round) {
        self.sum(round).steps = 0;
        while let Some(next) = self.after(round) {
            *self.sum(next) = Sum::default();
            let offset = (next >> REPEAT_BITS) as usize;
            self.marks[(next % REPEATS) as usize][offset / 64] &= !(1 << (offset % 64));
        }
    }
    /// Adds the rounds before `until` to the power count, in order.
    pub fn flush(&mut self, until: Round, used: &mut f64) {
        let mut carry = self.carry;
        let mut total = *used;
        for word in 0..4 {
            let mut offsets = self.marks[0][word];
            for marks in &self.marks[1..=self.repeats as usize] {
                offsets |= marks[word];
            }
            while offsets != 0 {
                let offset = (word * 64) as i32 + offsets.trailing_zeros() as i32;
                let bit = offsets.isolate_lowest_one();
                offsets ^= bit;
                for repeat in 0..=self.repeats {
                    let round = offset * REPEATS + repeat;
                    let marks = &mut self.marks[repeat as usize][word];
                    if *marks & bit == 0 || round >= until {
                        continue;
                    }
                    *marks ^= bit;
                    let sum = std::mem::take(self.sum(round));
                    total += power(carry + sum.requests);
                    carry = sum.steps;
                }
            }
        }
        self.carry = carry;
        *used = total;
    }
    /// Adds every round, and the window's last one, which has no requests.
    pub fn finish(&mut self, used: &mut f64) {
        if self.repeats != 0 {
            self.flush(Round::MAX, used);
            self.repeats = 0;
            *used += power(std::mem::take(&mut self.carry));
            return;
        }
        // Nearly always, no counter has a second round.
        let mut carry = std::mem::take(&mut self.carry);
        let mut total = *used;
        let sums = self.sums.as_chunks_mut::<64>().0;
        for (sums, marks) in sums.iter_mut().zip(&mut self.marks[0]) {
            let mut offsets = std::mem::take(marks);
            while offsets != 0 {
                let sum = std::mem::take(&mut sums[offsets.trailing_zeros() as usize]);
                offsets &= offsets - 1;
                total += power(carry + sum.requests);
                carry = sum.steps;
            }
        }
        *used = total + power(carry);
    }
}
