//! Canonical, development-only AST records for original-parser comparisons.
use crate::ast::{Form, Id, Literal, Program};

#[derive(Debug)]
pub struct Record {
    pub path: String,
    pub kind: &'static str,
    pub start: i32,
    pub end: i32,
    pub payload: Vec<u16>,
}

pub fn text_units(value: &[u16]) -> String {
    if value.is_empty() {
        "-".into()
    } else {
        value.iter().map(|unit| format!("{unit:04X}")).collect()
    }
}

pub(crate) fn details(form: &Form) -> (&'static str, String) {
    match form {
        Form::Sequence => ("SequenceNode", String::new()),
        Form::Literal(value) => (
            "LiteralNode",
            match value {
                Literal::Number(number) => format!("number:{:016X}", number.to_bits()),
                Literal::Bool(value) => format!("bool:{}", u8::from(*value)),
                Literal::None => "none".into(),
                Literal::Text(text) => format!("text:{}", text_units(text)),
                Literal::Direction(direction) => format!("direction:{direction}"),
                Literal::Bag(name) => format!("bag:{name}"),
                Literal::Resource { bag, name } => format!("resource:{bag}.{name}"),
            },
        ),
        Form::Name(name) => ("ValueNode", name.clone()),
        Form::Binary { op, category } => {
            ("BinaryExprNode", format!("{op}\u{1f}{}", *category as u8))
        }
        Form::Unary(op) => ("UnaryExprNode", op.to_string()),
        Form::Comparison(ops) => ("ComparisonNode", ops.join("\u{1f}")),
        Form::Assignment(op) => ("AssignmentNode", op.to_string()),
        Form::Definition { name, is_static } => {
            ("DefNode", format!("{name}\u{1f}{}", u8::from(*is_static)))
        }
        Form::Function {
            name,
            parameters,
            locals,
        } => (
            "FunctionNode",
            format!(
                "{name}\u{1e}{}\u{1e}{}",
                parameters.join("\u{1f}"),
                locals.iter().cloned().collect::<Vec<_>>().join("\u{1f}")
            ),
        ),
        Form::Import {
            modules,
            unpack,
            unpack_all,
            variables,
            is_static,
        } => (
            "ImportNode",
            format!(
                "{}\u{1e}{}\u{1e}{}\u{1e}{}\u{1e}{}",
                modules.join("\u{1f}"),
                u8::from(*unpack),
                u8::from(*unpack_all),
                variables.join("\u{1f}"),
                u8::from(*is_static)
            ),
        ),
        Form::If => ("BranchNode", "if".into()),
        Form::While => ("BranchNode", "while".into()),
        Form::For { .. } => ("ForNode", String::new()),
        Form::Call => ("CallNode", String::new()),
        Form::Bracket => ("BracketNode", String::new()),
        Form::Tuple => ("TupleNode", String::new()),
        Form::List => ("ListNode", String::new()),
        Form::Set => ("SetNode", String::new()),
        Form::Dict => ("DictNode", String::new()),
        Form::Global => ("GlobalNode", String::new()),
        Form::Pass => ("PassNode", String::new()),
        Form::Break => ("BreakNode", String::new()),
        Form::Continue => ("ContinueNode", String::new()),
        Form::Return => ("ReturnNode", String::new()),
    }
}

pub fn records(program: &Program) -> Vec<Record> {
    let mut records = vec![];
    let mut stack: Vec<(Id, String)> = vec![(program.root, "r".into())];
    while let Some((id, path)) = stack.pop() {
        let node = &program.nodes[id];
        let (kind, payload) = details(&node.form);
        records.push(Record {
            path: path.clone(),
            kind,
            start: node.start,
            end: node.end,
            payload: payload.encode_utf16().collect(),
        });
        for (index, child) in node.children.iter().enumerate().rev() {
            stack.push((*child, format!("{path}.{index}")));
        }
        if let Form::For { pattern } = node.form {
            stack.push((pattern, format!("{path}.p")));
        }
    }
    records
}
