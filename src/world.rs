//! Simulation clock and event queue. Gameplay events are typed by the owning
//! world; the VM supplies its next execution deadline and consumes Execute work.
use crate::{numeric::Duration, timer_queue::TimerQueue};
use std::num::NonZeroU32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerOwner {
    pub slot: usize,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerId {
    slot: u32,
    generation: NonZeroU32,
}

#[derive(Clone, Debug)]
struct Timer<E> {
    generation: NonZeroU32,
    event: Option<E>,
    stopped: bool,
    deferred: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Next<E> {
    Timer {
        id: TimerId,
        event: E,
    },
    Execute {
        budget: Duration,
    },
    Idle,
    Paused,
    /// Held timers may be due: `settle` them and advance again.
    Held,
}

/// Timers their owner keeps to itself until one of them may be due. They
/// belong behind the deferred ones that were there when they were made.
#[derive(Clone, Copy, Debug)]
struct Held {
    key: u32,
    place: usize,
    least: i64,
}

#[derive(Clone, Debug)]
pub struct Clock<E> {
    pub now: Duration,
    pub paused: bool,
    queue: TimerQueue<u32>,
    timers: Vec<Timer<E>>,
    free: Vec<u32>,
    discarded: Vec<E>,
    deferred: Vec<(i64, u32)>,
    deferred_live: usize,
    deferred_min: i64,
    held: Vec<Held>,
    defer_enabled: bool,
    event_owner: Option<fn(&E) -> Option<TimerOwner>>,
    owner_counts: crate::fxhash::FxHashMap<TimerOwner, usize>,
}

impl<E> Default for Clock<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Clock<E> {
    pub fn new() -> Self {
        Self {
            now: Duration(0),
            paused: false,
            queue: TimerQueue::new(),
            timers: vec![],
            free: vec![],
            discarded: vec![],
            deferred: vec![],
            deferred_live: 0,
            deferred_min: i64::MAX,
            held: vec![],
            defer_enabled: false,
            event_owner: None,
            owner_counts: Default::default(),
        }
    }

    pub fn with_event_owners(owner: fn(&E) -> Option<TimerOwner>) -> Self {
        Self {
            event_owner: Some(owner),
            ..Self::new()
        }
    }

    /// Counts queued callbacks, including stopped timers until their removal.
    /// The currently executing callback has already left the queue.
    pub fn owner_event_count(&self, owner: TimerOwner) -> usize {
        self.owner_counts.get(&owner).copied().unwrap_or(0)
    }

    pub fn schedule(&mut self, event: E, after: Duration) -> TimerId {
        self.schedule_at(event, self.now + after)
    }

    pub fn set_defer_enabled(&mut self, enabled: bool) {
        self.defer_enabled = enabled;
        if !enabled {
            self.flush_deferred(true);
        }
    }

    /// Schedules a future event lazily: if stopped before `advance` ever
    /// reaches its timestamp, it never enters the heap.
    #[inline]
    pub fn schedule_deferred(&mut self, event: E, after: Duration) -> TimerId {
        let time = self.now + after;
        if !self.defer_enabled || time.0 <= self.now.0 || self.event_owner.is_some() {
            return self.schedule_at(event, time);
        }
        let id = self.timer(event, true);
        self.deferred.push((time.0, id.slot));
        self.deferred_live += 1;
        self.deferred_min = self.deferred_min.min(time.0);
        id
    }

    /// Announces timers the caller holds as `key`, the first `after` now.
    pub fn hold(&mut self, key: u32, after: Duration) {
        debug_assert!(self.defer_enabled && self.event_owner.is_none());
        self.held.push(Held {
            key,
            place: self.deferred.len(),
            least: (self.now + after).0,
        });
        self.deferred_live += 1;
    }
    /// The timers held as `key` were all stopped.
    pub fn release(&mut self, key: u32) {
        if let Some(index) = self.held.iter().position(|held| held.key == key) {
            let held = self.held.remove(index);
            self.deferred_min = self.deferred_min.min(held.least);
            self.drop_deferred();
        }
    }
    /// The key held last.
    pub fn last_held(&self) -> Option<u32> {
        self.held.last().map(|held| held.key)
    }
    /// Takes over the timers held last, as `key`, that were not stopped.
    pub fn settle(&mut self, key: u32, timers: Vec<(Duration, E)>) -> Vec<TimerId> {
        let held = self.held.pop().expect("held timers");
        assert_eq!(held.key, key, "held timers settle last first");
        let mut ids = Vec::with_capacity(timers.len());
        let mut entries = Vec::with_capacity(timers.len());
        self.deferred_live += timers.len();
        for (time, event) in timers {
            let id = self.timer(event, true);
            entries.push((time.0, id.slot));
            ids.push(id);
        }
        self.deferred.splice(held.place..held.place, entries);
        self.deferred_min = self.deferred_min.min(held.least);
        self.drop_deferred();
        ids
    }
    /// One less deferred timer is live. Without any, recycles the stopped
    /// ones at once.
    #[inline]
    fn drop_deferred(&mut self) {
        self.deferred_live -= 1;
        if self.deferred_live == 0 {
            let mut deferred = std::mem::take(&mut self.deferred);
            self.deferred_min = i64::MAX;
            for (_, slot) in deferred.drain(..) {
                let timer = &mut self.timers[slot as usize];
                timer.deferred = false;
                timer.event = None;
                self.free.push(slot);
            }
            self.deferred = deferred;
        }
    }
    /// A slot for a new timer.
    #[inline]
    fn timer(&mut self, event: E, deferred: bool) -> TimerId {
        let slot = if let Some(slot) = self.free.pop() {
            let timer = &mut self.timers[slot as usize];
            timer.generation = timer.generation.checked_add(1).unwrap_or(NonZeroU32::MIN);
            timer.event = Some(event);
            timer.stopped = false;
            timer.deferred = deferred;
            slot
        } else {
            let slot = self.timers.len() as u32;
            self.timers.push(Timer {
                generation: NonZeroU32::MIN,
                event: Some(event),
                stopped: false,
                deferred,
            });
            slot
        };
        TimerId {
            slot,
            generation: self.timers[slot as usize].generation,
        }
    }

    #[inline]
    fn flush_deferred(&mut self, record_discarded: bool) {
        debug_assert!(self.held.is_empty());
        if self.deferred.is_empty() {
            return;
        }
        let mut deferred = std::mem::take(&mut self.deferred);
        self.deferred_live = 0;
        self.deferred_min = i64::MAX;
        for (time, slot) in deferred.drain(..) {
            let stopped = {
                let timer = &mut self.timers[slot as usize];
                timer.deferred = false;
                timer.stopped
            };
            if stopped {
                let (_, event) = self.remove_slot(slot);
                if record_discarded && let Some(event) = event {
                    self.discarded.push(event);
                }
            } else {
                self.queue.push(slot, Duration(time));
            }
        }
        self.deferred = deferred;
    }

    pub fn schedule_at(&mut self, event: E, time: Duration) -> TimerId {
        if let Some(classify) = self.event_owner
            && let Some(owner) = classify(&event)
        {
            *self.owner_counts.entry(owner).or_default() += 1;
        }
        let id = self.timer(event, false);
        self.queue.push(id.slot, time);
        id
    }

    #[inline]
    pub fn stop(&mut self, id: TimerId) -> bool {
        if let Some(timer) = self.timers.get_mut(id.slot as usize)
            && timer.generation == id.generation
            && timer.event.is_some()
            && !timer.stopped
        {
            timer.stopped = true;
            if timer.deferred {
                self.drop_deferred();
            }
            return true;
        }
        false
    }

    #[inline]
    fn stopped_slot(&self, slot: u32) -> bool {
        self.timers[slot as usize].stopped
    }

    #[inline]
    fn remove_slot(&mut self, slot: u32) -> (TimerId, Option<E>) {
        let timer = &mut self.timers[slot as usize];
        let id = TimerId {
            slot,
            generation: timer.generation,
        };
        let event = timer.event.take();
        self.free.push(slot);
        if let Some(classify) = self.event_owner
            && let Some(owner) = event.as_ref().and_then(classify)
        {
            let count = self
                .owner_counts
                .get_mut(&owner)
                .expect("queued timer owner");
            *count -= 1;
            if *count == 0 {
                self.owner_counts.remove(&owner);
            }
        }
        (id, event)
    }

    pub fn next_timer_time(&self) -> Option<Duration> {
        let heap = self.queue.peek().map(|(_, time)| time);
        if self.deferred_min < i64::MAX {
            let def = Duration(self.deferred_min);
            Some(heap.map_or(def, |h| h.min(def)))
        } else {
            heap
        }
    }
    pub fn len(&self) -> usize {
        self.queue.len() + self.deferred.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn events(&self) -> impl Iterator<Item = &E> {
        self.timers.iter().filter_map(|timer| timer.event.as_ref())
    }
    pub fn take_discarded(&mut self) -> Vec<E> {
        std::mem::take(&mut self.discarded)
    }

    /// Original RunNextStep ordering, including non-FIFO equal-time timers,
    /// stopped-head draining only while current time is below goal, and the
    /// execution cutoff one nanosecond before the next timer.
    pub fn advance(
        &mut self,
        goal: Duration,
        execution_next: Option<Duration>,
        stop_on_finished: bool,
    ) -> Next<E> {
        self.advance_with_discard(goal, execution_next, stop_on_finished, true)
    }

    #[inline]
    pub fn advance_with_discard(
        &mut self,
        goal: Duration,
        execution_next: Option<Duration>,
        stop_on_finished: bool,
        record_discarded: bool,
    ) -> Next<E> {
        if self.paused || (stop_on_finished && execution_next.is_none()) {
            return Next::Paused;
        }
        while self.now < goal
            && let Some((&slot, _)) = self.queue.peek()
            && self.stopped_slot(slot)
        {
            let (slot, _) = self.queue.pop().unwrap();
            let (_, event) = self.remove_slot(slot);
            if record_discarded && let Some(event) = event {
                self.discarded.push(event);
            }
        }
        // Flush deferred timers whenever one could sit ahead of the heap head
        // (including a stopped one that the eager heap would drain now).
        let queue_head = self.queue.peek().map_or(i64::MAX, |(_, t)| t.0);
        if let Some(least) = self.held.iter().map(|held| held.least).min()
            && least.min(self.deferred_min) <= queue_head.min(goal.0)
        {
            return Next::Held;
        }
        if self.deferred_min <= queue_head.min(goal.0) {
            self.flush_deferred(record_discarded);
        }
        let timer_time = self.next_timer_time();
        if !execution_next.is_some_and(|time| time <= goal)
            && !timer_time.is_some_and(|time| time <= goal)
        {
            self.now = goal;
            return Next::Idle;
        }
        if let Some(time) = timer_time
            && execution_next.is_none_or(|next| next >= time)
        {
            if self.deferred_min <= time.0 {
                self.flush_deferred(record_discarded);
            }
            self.now = time;
            let (slot, _) = self.queue.pop().unwrap();
            let (id, event) = self.remove_slot(slot);
            // A stopped timer at an exact goal boundary can still execute
            // in the shipped method because its pruning guard is strict.
            return Next::Timer {
                id,
                event: event.expect("live queued timer"),
            };
        }
        self.now = execution_next.expect("due execution or timer");
        self.paused = false;
        let cutoff = Duration(timer_time.unwrap_or_default().0.wrapping_sub(1)).min(goal);
        Next::Execute {
            budget: cutoff - self.now,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

impl Position {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
    pub fn offset(self, direction: Direction) -> Self {
        let (x, y) = direction.vector();
        Self {
            x: self.x.wrapping_add(x),
            y: self.y.wrapping_add(y),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    North,
    East,
    South,
    West,
}

impl Direction {
    pub const ALL: [Self; 4] = [Self::North, Self::East, Self::South, Self::West];
    pub const fn vector(self) -> (i32, i32) {
        match self {
            Self::North => (0, 1),
            Self::East => (1, 0),
            Self::South => (0, -1),
            Self::West => (-1, 0),
        }
    }
    pub const fn reverse(self) -> Self {
        match self {
            Self::North => Self::South,
            Self::East => Self::West,
            Self::South => Self::North,
            Self::West => Self::East,
        }
    }
}

/// `value.wrapping_add(length) % length`, without the division for values
/// at most one length outside `0..length`.
#[inline]
fn wrap_axis(value: i32, length: i32) -> i32 {
    if length > 0 && length < i32::MAX / 3 {
        if (0..length).contains(&value) {
            return value;
        }
        if (-length..0).contains(&value) {
            return value + length;
        }
        if (length..2 * length).contains(&value) {
            return value - length;
        }
    }
    value.wrapping_add(length) % length
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

impl Size {
    pub fn contains(self, position: Position) -> bool {
        position.x >= 0 && position.y >= 0 && position.x < self.width && position.y < self.height
    }
    pub fn index(self, position: Position) -> usize {
        (position.y * self.width + position.x) as usize
    }
    /// The position with this index.
    #[inline]
    pub fn position(self, index: usize) -> Position {
        let index = index as i32;
        Position::new(index % self.width, index / self.width)
    }
    pub fn wrap(self, position: Position) -> Position {
        Position::new(
            wrap_axis(position.x, self.width),
            wrap_axis(position.y, self.height),
        )
    }
    pub fn from_expansion(level: i32, limit: i32) -> Self {
        let scale = match level {
            0 => 1,
            1 => 2,
            2 => 3,
            3 => 4,
            4 => 6,
            5 => 8,
            6 => 12,
            7 => 16,
            8 => 22,
            _ => 32,
        };
        if limit > 0 && limit < scale {
            Self {
                width: limit,
                height: limit,
            }
        } else if scale == 2 {
            Self {
                width: 1,
                height: 3,
            }
        } else {
            Self {
                width: scale,
                height: scale,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_matches_the_modulo_form() {
        let lengths = [
            1,
            2,
            3,
            7,
            32,
            1000,
            i32::MAX / 3 - 1,
            i32::MAX / 3,
            i32::MAX,
        ];
        let mut values = vec![0, 1, -1, i32::MIN, i32::MAX, i32::MIN + 1, i32::MAX - 1];
        for &length in &lengths {
            for delta in [-2, -1, 0, 1, 2] {
                for multiple in [-3_i64, -2, -1, 0, 1, 2, 3] {
                    let value = multiple * length as i64 + delta;
                    if let Ok(value) = i32::try_from(value) {
                        values.push(value);
                    }
                }
            }
        }
        for length in lengths {
            for &value in &values {
                assert_eq!(
                    wrap_axis(value, length),
                    value.wrapping_add(length) % length,
                    "{value} {length}"
                );
            }
            for value in -3 * 40..3 * 40 {
                assert_eq!(
                    wrap_axis(value, length),
                    value.wrapping_add(length) % length
                );
            }
        }
    }
    #[test]
    fn timer_wins_execution_tie_and_cutoff_is_exclusive() {
        let mut clock = Clock::new();
        clock.schedule_at(7, Duration(10));
        assert_eq!(
            clock.advance(Duration(100), Some(Duration(4)), false),
            Next::Execute {
                budget: Duration(5)
            }
        );
        assert!(matches!(
            clock.advance(Duration(100), Some(Duration(10)), false),
            Next::Timer { event: 7, .. }
        ));
    }
    #[test]
    fn stale_cancellation_cannot_stop_reused_slot() {
        let mut clock = Clock::new();
        let old = clock.schedule_at(1, Duration(1));
        clock.advance(Duration(10), None, false);
        let new = clock.schedule_at(2, Duration(2));
        clock.stop(old);
        assert!(
            matches!(clock.advance(Duration(10), None, false), Next::Timer { id, event: 2 } if id == new)
        );
    }

    #[test]
    fn owner_counts_keep_cancelled_callbacks_until_dequeue_and_separate_generations() {
        let owner = TimerOwner {
            slot: 3,
            generation: 1,
        };
        let reused = TimerOwner {
            slot: 3,
            generation: 2,
        };
        let mut clock = Clock::with_event_owners(|event: &Option<TimerOwner>| *event);
        let old = clock.schedule_at(Some(owner), Duration(10));
        clock.stop(old);
        assert_eq!(clock.owner_event_count(owner), 1);
        clock.now = Duration(10);
        assert!(
            matches!(clock.advance(Duration(10), Some(Duration(10)), false), Next::Timer { event: Some(value), .. } if value == owner)
        );
        assert_eq!(clock.owner_event_count(owner), 0);
        clock.schedule_at(Some(owner), Duration(20));
        clock.schedule_at(Some(reused), Duration(15));
        clock.stop(old);
        assert_eq!(clock.owner_event_count(owner), 1);
        assert_eq!(clock.owner_event_count(reused), 1);
        clock.advance(Duration(30), None, false);
        assert_eq!(clock.owner_event_count(owner), 1);
        assert_eq!(clock.owner_event_count(reused), 0);
    }

    #[test]
    fn owner_counts_match_queued_event_scan_across_timer_lifecycle() {
        let mut clock = Clock::with_event_owners(|event: &Option<TimerOwner>| *event);
        let mut handles = vec![];
        let mut state = 729_u64;
        for _ in 0..2000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let owner = TimerOwner {
                slot: (state >> 8) as usize % 4,
                generation: (state >> 16) % 5,
            };
            match state % 4 {
                0 | 1 => {
                    let event = (state & 16 != 0).then_some(owner);
                    handles.push(clock.schedule(event, Duration((state >> 24) as i64 & 31)));
                }
                2 if !handles.is_empty() => {
                    clock.stop(handles[(state >> 32) as usize % handles.len()]);
                }
                _ => {
                    clock.advance(clock.now + Duration(11), None, false);
                }
            }
            for slot in 0..4 {
                for generation in 0..5 {
                    let owner = TimerOwner { slot, generation };
                    let scanned = clock
                        .events()
                        .filter(|event| **event == Some(owner))
                        .count();
                    assert_eq!(clock.owner_event_count(owner), scanned);
                }
            }
        }
    }
}
