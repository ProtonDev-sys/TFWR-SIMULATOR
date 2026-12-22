//! Drones that only wait.
//!
//! Much of what busy scripts execute is a loop that asks the same questions
//! until an answer changes: `while num_items(Items.Carrot) < 100: pass`. Such
//! a drone changes nothing, so while every answer stays the same, or changes
//! without deciding anything else, all its iterations are alike.
//!
//! A drone that comes back to the same request without having changed the
//! world is rehearsed: one iteration runs on a copy of its registers. If it
//! only reads and ends where it began, its requests, their places and the
//! comparisons their answers took part in describe every iteration (`Wait`).
//! The drone is then put away in front of the loop. Its requests are counted
//! in one go when somebody needs them to be: at the end of the window, or
//! when a request of another drone changes an answer so that a comparison
//! turns out differently. Then the drone runs the iteration it is in again,
//! with the answers it had been given, and goes on as usual.
use super::super::compile::Operator;
use super::code::{CONSTANT, DYNAMIC, Op, SHADOWED, UNKNOWN as NO_FLAG};
use super::rounds::{GRANTED, REPEAT_BITS, Row, drone_of, key, round_of};
use super::*;
use crate::script::number_compare;

/// Instructions one iteration may have, and yields. A step ends after a
/// thousand yields; one between two of these requests never does.
const LENGTH: u32 = 400;
/// Functions one iteration may be inside of.
const NESTED: usize = 32;
/// Requests at the same counter that one iteration may make.
const REPEATS: Round = 6;
/// Iterations of `while` loops without a change before a drone's requests are
/// followed.
pub(super) const TURNS: u32 = 2;
/// Returns to the same request before the loop around it is rehearsed, and
/// the most that failures raise this to.
const PATIENCE: u32 = 1;
const MOST_PATIENCE: u32 = 128;
/// How often requests of others may make the scheduler look at all answers of
/// a waiting drone in vain: at first, and for every iteration that it waits.
const CHECKS: i64 = 8;

/// Requests whose answers a waiting drone can watch.
pub(super) const WATCHED: [bool; ast::BUILTINS.len()] = {
    let mut watched = [false; ast::BUILTINS.len()];
    let codes = [
        builtin::NUM_ITEMS,
        builtin::GET_TIME,
        builtin::CAN_HARVEST,
        builtin::CAN_MOVE,
        builtin::GET_WATER,
        builtin::GET_ENTITY_TYPE,
        builtin::GET_GROUND_TYPE,
        builtin::GET_POS_X,
        builtin::GET_POS_Y,
        builtin::GET_WORLD_SIZE,
        builtin::NUM_DRONES,
        builtin::HAS_FINISHED,
    ];
    let mut index = 0;
    while index < codes.len() {
        watched[codes[index] as usize] = true;
        index += 1;
    }
    watched
};

