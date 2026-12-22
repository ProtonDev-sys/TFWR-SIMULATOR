//! Canonical, development-only AST records for original-parser comparisons.
use crate::ast::{BAGS, Form, Id, Literal, Program, Word};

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

pub(crate) fn details(program: &Program, form: &Form) -> (&'static str, String) {
    let words = &program.words;
    let text = |names: &[Word]| {
        let names: Vec<&str> = names.iter().map(|name| &words[*name]).collect();
        names.join("\u{1f}")
    };
    match form {
        Form::Sequence => ("SequenceNode", String::new()),
        Form::Literal(value) => (
            "LiteralNode",
            match value {
                Literal::Number(number) => format!("number:{:016X}", number.get().to_bits()),
                Literal::Bool(value) => format!("bool:{}", u8::from(*value)),
                Literal::None => "none".into(),
                Literal::Text(text) => {
                    format!("text:{}", text_units(&program.texts[*text as usize]))
                }
                Literal::Direction(direction) => format!("direction:{direction}"),
                Literal::Bag(bag) => format!("bag:{}", BAGS[usize::from(*bag)]),
                Literal::Resource { bag, name } => {
                    format!("resource:{}.{}", BAGS[usize::from(*bag)], &words[*name])
                }
            },
        ),
        Form::Name(name) => ("ValueNode", words[*name].into()),
        Form::Binary { op, category } => {
            ("BinaryExprNode", format!("{op}\u{1f}{}", *category as u8))
        }
        Form::Unary(op) => ("UnaryExprNode", op.to_string()),
        Form::Comparison(operators) => {
            let operators: Vec<&str> = program
                .operators(*operators)
                .iter()
                .map(|op| &**op)
                .collect();
            ("ComparisonNode", operators.join("\u{1f}"))
        }
        Form::Assignment(op) => ("AssignmentNode", op.to_string()),
        Form::Definition { name, is_static } => (
            "DefNode",
            format!("{}\u{1f}{}", &words[*name], u8::from(*is_static)),
        ),
        Form::Function(function) => {
            let function = &program.functions[*function as usize];
            (
                "FunctionNode",
                format!(
                    "{}\u{1e}{}\u{1e}{}",
                    &words[function.name],
                    text(&function.parameters),
                    text(&function.locals)
                ),
            )
        }
        Form::Import(import) => {
            let import = &program.imports[*import as usize];
            (
                "ImportNode",
                format!(
                    "{}\u{1e}{}\u{1e}{}\u{1e}{}\u{1e}{}",
                    import.modules.join("\u{1f}"),
                    u8::from(import.unpack),
                    u8::from(import.unpack_all),
                    import.variables.join("\u{1f}"),
                    u8::from(import.is_static)
                ),
            )
        }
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
        let (kind, payload) = details(program, &node.form);
        records.push(Record {
            path: path.clone(),
            kind,
            start: node.start,
            end: node.end,
            payload: payload.encode_utf16().collect(),
        });
        for (index, child) in program.children(node).iter().enumerate().rev() {
            stack.push((*child, format!("{path}.{index}")));
        }
        if let Form::For { pattern } = node.form {
            stack.push((pattern, format!("{path}.p")));
        }
    }
    records
}
