//! Joins instructions that usually run one after the other.
//!
//! A joined instruction takes the place of its first part and does the work
//! of all of them, which stay where they are: jumps to a later part need no
//! care, and whoever has to stop between the parts asks for the `original`.
//! Only the last part may charge operations, so a step never ends in between
//! while the drone is below its target.
use super::code::{Op, Unit};

/// Whether the global of a comparison is its left side, kept in its name.
pub(super) const LEFT: u16 = 1 << 15;

/// Follows jumps to jumps.
pub(super) fn thread(ops: &mut [Op]) {
    let last = |ops: &[Op], mut target: u32| {
        // Loops without an instruction in between do not exist, but bad code
        // must not hang this.
        for _ in 0..16 {
            match ops.get(target as usize) {
                Some(Op::Jump { target: next }) => target = *next,
                _ => break,
            }
        }
        target
    };
    for at in 0..ops.len() {
        let mut op = ops[at];
        match &mut op {
            Op::Charge { target, .. } | Op::Jump { target } | Op::Break { target, .. } => {
                *target = last(ops, *target);
            }
            Op::CompareJump {
                then, otherwise, ..
            }
            | Op::TestJump {
                then, otherwise, ..
            } => {
                *then = last(ops, *then);
                *otherwise = last(ops, *otherwise);
            }
            Op::Decide { end, .. } => *end = last(ops, *end),
            Op::Next { exit, .. } | Op::NextPair { exit, .. } => *exit = last(ops, *exit),
            _ => continue,
        }
        ops[at] = op;
    }
}

/// Puts joined instructions in front. `locals` is the first register that no
/// variable has; values above it are used once.
pub(super) fn join(ops: &mut [Op], locals: u16) {
    for at in 0..ops.len().saturating_sub(1) {
        let third = ops.get(at + 2).copied();
        if let Some(op) = joined(ops, ops[at], ops[at + 1], third, at, locals) {
            ops[at] = op;
        }
    }
}
fn joined(
    ops: &[Op],
    first: Op,
    second: Op,
    third: Option<Op>,
    at: usize,
    locals: u16,
) -> Option<Op> {
    Some(match (first, second) {
        (Op::Move { to, from: a }, Op::Move { to: next, from: b }) if next == to + 1 => match third
        {
            Some(Op::Move { to: last, from: c }) if last == to + 2 => Op::Move3 { to, a, b, c },
            _ => Op::Move2 { to, a, b },
        },
        (
            Op::Move { to, from },
            Op::ForRange {
                count: 1,
                late: false,
                name,
                base,
            },
        ) if base == to => Op::ForCount { name, from },
        (
            Op::LoadGlobal { to, name },
            Op::CompareJump {
                op,
                then_charges,
                else_charges,
                left,
                right,
                then,
                otherwise,
            },
        ) if to >= locals && name < LEFT && (left == to) != (right == to) => Op::CompareGlobal {
            op,
            then_charges,
            else_charges,
            name: if left == to { name | LEFT } else { name },
            other: if left == to { right } else { left },
            then,
            otherwise,
        },
        (
            Op::LoadGlobal { to, name },
            Op::TestJump {
                then_charges,
                else_charges,
                from,
                then,
                otherwise,
            },
        ) if to >= locals && from == to => Op::TestGlobal {
            then_charges,
            else_charges,
            name,
            then,
            otherwise,
        },
        (Op::LoadGlobal { to: held, name }, Op::Index { to, object, key })
            if held >= locals && object == held && key != held =>
        {
            Op::IndexGlobal { to, name, key }
        }
        (
            Op::MoveGlobal { to, from },
            Op::MoveGlobal {
                to: next,
                from: other,
            },
        ) => Op::MoveGlobal2 {
            to,
            from,
            next,
            other,
        },
        (
            Op::StoreGlobal { name, from },
            Op::StoreGlobal {
                name: next,
                from: other,
            },
        ) => Op::StoreGlobal2 {
            name,
            from,
            next,
            other,
        },
        (Op::Repeat, Op::Jump { target }) => Op::RepeatFrom { target },
        // The end of a `for` body, right before the loop's exit.
        (Op::Jump { target }, _) => match ops[target as usize] {
            Op::Next { to, exit } if exit as usize == at + 1 => Op::NextAgain {
                to,
                body: target + 1,
            },
            Op::NextPair {
                first,
                second,
                exit,
            } if exit as usize == at + 1 => Op::NextPairAgain {
                first,
                second,
                body: target + 1,
            },
            _ => return None,
        },
        _ => return None,
    })
}

impl Unit {
    /// The first part of the instruction at `at`, or the instruction itself.
    #[inline]
    pub(super) fn original(&self, at: usize) -> Op {
        let next = || self.ops[at + 1];
        match self.ops[at] {
            Op::Move2 { to, a, .. } | Op::Move3 { to, a, .. } => Op::Move { to, from: a },
            Op::ForCount { from, .. } => match next() {
                Op::ForRange { base, .. } => Op::Move { to: base, from },
                _ => Op::Abort,
            },
            Op::CompareGlobal { name, .. } => match next() {
                Op::CompareJump { left, right, .. } => Op::LoadGlobal {
                    to: if name & LEFT != 0 { left } else { right },
                    name: name & !LEFT,
                },
                _ => Op::Abort,
            },
            Op::TestGlobal { name, .. } => match next() {
                Op::TestJump { from: to, .. } => Op::LoadGlobal { to, name },
                _ => Op::Abort,
            },
            Op::IndexGlobal { name, .. } => match next() {
                Op::Index { object: to, .. } => Op::LoadGlobal { to, name },
                _ => Op::Abort,
            },
            Op::MoveGlobal2 { to, from, .. } => Op::MoveGlobal { to, from },
            Op::StoreGlobal2 { name, from, .. } => Op::StoreGlobal { name, from },
            Op::RepeatFrom { .. } => Op::Repeat,
            Op::NextAgain { body, .. } | Op::NextPairAgain { body, .. } => {
                Op::Jump { target: body - 1 }
            }
            op => op,
        }
    }
}