/// How a number under test follows from an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Same,
    Plus,
    Minus,
    From,
}
/// A value made from the answer of one request and at most one other number.
#[derive(Clone, Copy, Debug)]
struct Held {
    call: u8,
    step: Step,
    by: f64,
}
impl Held {
    #[inline(always)]
    fn value(self, answer: f64) -> f64 {
        match self.step {
            Step::Same => answer,
            Step::Plus => answer + self.by,
            Step::Minus => answer - self.by,
            Step::From => self.by - answer,
        }
    }
}
/// A comparison that took part in the iteration, and how it turned out.
#[derive(Clone, Copy, Debug)]
struct Test {
    held: Held,
    op: Operator,
    /// The answer is on the right.
    right: bool,
    other: f64,
    truth: bool,
}
impl Test {
    #[inline(always)]
    fn holds(self, answer: f64) -> bool {
        let value = self.held.value(answer);
        let (a, b) = if self.right {
            (self.other, value)
        } else {
            (value, self.other)
        };
        ordered(self.op, a, b) == Some(self.truth)
    }
}
/// Compares two numbers.
#[inline(always)]
pub(super) fn ordered(op: Operator, a: f64, b: f64) -> Option<bool> {
    Some(match op {
        Operator::Eq => a == b,
        Operator::Ne => a != b,
        Operator::Gt => a > b,
        Operator::Lt => a < b,
        Operator::Ge => number_compare(a, b) >= 0,
        Operator::Le => number_compare(a, b) <= 0,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Time,
    /// The number of an item in stock.
    Stock(u32),
    /// Anything else. The answer must stay the same.
    Fixed,
}
#[derive(Clone, Copy, Debug)]
struct Call {
    source: Source,
    code: u16,
    count: u8,
    argument: Value,
    /// Operations since the iteration began, and earlier requests there.
    offset: i64,
    repeat: Round,
    cost: i64,
    /// Operations between this request and the next.
    steps: i64,
    answer: Value,
}

/// What the scheduler counts of a `Call`.
#[derive(Clone, Copy)]
struct Turn {
    cost: i32,
    steps: i32,
    repeat: Round,
}

/// A loop that waits, and how far its drone has been counted.
#[derive(Default)]
pub(super) struct Wait {
    calls: Vec<Call>,
    /// The same, once the drone waits.
    turns: Vec<Turn>,
    tests: Vec<Test>,
    /// Registers that hold a changing answer when an iteration ends.
    left: Vec<(u32, Held)>,
    /// Others that hold something else then than before the wait, because the
    /// last iteration went another way.
    set: Vec<(u32, Value)>,
    /// Operations of one iteration.
    period: i64,
    /// Where the wait began.
    began: i64,
    /// The counter at which the current iteration begins, and the requests it
    /// has made.
    head: i64,
    next: usize,
    /// Answers of those.
    answers: Vec<Value>,
    /// Times that others made no difference to what it sees.
    checks: i64,
}

/// Where a drone has been without changing the world.
pub(super) struct Trail {
    /// Iterations of `while` loops since the last change.
    pub turns: u32,
    /// The request it is expected to come back to, and its call depth.
    site: u32,
    depth: u32,
    /// Other requests since then, and how many there may be.
    others: u32,
    most: u32,
    visits: u32,
    patience: u32,
    /// Counters of the last two visits.
    seen: i64,
    before: i64,
}
impl Trail {
    pub fn new() -> Self {
        Self {
            turns: 0,
            site: 0,
            depth: 0,
            others: 0,
            most: 1,
            visits: 0,
            patience: PATIENCE,
            seen: 0,
            before: 0,
        }
    }
    /// The drone may have changed something.
    #[inline(always)]
    pub fn leave(&mut self) {
        self.turns = 0;
        self.site = 0;
    }
    /// Notes a request. True when the loop around it should be rehearsed.
    #[inline(never)]
    pub fn visit(&mut self, site: u32, depth: u32, made: i64) -> bool {
        if self.site == site {
            self.others = 0;
            self.visits += 1;
            self.before = self.seen;
            self.seen = made;
            return self.visits >= self.patience;
        }
        self.look_for(site, depth, made);
        false
    }
    /// Expects the drone at another request instead: the shallowest of its
    /// loop. The longer it does not come back, the longer it has.
    fn look_for(&mut self, site: u32, depth: u32, made: i64) {
        if self.site == 0 {
            self.most = 1;
        } else if depth >= self.depth {
            self.others += 1;
            if self.others < self.most {
                return;
            }
            self.most = self.most.saturating_mul(2);
        }
        self.site = site;
        self.depth = depth;
        self.others = 0;
        self.visits = 0;
        self.seen = made;
    }
    fn failed(&mut self) {
        self.visits = 0;
        self.patience = (self.patience * 2).min(MOST_PATIENCE);
    }
}

/// A stock that waiting drones watch.
struct Guard {
    item: u32,
    amount: f64,
    drones: u32,
}
/// What the scheduler knows about waiting drones.
#[derive(Default)]
pub(super) struct Waiting {
    /// The drones, and those of them that watch more than stocks.
    pub drones: u32,
    looking: u32,
    guards: Vec<Guard>,
    /// Watched stocks that changed in this window: where, and the amount
    /// before.
    changes: Vec<(Key, u32, f64)>,
    /// The last request that changed something.
    changed: Key,
    /// Whether drones may be put away in this window.
    pub open: bool,
    stage: Stage,
}

/// What a rehearsal knows of a register.
#[derive(Clone, Copy, Default)]
struct Note {
    /// Read or written before.
    known: bool,
    held: Option<Held>,
}
struct Level {
    unit: Rc<Unit>,
    pc: usize,
    base: usize,
    to: u16,
    globals: StoreId,
    scope: u32,
}
/// The registers and frames of a rehearsal.
#[derive(Default)]
struct Stage {
    registers: Vec<Value>,
    notes: Vec<Note>,
    /// Registers read before they were written, and what they held.
    needed: Vec<(usize, Value)>,
    levels: Vec<Level>,
}
impl Stage {
    fn read(&mut self, register: usize) -> (Value, Option<Held>) {
        let value = self.registers[register];
        let note = &mut self.notes[register];
        if !note.known {
            note.known = true;
            self.needed.push((register, value));
        }
        (value, note.held)
    }
    fn write(&mut self, register: usize, value: Value, held: Option<Held>) {
        self.registers[register] = value;
        self.notes[register] = Note { known: true, held };
    }
}

impl Wait {
    /// An empty one that keeps the memory.
    pub(super) fn cleared(mut self) -> Self {
        self.calls.clear();
        self.tests.clear();
        self.left.clear();
        self.set.clear();
        self.answers.clear();
        Self {
            calls: self.calls,
            turns: self.turns,
            tests: self.tests,
            left: self.left,
            set: self.set,
            answers: self.answers,
            ..Self::default()
        }
    }
    /// What registers will hold if the drone goes on waiting.
    pub(super) fn values(&self) -> impl Iterator<Item = Value> + '_ {
        self.set.iter().map(|(_, value)| *value)
    }
    /// The iteration depends on the exact answer. False when that answer
    /// keeps changing.
    fn pin(&mut self, held: Option<Held>) -> bool {
        let Some(held) = held else {
            return true;
        };
        let call = &self.calls[held.call as usize];
        match (call.source, call.answer.plain_number()) {
            (Source::Stock(_), Some(amount)) => {
                self.tests.push(Test {
                    held: Held {
                        step: Step::Same,
                        ..held
                    },
                    op: Operator::Eq,
                    right: false,
                    other: amount,
                    truth: true,
                });
                true
            }
            _ => false,
        }
    }
    /// The iteration depends on how this comparison turns out.
    fn test(&mut self, op: Operator, sides: [(Value, Option<Held>); 2], truth: bool) -> bool {
        let [(left, a), (right, b)] = sides;
        let (held, other, right) = match (a, b) {
            (None, None) => return true,
            (Some(held), None) => (held, right.plain_number(), false),
            (None, Some(held)) => (held, left.plain_number(), true),
            (Some(_), Some(_)) => return self.pin(a) && self.pin(b),
        };
        let tested = match op {
            Operator::Lt | Operator::Le | Operator::Gt | Operator::Ge => true,
            // Time passes a point only once, but may never be equal to it.
            Operator::Eq | Operator::Ne => self.calls[held.call as usize].source != Source::Time,
            _ => false,
        };
        match other {
            Some(other) if tested => {
                self.tests.push(Test {
                    held,
                    op,
                    right,
                    other,
                    truth,
                });
                true
            }
            _ => self.pin(Some(held)),
        }
    }
}

impl Engine {
    /// Tries to put `drone` away in front of its request at `made`, which it
    /// has made before. `window` is its current frame.
    #[inline(never)]
    pub(super) fn try_wait(
        &mut self,
        drone: &mut Drone,
        window: &[Value],
        at: usize,
        made: i64,
    ) -> bool {
        // The first request of an iteration must be the drone's first at its
        // counter: the last iteration may have ended with another one there.
        if self.again != 0 || i64::from(drone.event >> REPEAT_BITS) >= made - self.start {
            return false;
        }
        let mut wait = std::mem::take(&mut drone.wait);
        wait.calls.clear();
        wait.tests.clear();
        wait.left.clear();
        wait.set.clear();
        wait.began = made;
        wait.head = made;
        wait.next = 0;
        wait.checks = 0;
        let mut stage = std::mem::take(&mut self.waiting.stage);
        let rehearsed = self.rehearse(drone, window, at, &mut wait, &mut stage);
        self.waiting.stage = stage;
        let alike = matches!(rehearsed, Ok(true)) && wait.period == made - drone.trail.before;
        // A wait that is nearly over is not worth it.
        let end = if alike { self.end_of(&wait) } else { None };
        if !alike || end.is_some_and(|end| end < made + 2 * wait.period) {
            drone.wait = wait;
            drone.trail.failed();
            return false;
        }
        let bit = 1 << drone.id;
        for call in &wait.calls {
            match call.source {
                Source::Time => {}
                Source::Fixed => self.waiting.looking |= bit,
                Source::Stock(item) => {
                    let guards = &mut self.waiting.guards;
                    match guards.iter_mut().find(|guard| guard.item == item) {
                        Some(guard) => guard.drones |= bit,
                        None => guards.push(Guard {
                            item,
                            amount: self.world.stock.items[item as usize],
                            drones: bit,
                        }),
                    }
                }
            }
        }
        wait.turns.clear();
        wait.turns.extend(wait.calls.iter().map(|call| Turn {
            cost: call.cost as i32,
            steps: call.steps as i32,
            repeat: call.repeat,
        }));
        wait.answers.clear();
        wait.answers.resize(wait.calls.len(), Value::Null);
        self.waiting.drones |= bit;
        self.keys.0[drone.id] = self.place_of(drone.id, end);
        self.rounds.step(drone.event, made - drone.mark);
        drone.mark = made;
        drone.wait = wait;
        true
    }
    /// The place of a waiting drone's request at `head`, where it stops
    /// waiting by itself.
    fn place_of(&self, id: usize, head: Option<i64>) -> Key {
        match head {
            Some(head) => key(((head - self.start) as Round) << REPEAT_BITS, id),
            None => NONE,
        }
    }
    /// The iteration of this window in which time decides otherwise, if any.
    fn end_of(&self, wait: &Wait) -> Option<i64> {
        let mut end: Option<i64> = None;
        for test in &wait.tests {
            let index = test.held.call as usize;
            let call = &wait.calls[index];
            if call.source != Source::Time {
                continue;
            }
            let holds = |made: i64| test.holds(self.time(made).seconds());
            if holds(self.target) {
                continue;
            }
            let mut head = wait.head;
            if index < wait.next {
                head += wait.period;
            }
            while head + call.offset <= self.target && holds(head + call.offset) {
                head += wait.period;
            }
            if head + call.offset <= self.target {
                end = Some(end.map_or(head, |end| end.min(head)));
            }
        }
        end
    }
    /// Whether another iteration would still be the same, apart from time.
    fn holds(&mut self, drone: &Drone) -> Fallible<bool> {
        let wait = &drone.wait;
        for test in &wait.tests {
            if let Source::Stock(item) = wait.calls[test.held.call as usize].source
                && !test.holds(self.world.stock.items[item as usize])
            {
                return Ok(false);
            }
        }
        let space = std::mem::replace(&mut self.vm.heap.space, drone.space);
        let mut holds = true;
        for call in &wait.calls {
            if holds && call.source == Source::Fixed {
                let arguments = &[call.argument][..call.count as usize];
                holds = self.look(drone.id, call.code, arguments)? == Some(call.answer);
            }
        }
        self.vm.heap.space = space;
        Ok(holds)
    }

    /// Begins a window.
    pub(super) fn begin_waiting(&mut self) -> Fallible<()> {
        self.waiting.changed = UNKNOWN;
        self.waiting.open = self.freedom.wait;
        self.waiting.changes.clear();
        if self.waiting.drones == 0 {
            return Ok(());
        }
        let mut stirred = self.waiting.looking;
        for guard in &mut self.waiting.guards {
            let amount = self.world.stock.items[guard.item as usize];
            if amount != guard.amount {
                guard.amount = amount;
                stirred |= guard.drones;
            }
        }
        let mut left = self.waiting.drones;
        while left != 0 {
            let id = left.trailing_zeros() as usize;
            left &= left - 1;
            let mut drone = self.drones[id].take().expect("waiting drone");
            drone.event = START;
            let goes_on = stirred >> id & 1 == 0 || self.holds(&drone)?;
            let end = self.end_of(&drone.wait);
            if goes_on && (end != Some(drone.wait.head) || drone.wait.next == 0) {
                self.keys.0[id] = self.place_of(id, end);
            } else {
                self.resume(&mut drone, UNKNOWN);
                self.due |= 1 << id;
            }
            self.drones[id] = Some(drone);
        }
        Ok(())
    }
    /// Ends a window: whoever still waits has waited up to its target.
    pub(super) fn finish_waiting(&mut self) {
        let mut left = self.waiting.drones;
        while left != 0 {
            let id = left.trailing_zeros() as usize;
            left &= left - 1;
            let mut drone = self.drones[id].take().expect("waiting drone");
            self.catch_up(&mut drone, GRANTED);
            self.ops[id] = (self.target + 1) as f64;
            self.drones[id] = Some(drone);
        }
    }
    /// The request at `place` may have changed the world. Drones for which
    /// that makes a difference run again.
    #[inline(always)]
    pub(super) fn stirred(&mut self, place: Key) -> Fallible<()> {
        if self.waiting.drones == 0 {
            return Ok(());
        }
        self.stir(place)
    }
    #[inline(never)]
    fn stir(&mut self, place: Key) -> Fallible<()> {
        self.waiting.changed = place;
        let mut stirred = self.waiting.looking;
        for guard in &mut self.waiting.guards {
            let amount = self.world.stock.items[guard.item as usize];
            if amount != guard.amount {
                let change = (place, guard.item, guard.amount);
                self.waiting.changes.push(change);
                guard.amount = amount;
                stirred |= guard.drones;
            }
        }
        let now = self.start + i64::from(round_of(place) >> REPEAT_BITS);
        while stirred != 0 {
            let id = stirred.trailing_zeros() as usize;
            stirred &= stirred - 1;
            let mut drone = self.drones[id].take().expect("waiting drone");
            let wait = &mut drone.wait;
            // A stock is only a number to compare.
            wait.checks += i64::from(self.waiting.looking >> id & 1);
            // Asking on is less work than that many looks at a long loop.
            let vain = (wait.checks - CHECKS) * wait.period > CHECKS * (now - wait.began);
            if vain || !self.holds(&drone)? {
                self.resume(&mut drone, place);
                self.due |= 1 << id;
            }
            if vain {
                drone.trail.patience = MOST_PATIENCE;
            }
            self.drones[id] = Some(drone);
        }
        Ok(())
    }
    /// Lets every waiting drone run again, with the requests before `until`
    /// done.
    pub(super) fn resume_all(&mut self, until: Key) {
        while self.waiting.drones != 0 {
            let id = self.waiting.drones.trailing_zeros() as usize;
            let mut drone = self.drones[id].take().expect("waiting drone");
            self.resume(&mut drone, until);
            self.due |= 1 << id;
            self.drones[id] = Some(drone);
        }
    }
    /// Stops waiting for the rest of the window, where the place of a drone
    /// depends on the rounds of all others.
    #[cold]
    pub(super) fn stop_waiting(&mut self) {
        self.waiting.open = false;
        self.resume_all(self.waiting.changed);
    }
    /// A drone stops waiting. Its requests before `until` are done.
    pub(super) fn resume(&mut self, drone: &mut Drone, until: Key) {
        self.catch_up(drone, until);
        let bit = 1 << drone.id;
        self.keys.0[drone.id] = NONE;
        self.waiting.drones &= !bit;
        self.waiting.looking &= !bit;
        self.waiting.guards.retain_mut(|guard| {
            guard.drones &= !bit;
            guard.drones != 0
        });
        let wait = &drone.wait;
        drone.yields = 0;
        drone.replay = wait.next as u32;
        if wait.next == 0 {
            // The way to the next iteration may still lie ahead.
            drone.ops = drone.mark;
            drone.pending.units = (wait.head - drone.mark) as u32;
        } else {
            drone.ops = wait.head;
        }
        drone.trail.leave();
        if wait.head - wait.began < 3 * wait.period {
            drone.trail.failed();
        } else {
            drone.trail.patience = PATIENCE;
        }
    }
    /// Counts the requests of a waiting drone before `until`.
    fn catch_up(&mut self, drone: &mut Drone, until: Key) {
        let id = drone.id;
        let wait = &mut drone.wait;
        let (first, done) = (wait.head, wait.next);
        let (mut head, mut next) = (first, done);
        // The last round it can still take part in.
        let last = ((self.target - self.start) as Round + 1) << REPEAT_BITS;
        let bound = last.min(round_of(until) + Round::from(id < drone_of(until)));
        // The operations up to its next request are counted ahead.
        let mut event = drone.event;
        let mut made = head + wait.calls[next].offset;
        self.rounds.step(event, made - drone.mark);
        let mut row = Row::default();
        loop {
            let turn = wait.turns[next];
            let round = ((made - self.start) as Round) << REPEAT_BITS | turn.repeat;
            if round >= bound {
                break;
            }
            let (cost, steps) = (i64::from(turn.cost), i64::from(turn.steps));
            self.rounds.turn(&mut row, round, cost, steps);
            event = round;
            made += cost + steps;
            next += 1;
            if next == wait.turns.len() {
                next = 0;
                head += wait.period;
            }
        }
        self.rounds.end(row);
        // But this window has no more than one past its target.
        let stop = made.min(self.target + 1);
        self.rounds.step(event, stop - made);
        drone.event = event;
        drone.mark = stop;
        wait.head = head;
        wait.next = next;
        if head != first {
            let base = drone.frame.base as usize;
            for &(register, value) in &wait.set {
                drone.registers[base + register as usize] = value;
            }
            let last = head - wait.period;
            for (register, held) in &wait.left {
                let index = held.call as usize;
                let answer = if last != first || index >= done {
                    self.answer(id, &wait.calls[index], last)
                } else {
                    wait.answers[index]
                };
                let answer = answer.plain_number().expect("numeric answer");
                drone.registers[base + *register as usize] = Value::Number(held.value(answer));
            }
        }
        for index in 0..next {
            if head != first || index >= done {
                wait.answers[index] = self.answer(id, &wait.calls[index], head);
            }
        }
    }
    /// What a waiting drone was told in this window, in the iteration from
    /// `head`.
    fn answer(&self, id: usize, call: &Call, head: i64) -> Value {
        let made = head + call.offset;
        match call.source {
            Source::Fixed => call.answer,
            Source::Time => Value::Number(self.time(made).seconds()),
            Source::Stock(item) => {
                let round = ((made - self.start) as Round) << REPEAT_BITS | call.repeat;
                let place = key(round, id);
                let changes = &self.waiting.changes;
                let later = changes
                    .iter()
                    .find(|(at, changed, _)| *changed == item && *at > place);
                Value::Number(match later {
                    Some((_, _, before)) => *before,
                    None => self.world.stock.items[item as usize],
                })
            }
        }
    }
    /// The next answer of a drone that repeats the iteration it waited in,
    /// and the request's cost.
    pub(super) fn replayed(
        &self,
        drone: &mut Drone,
        code: u16,
        made: i64,
    ) -> Fallible<(Value, i64)> {
        let wait = &drone.wait;
        let index = wait.next - drone.replay as usize;
        let call = &wait.calls[index];
        if call.code != code || made != wait.head + call.offset {
            return abort("a wait went differently");
        }
        let answer = (wait.answers[index], call.cost);
        drone.replay -= 1;
        Ok(answer)
    }

    /// Runs one iteration from the request at `at` on the stage. True when it
    /// changed nothing and came back.
    fn rehearse(
        &mut self,
        drone: &Drone,
        window: &[Value],
        at: usize,
        wait: &mut Wait,
        stage: &mut Stage,
    ) -> Fallible<bool> {
        if drone.depth + NESTED as u32 >= CALL_DEPTH {
            return Ok(false);
        }
        let size = window.len();
        stage.registers.clear();
        stage.registers.extend_from_slice(window);
        stage.notes.clear();
        stage.notes.resize(size, Note::default());
        stage.needed.clear();
        stage.levels.clear();
        let mut level = Level {
            unit: Rc::clone(&drone.frame.unit),
            pc: at,
            base: 0,
            to: 0,
            globals: drone.frame.globals,
            scope: drone.frame.scope,
        };
        let mut ops = wait.head;
        let mut yields = 0;
        for step in 0..LENGTH {
            if step != 0 && level.pc == at && stage.levels.is_empty() {
                wait.period = ops - wait.head;
                return Ok(yields < LENGTH && Self::closes(wait, stage, window));
            }
            let unit = Rc::clone(&level.unit);
            let place = level.pc;
            level.pc += 1;
            let base = level.base;
            macro_rules! get {
                ($operand:expr) => {{
                    let operand = $operand;
                    if operand & CONSTANT == 0 {
                        stage.read(base + operand as usize)
                    } else {
                        (unit.constants[(operand & !CONSTANT) as usize], None)
                    }
                }};
            }
            macro_rules! set {
                ($register:expr, $value:expr, $held:expr) => {{
                    let (value, held) = ($value, $held);
                    stage.write(base + $register as usize, value, held)
                }};
            }
            // A value on which anything may depend.
            macro_rules! exact {
                ($operand:expr) => {{
                    let (value, held) = get!($operand);
                    if !wait.pin(held) {
                        return Ok(false);
                    }
                    value
                }};
            }
            // Only single operations, as a step can end after any of them.
            macro_rules! charge {
                ($steps:expr) => {{
                    let steps = i64::from($steps);
                    if !(0..=1).contains(&steps) {
                        return Ok(false);
                    }
                    ops += steps;
                }};
            }
            let op = unit.original(place);
            match op {
                Op::Nop => {}
                Op::Yield { count } => yields += u32::from(count),
                Op::Repeat => yields += 1,
                Op::Require { features } => {
                    if self.features & features != features {
                        return Ok(false);
                    }
                }
                Op::Pass => ops += 1,
                Op::Charge { count, target } => {
                    ops += i64::from(count);
                    level.pc = target as usize;
                }
                Op::Jump { target } => level.pc = target as usize,
                Op::Move { to, from } => {
                    let (value, held) = get!(from);
                    set!(to, value, held);
                }
                Op::Check { register } => {
                    if get!(register).0 == Value::Unassigned {
                        return Ok(false);
                    }
                }
                Op::LoadGlobal { to, name } => {
                    let name = &unit.names[name as usize];
                    let (value, _) = global(&self.vm.heap, level.globals, name)?;
                    set!(to, value, None);
                }
                Op::LoadGlobalFlag { to, name } => {
                    let name = &unit.names[name as usize];
                    let (value, flags) = global(&self.vm.heap, level.globals, name)?;
                    let is_static = flags.get().is_static();
                    set!(to, value, None);
                    set!(to + 1, Value::Bool(is_static), None);
                }
                Op::LoadScope { to, hops, slot } | Op::LoadScopeFlag { to, hops, slot } => {
                    let scope = self.vm.hop(level.scope, hops);
                    let local = self.vm.scopes[scope as usize].locals[slot as usize];
                    if local.value == Value::Unassigned {
                        return Ok(false);
                    }
                    set!(to, local.value, None);
                    if let Op::LoadScopeFlag { .. } = op {
                        set!(to + 1, Value::Bool(local.is_static), None);
                    }
                }
                Op::Add { to, left, right } | Op::Sub { to, left, right } => {
                    let add = matches!(op, Op::Add { .. });
                    let ((a, first), (b, second)) = (get!(left), get!(right));
                    let (Some(x), Some(y)) = (a.plain_number(), b.plain_number()) else {
                        return Ok(false);
                    };
                    let whole = |held: Held| held.step == Step::Same;
                    let held = match (first, second) {
                        (None, None) => None,
                        (Some(held), None) if whole(held) => Some(Held {
                            step: if add { Step::Plus } else { Step::Minus },
                            by: y,
                            ..held
                        }),
                        (None, Some(held)) if whole(held) => Some(Held {
                            step: if add { Step::Plus } else { Step::From },
                            by: x,
                            ..held
                        }),
                        _ if wait.pin(first) && wait.pin(second) => None,
                        _ => return Ok(false),
                    };
                    set!(to, Value::Number(if add { x + y } else { x - y }), held);
                    ops += 1;
                }
                Op::Mul { to, left, right } => {
                    let (a, b) = (exact!(left), exact!(right));
                    let (Some(a), Some(b)) = (a.plain_number(), b.plain_number()) else {
                        return Ok(false);
                    };
                    set!(to, Value::Number(a * b), None);
                    ops += 1;
                }
                Op::Not { to, from } => {
                    let truth = self.truth(exact!(from))?;
                    set!(to, Value::Bool(!truth), None);
                }
                Op::Compare {
                    op,
                    to,
                    left,
                    right,
                } => {
                    let sides = [get!(left), get!(right)];
                    let (truth, steps) = self.compare(op, sides[0].0, sides[1].0)?;
                    if !wait.test(op, sides, truth) {
                        return Ok(false);
                    }
                    set!(to, Value::Bool(truth), None);
                    charge!(steps);
                }
                Op::CompareJump {
                    op,
                    then_charges,
                    else_charges,
                    left,
                    right,
                    then,
                    otherwise,
                } => {
                    let sides = [get!(left), get!(right)];
                    let (truth, steps) = self.compare(op, sides[0].0, sides[1].0)?;
                    if !wait.test(op, sides, truth) {
                        return Ok(false);
                    }
                    charge!(steps);
                    let (units, target) = if truth {
                        (then_charges, then)
                    } else {
                        (else_charges, otherwise)
                    };
                    ops += i64::from(units);
                    level.pc = target as usize;
                }
                Op::TestJump {
                    then_charges,
                    else_charges,
                    from,
                    then,
                    otherwise,
                } => {
                    let (units, target) = if self.truth(exact!(from))? {
                        (then_charges, then)
                    } else {
                        (else_charges, otherwise)
                    };
                    ops += i64::from(units);
                    level.pc = target as usize;
                }
                Op::Decide { and, to, from, end } => {
                    let value = exact!(from);
                    if self.truth(value)? != and {
                        set!(to, value, None);
                        ops += 1;
                        level.pc = end as usize;
                    }
                }
                Op::Index { to, object, key } => {
                    let (object, key) = (exact!(object), exact!(key));
                    let Some((value, steps)) = self.vm.heap.subscript(object, key) else {
                        return Ok(false);
                    };
                    set!(to, value, None);
                    charge!(steps);
                }
                Op::Method {
                    base: to,
                    object,
                    member,
                    flag,
                } => {
                    let object = exact!(object);
                    let name = &unit.names[(member & !SHADOWED) as usize];
                    let flag = match flag {
                        DYNAMIC => Value::Bool(false),
                        NO_FLAG => return Ok(false),
                        register => exact!(register),
                    };
                    if !matches!(self.vm.heap.get(object), Some(Object::Module(_))) {
                        return Ok(false);
                    }
                    let (value, is_static, _, steps) =
                        self.attribute(level.globals, object, name, false, flag)?;
                    set!(to, value, None);
                    set!(to + 1, Value::Bool(is_static), None);
                    set!(to + 2, Value::Null, None);
                    ops += steps;
                }
                Op::Call { base, count, to } => {
                    let (function, flag) = (exact!(base), exact!(base + 1));
                    if exact!(base + 2) != Value::Null {
                        return Ok(false);
                    }
                    let callee = self.go_down(&mut level, stage, function, base + 3, count, to)?;
                    let (Some(owed), Is::Bool(free)) = (callee, flag.kind()) else {
                        return Ok(false);
                    };
                    ops += i64::from(!free);
                    yields += owed;
                }
                Op::CallGlobal {
                    name,
                    base,
                    count,
                    to,
                } => {
                    let name = &unit.names[name as usize];
                    let (function, flags) = global(&self.vm.heap, level.globals, name)?;
                    let free = flags.get().is_static();
                    let callee = self.go_down(&mut level, stage, function, base, count, to)?;
                    let Some(owed) = callee else {
                        return Ok(false);
                    };
                    ops += i64::from(!free);
                    yields += owed;
                }
                Op::Return { from } => {
                    let (value, held) = get!(from);
                    let to = level.to as usize;
                    let Some(caller) = stage.levels.pop() else {
                        return Ok(false);
                    };
                    level = caller;
                    stage.write(level.base + to, value, held);
                }
                Op::End => {
                    let to = level.to as usize;
                    let Some(caller) = stage.levels.pop() else {
                        return Ok(false);
                    };
                    level = caller;
                    stage.write(level.base + to, Value::None, None);
                }
                Op::BuiltinFlag { code, to, .. } if self.ready[code as usize] => {
                    set!(to, Value::Bool(true), None);
                }
                Op::Builtin {
                    code,
                    count,
                    to,
                    first,
                    second,
                    ..
                } if self.ready[code as usize] => {
                    let code = u16::from(code);
                    let mut arguments = [Value::Null; 2];
                    if count > 0 {
                        arguments[0] = exact!(first);
                    }
                    if count > 1 {
                        arguments[1] = exact!(second);
                    }
                    let arguments = &arguments[..count as usize];
                    if !WATCHED[code as usize] {
                        if !matches!(
                            code,
                            builtin::LEN | builtin::ABS | builtin::MIN | builtin::MAX
                        ) {
                            return Ok(false);
                        }
                        let result = self.vm.compute(code, arguments, &mut self.host)?;
                        let Some(result) = result else {
                            return Ok(false);
                        };
                        set!(to, result.value, None);
                        charge!(result.steps);
                        continue;
                    }
                    let Some(answer) = self.ask(drone.id, wait, code, arguments, ops)? else {
                        return Ok(false);
                    };
                    let held = (wait.calls[wait.calls.len() - 1].source != Source::Fixed)
                        .then_some(Held {
                            call: (wait.calls.len() - 1) as u8,
                            step: Step::Same,
                            by: 0.0,
                        });
                    set!(to, answer, held);
                    ops += i64::from(code != builtin::GET_TIME);
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }
    /// Answers a rehearsed request as the world is now, and notes it.
    fn ask(
        &mut self,
        id: usize,
        wait: &mut Wait,
        code: u16,
        arguments: &[Value],
        ops: i64,
    ) -> Fallible<Option<Value>> {
        let offset = ops - wait.head;
        let repeat = match wait.calls.last() {
            Some(call) if call.offset == offset => call.repeat + 1,
            _ => 0,
        };
        if repeat > REPEATS || arguments.len() > 1 || wait.calls.len() >= u8::MAX as usize {
            return Ok(None);
        }
        let (source, answer) = if code == builtin::GET_TIME {
            if !arguments.is_empty() {
                return Ok(None);
            }
            (Source::Time, Value::Number(self.time(ops).seconds()))
        } else {
            let Some(answer) = self.look(id, code, arguments)? else {
                return Ok(None);
            };
            let source = match arguments {
                [item]
                    if code == builtin::NUM_ITEMS
                        && let Is::Resource { index, .. } = item.kind() =>
                {
                    Source::Stock(index)
                }
                _ => Source::Fixed,
            };
            (source, answer)
        };
        // The handle of a drone lives as long as what the loop read it from.
        let plain = |value: &Value| value.object().is_none() || code == builtin::HAS_FINISHED;
        if answer.object().is_some() || !arguments.iter().all(plain) {
            return Ok(None);
        }
        wait.calls.push(Call {
            source,
            code,
            count: arguments.len() as u8,
            argument: arguments.first().copied().unwrap_or(Value::Null),
            offset,
            repeat,
            cost: i64::from(source != Source::Time),
            steps: 0,
            answer,
        });
        Ok(Some(answer))
    }
    /// Whether the next iteration begins as this one did.
    fn closes(wait: &mut Wait, stage: &Stage, window: &[Value]) -> bool {
        let size = window.len();
        if wait
            .calls
            .last()
            .is_none_or(|call| call.offset >= wait.period)
        {
            return false;
        }
        for &(register, value) in &stage.needed {
            if register >= size
                || stage.registers[register] != value
                || !wait.pin(stage.notes[register].held)
            {
                return false;
            }
        }
        for (register, note) in stage.notes[..size].iter().enumerate() {
            if let Some(held) = note.held {
                wait.left.push((register as u32, held));
            } else if note.known && stage.registers[register] != window[register] {
                wait.set.push((register as u32, stage.registers[register]));
            }
        }
        let mut end = wait.period;
        for call in wait.calls.iter_mut().rev() {
            call.steps = end - call.offset - call.cost;
            end = call.offset;
        }
        true
    }
    /// Enters a script function in a rehearsal. Returns its yields.
    fn go_down(
        &mut self,
        level: &mut Level,
        stage: &mut Stage,
        function: Value,
        first: u16,
        count: u16,
        to: u16,
    ) -> Fallible<Option<u32>> {
        let Some(Object::Function(function)) = self.vm.heap.get(function) else {
            return Ok(None);
        };
        let Implementation::Script { node, .. } = function.implementation else {
            return Ok(None);
        };
        let Some(lexical) = function.lexical_scope else {
            return Ok(None);
        };
        if function.method_object.is_some() || stage.levels.len() >= NESTED {
            return Ok(None);
        }
        let node = node as usize;
        let unit = self.function_unit(node)?;
        if unit.captures {
            return Ok(None);
        }
        let base = level.base + first as usize;
        let end = base + unit.size as usize;
        if stage.registers.len() < end {
            stage.registers.resize(end, Value::Null);
            stage.notes.resize(end, Note::default());
        }
        let (scope, globals) = self.enter(
            &unit,
            lexical,
            &mut stage.registers[base..end],
            count as usize,
        )?;
        let blank = Note {
            known: true,
            held: None,
        };
        stage.notes[base + count as usize..end].fill(blank);
        let owed = 1 + u32::from(unit.yields);
        let callee = Level {
            unit,
            pc: 0,
            base,
            to,
            globals,
            scope,
        };
        stage.levels.push(std::mem::replace(level, callee));
        Ok(Some(owed))
    }
}
