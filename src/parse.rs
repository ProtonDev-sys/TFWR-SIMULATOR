use crate::{
    ast::{self, Children, Environment, Form, Id, Literal, Node, Op, Program},
    fxhash::FxHashSet,
    lexer::{self, Kind, Token, Tokens},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub key: String,
    pub start: i32,
    pub end: i32,
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Default)]
struct Bindings {
    vars: FxHashSet<String>,
    globals: FxHashSet<String>,
    root: bool,
}

struct Parser<'a> {
    tokens: Tokens<'a>,
    nodes: Vec<Node>,
    variables: FxHashSet<String>,
    imports: BTreeSet<String>,
    functions: BTreeMap<String, Id>,
    environment: &'a Environment,
}

impl<'a> Parser<'a> {
    fn identifiers(&mut self, error: Option<&str>) -> Result<Vec<String>> {
        let mut names = vec![];
        if self.kind() == Some(Kind::OpenParen) {
            self.consume(Kind::OpenParen)?;
            self.linebreaks();
            names.push(self.take(Some(Kind::Identifier), error, false)?.text());
            self.linebreaks();
            loop {
                if self.kind() != Some(Kind::Comma) {
                    self.take(Some(Kind::CloseParen), error, false)?;
                    break;
                }
                self.consume(Kind::Comma)?;
                self.linebreaks();
                if self.kind() == Some(Kind::CloseParen) {
                    self.consume(Kind::CloseParen)?;
                    break;
                }
                names.push(self.take(Some(Kind::Identifier), error, false)?.text());
                self.linebreaks();
            }
        } else {
            names.push(self.take(Some(Kind::Identifier), error, false)?.text());
            while self.kind() == Some(Kind::Comma) {
                self.consume(Kind::Comma)?;
                names.push(self.take(Some(Kind::Identifier), error, false)?.text());
            }
            if let Some(error) = error
                && self.current().is_some()
                && self.kind() != Some(Kind::Newline)
            {
                return Err(self.error(error));
            }
        }
        Ok(names)
    }
    fn function(&mut self, indentation: i32, global: bool, is_static: bool) -> Result<Id> {
        let token = self.consume(Kind::Def)?;
        let name = self.consume(Kind::Identifier)?.text();
        if self.kind() == Some(Kind::OpenBracket) {
            self.type_list()?;
        }
        self.consume(Kind::OpenParen)?;
        self.linebreaks();
        let mut parameters = vec![];
        let mut defaults = vec![];
        let mut bindings = Bindings::default();
        let mut default_seen = false;
        while self.kind() != Some(Kind::CloseParen) {
            let name = self.consume(Kind::Identifier)?.text();
            parameters.push(name.clone());
            bindings.vars.insert(name.clone());
            self.variables.insert(name);
            self.variable_annotation()?;
            self.linebreaks();
            if self.kind() == Some(Kind::Assign) {
                self.consume(Kind::Assign)?;
                self.linebreaks();
                defaults.push(self.expression(0, true, Kind::NoToken, false)?);
                default_seen = true;
            } else if default_seen {
                return Err(self.span_error(
                    "error_missing_default_parameter",
                    token.start as i32,
                    self.end(),
                ));
            }
            if self.kind() != Some(Kind::Comma) {
                break;
            }
            self.consume(Kind::Comma)?;
            self.linebreaks();
        }
        self.consume(Kind::CloseParen)?;
        if self.kind() == Some(Kind::Arrow) {
            self.consume(Kind::Arrow)?;
            self.type_expression(false)?;
        }
        let colon = self.colon()?;
        let function = self.node(
            Form::Function {
                name: name.clone(),
                parameters,
                locals: BTreeSet::new(),
            },
            token.start as i32,
            colon.end() as i32,
            vec![],
        );
        if global {
            self.functions.insert(name.clone(), function);
        }
        let body = self.block(indentation, &mut bindings, false, true)?;
        self.nodes[function].children = std::iter::once(body)
            .chain(defaults)
            .collect::<Vec<_>>()
            .into();
        if let Form::Function { locals, .. } = &mut self.nodes[function].form {
            *locals = bindings.vars.into_iter().collect();
        }
        Ok(self.at_token(Form::Definition { name, is_static }, &token, [function]))
    }
    fn flow(&mut self, indentation: i32, bindings: &mut Bindings, is_elif: bool) -> Result<Id> {
        let token = self.take(
            Some(if is_elif {
                Kind::Elif
            } else {
                self.kind().unwrap_or(Kind::If)
            }),
            None,
            false,
        )?;
        let conditional = token.kind == Kind::If || token.kind == Kind::Elif;
        let form = match token.kind {
            Kind::While => Form::While,
            Kind::For => {
                let pattern = self.tuple(false, Kind::In, None, false)?;
                self.pattern(pattern, bindings)?;
                self.take(Some(Kind::In), Some("error_invalid_for_syntax"), false)?;
                Form::For { pattern }
            }
            _ => Form::If,
        };
        let condition = self.tuple(false, Kind::CloseParen, None, false)?;
        if self.kind() == Some(Kind::Assign) {
            return Err(self.error("error_unexpected_assign"));
        }
        self.colon()?;
        let body = self.block(indentation, bindings, false, false)?;
        let mut children = vec![condition, body];
        if conditional && self.look() == Some(Kind::Else) && self.indentation()? == indentation {
            self.take(Some(Kind::Newline), Some("error_new_line_expected"), false)?;
            self.consume(Kind::Else)?;
            self.colon()?;
            children.push(self.block(indentation, bindings, false, false)?);
        } else if conditional
            && self.look() == Some(Kind::Elif)
            && self.indentation()? == indentation
        {
            self.take(Some(Kind::Newline), Some("error_new_line_expected"), false)?;
            children.push(self.flow(indentation, bindings, true)?);
        }
        Ok(self.at_token(form, &token, children))
    }
    fn tuple(
        &mut self,
        linebreaks: bool,
        end: Kind,
        first: Option<Id>,
        leftmost: bool,
    ) -> Result<Id> {
        if first.is_none() && self.kind() == Some(end) {
            let sequence = self.sequence_node(vec![]);
            return Ok(self.node(Form::Tuple, self.start(), self.start(), [sequence]));
        }
        let first = if let Some(first) = first {
            first
        } else {
            self.expression(0, linebreaks, end, leftmost)?
        };
        if self.kind() != Some(Kind::Comma) {
            return Ok(first);
        }
        self.consume(Kind::Comma)?;
        let (sequence, _) = self.sequence(end, false, linebreaks)?;
        let rest = &self.nodes[sequence].children;
        let all: Vec<_> = std::iter::once(first).chain(rest.iter().copied()).collect();
        self.nodes[sequence].children = all.into();
        Ok(self.node(Form::Tuple, self.start(), self.start(), [sequence]))
    }
    fn sequence(&mut self, end: Kind, allow_pairs: bool, linebreaks: bool) -> Result<(Id, bool)> {
        let mut pairs = true;
        let mut children = vec![];
        if linebreaks {
            self.linebreaks();
        }
        if self.kind() != Some(end)
            && (linebreaks || (self.current().is_some() && self.kind() != Some(Kind::Newline)))
        {
            loop {
                let item = self.expression(0, linebreaks, end, false)?;
                if linebreaks {
                    self.linebreaks();
                }
                if self.kind() == Some(Kind::Colon) {
                    if !pairs || !allow_pairs {
                        return Err(self.error("error_invalid_expression"));
                    }
                    self.take(Some(Kind::Colon), Some("error_wrong_dict_literal"), false)?;
                    if linebreaks {
                        self.linebreaks();
                    }
                    children.push(item);
                    children.push(self.expression(0, linebreaks, end, false)?);
                } else {
                    if pairs && !children.is_empty() {
                        return Err(self.error("error_invalid_expression"));
                    }
                    children.push(item);
                    pairs = false;
                }
                if linebreaks {
                    self.linebreaks();
                }
                let comma = self.kind() == Some(Kind::Comma);
                if comma {
                    self.consume(Kind::Comma)?;
                    if linebreaks {
                        self.linebreaks();
                    }
                }
                if self.kind() == Some(end)
                    || (!linebreaks
                        && (self.current().is_none() || self.kind() == Some(Kind::Newline)))
                {
                    break;
                }
                if !comma {
                    return Err(self.error(if linebreaks {
                        "error_expected_close_token"
                    } else {
                        "error_invalid_expression"
                    }));
                }
            }
        }
        Ok((self.sequence_node(children), pairs))
    }
    fn variable_annotation(&mut self) -> Result<()> {
        if self.kind() == Some(Kind::Colon)
            && matches!(self.look(), Some(Kind::String | Kind::Identifier))
        {
            self.consume(Kind::Colon)?;
            self.type_expression(false)?;
        }
        Ok(())
    }
    fn type_expression(&mut self, optional: bool) -> Result<()> {
        if self.kind() == Some(Kind::String) {
            self.consume(Kind::String)?;
            return Ok(());
        }
        if !optional || self.kind() == Some(Kind::Identifier) {
            self.consume(Kind::Identifier)?;
        }
        if self.kind() == Some(Kind::OpenBracket) {
            self.type_list()?;
        }
        if self.kind() == Some(Kind::Union) {
            self.consume(Kind::Union)?;
            self.type_expression(false)?;
        }
        Ok(())
    }
    fn type_list(&mut self) -> Result<()> {
        self.consume(Kind::OpenBracket)?;
        if self.kind() == Some(Kind::OpenParen) {
            self.consume(Kind::OpenParen)?;
            self.consume(Kind::CloseParen)?;
        } else {
            self.type_expression(true)?;
            while self.kind() == Some(Kind::Comma) {
                self.consume(Kind::Comma)?;
                if self.kind() == Some(Kind::CloseBracket) {
                    break;
                }
                self.type_expression(true)?;
            }
        }
        self.consume(Kind::CloseBracket)?;
        Ok(())
    }
    /// The operators of a precedence, except the unary ones.
    fn precedence(kind: Kind) -> Option<usize> {
        Some(match kind {
            Kind::Or => 0,
            Kind::And => 1,
            Kind::Compare | Kind::In => 3,
            Kind::Add => 4,
            Kind::Multiply => 5,
            Kind::Exponent => 7,
            _ => return None,
        })
    }
    /// Parses operators from `lowest` up: `or`, `and`, `not`, comparisons,
    /// sums, products, signs, powers, and then calls and the like. Where `in`
    /// is excluded, no comparison is part of the expression.
    fn expression(
        &mut self,
        lowest: usize,
        linebreaks: bool,
        exclude: Kind,
        leftmost: bool,
    ) -> Result<Id> {
        if linebreaks {
            self.linebreaks();
        }
        // Everything binds the left operand tighter than what comes next, so
        // that is parsed first, and then the operators from the tightest on.
        let prefix = match self.kind() {
            Some(Kind::Not) if lowest <= 2 => Some(2),
            Some(Kind::Add) if lowest <= 6 => Some(6),
            _ => None,
        };
        let (mut left, mut level) = if let Some(level) = prefix {
            let token = self.take(None, None, false)?;
            let value = self.expression(level, linebreaks, Kind::NoToken, false)?;
            let form = Form::Unary(token.op());
            (self.at_token(form, &token, [value]), level - 1)
        } else {
            (self.postfix(linebreaks, leftmost)?, 7)
        };
        loop {
            if linebreaks {
                self.linebreaks();
            }
            // Operators above the last one belong to its right operand.
            let Some(found) = self
                .kind()
                .and_then(Self::precedence)
                .filter(|found| (lowest..=level).contains(found))
                .filter(|found| *found != 3 || exclude != Kind::In)
            else {
                return Ok(left);
            };
            level = found;
            if level == 3 {
                let mut operands = vec![left];
                let mut operators = vec![];
                while matches!(self.kind(), Some(Kind::Compare | Kind::In)) {
                    let token = self.take(None, None, false)?;
                    operators.push(token.op());
                    operands.push(self.expression(4, linebreaks, exclude, false)?);
                }
                left = self.node(
                    Form::Comparison(operators),
                    self.nodes[left].start,
                    self.end(),
                    operands,
                );
                level = 2;
                continue;
            }
            let token = self.take(None, None, false)?;
            let right = self.expression(level + 1, linebreaks, exclude, false)?;
            left = self.at_token(
                Form::Binary {
                    op: token.op(),
                    category: token.kind,
                },
                &token,
                [left, right],
            );
        }
    }
    fn postfix(&mut self, linebreaks: bool, leftmost: bool) -> Result<Id> {
        let mut left = self.atom(leftmost)?;
        if linebreaks {
            self.linebreaks();
        }
        loop {
            match self.kind() {
                Some(Kind::OpenBracket) => {
                    let token = self.consume(Kind::OpenBracket)?;
                    let mut indices = vec![self.slice_index(false)?];
                    if self.kind() == Some(Kind::Colon) {
                        self.consume(Kind::Colon)?;
                        indices.push(self.slice_index(true)?);
                        if self.kind() == Some(Kind::Colon) {
                            self.consume(Kind::Colon)?;
                            self.linebreaks();
                            if self.kind() != Some(Kind::CloseBracket) {
                                indices.push(self.expression(0, true, Kind::NoToken, false)?);
                            }
                        }
                    }
                    self.linebreaks();
                    self.consume(Kind::CloseBracket)?;
                    let sequence = self.sequence_node(indices);
                    left = self.at_token(
                        Form::Binary {
                            op: Op::Borrowed("[]"),
                            category: Kind::OpenParen,
                        },
                        &token,
                        [left, sequence],
                    );
                }
                Some(Kind::OpenParen) => {
                    let token = self.consume(Kind::OpenParen)?;
                    let (arguments, _) = self.sequence(Kind::CloseParen, false, true)?;
                    self.consume(Kind::CloseParen)?;
                    left = self.at_token(Form::Call, &token, [left, arguments]);
                }
                Some(Kind::Dot) => {
                    let token = self.consume(Kind::Dot)?;
                    let name = self.consume(Kind::Identifier)?;
                    if let Form::Literal(Literal::Bag(bag)) = &self.nodes[left].form {
                        let key = crate::case::lower(&name.text(), crate::case::Culture::Invariant);
                        let value = self
                            .environment
                            .members
                            .get(bag)
                            .and_then(|members| members.get(&key))
                            .cloned()
                            .ok_or_else(|| {
                                self.span_error(
                                    "error_invalid_const",
                                    self.nodes[left].start,
                                    self.nodes[left].end,
                                )
                            })?;
                        left = self.node(
                            Form::Literal(value),
                            self.nodes[left].start,
                            name.end() as i32,
                            vec![],
                        );
                    } else {
                        let right = self.at_token(Form::Name(name.text()), &name, vec![]);
                        left = self.at_token(
                            Form::Binary {
                                op: Op::Borrowed("."),
                                category: Kind::Dot,
                            },
                            &token,
                            [left, right],
                        );
                    }
                }
                _ => break,
            }
        }
        Ok(left)
    }
    fn slice_index(&mut self, last: bool) -> Result<Id> {
        self.linebreaks();
        let id = if self.kind() == Some(Kind::Colon)
            || (last && self.kind() == Some(Kind::CloseBracket))
        {
            self.node(
                Form::Literal(Literal::None),
                self.start(),
                self.start(),
                vec![],
            )
        } else {
            let first = self.expression(0, true, Kind::NoToken, false)?;
            if self.kind() == Some(Kind::Colon) {
                first
            } else {
                self.tuple(true, Kind::CloseBracket, Some(first), false)?
            }
        };
        self.linebreaks();
        Ok(id)
    }
    fn atom(&mut self, annotated: bool) -> Result<Id> {
        match self.kind() {
            Some(Kind::OpenParen) => {
                self.consume(Kind::OpenParen)?;
                let value = self.tuple(true, Kind::CloseParen, None, false)?;
                self.linebreaks();
                self.consume(Kind::CloseParen)?;
                Ok(self.node(
                    Form::Bracket,
                    self.nodes[value].start,
                    self.nodes[value].end,
                    [value],
                ))
            }
            Some(Kind::OpenBracket | Kind::OpenBrace) => {
                let token = self.take(None, None, false)?;
                let brace = token.kind == Kind::OpenBrace;
                let (sequence, pairs) = self.sequence(
                    if brace {
                        Kind::CloseBrace
                    } else {
                        Kind::CloseBracket
                    },
                    brace,
                    true,
                )?;
                self.consume(if brace {
                    Kind::CloseBrace
                } else {
                    Kind::CloseBracket
                })?;
                Ok(self.at_token(
                    if !brace {
                        Form::List
                    } else if pairs {
                        Form::Dict
                    } else {
                        Form::Set
                    },
                    &token,
                    [sequence],
                ))
            }
            Some(Kind::Number) => {
                let token = self.consume(Kind::Number)?;
                // Every such integer is a number exactly.
                if token.value.len() <= 15 && token.value.iter().all(|unit| (48..58).contains(unit))
                {
                    let value = token
                        .value
                        .iter()
                        .fold(0, |value: i64, unit| value * 10 + i64::from(unit - 48));
                    let form = Form::Literal(Literal::Number(value as f64));
                    return Ok(self.at_token(form, &token, vec![]));
                }
                let text = token.text();
                if !text
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
                {
                    return Err(self.span_error(
                        "error_invalid_number_format",
                        token.start as i32,
                        token.end() as i32,
                    ));
                }
                let value = crate::decimal::parse_literal(&text).ok_or_else(|| {
                    self.span_error(
                        "error_invalid_number_format",
                        token.start as i32,
                        token.end() as i32,
                    )
                })?;
                Ok(self.at_token(Form::Literal(Literal::Number(value)), &token, vec![]))
            }
            Some(Kind::String) => {
                let token = self.consume(Kind::String)?;
                let value = token.value[1..token.value.len() - 1].to_vec();
                Ok(self.at_token(Form::Literal(Literal::Text(value)), &token, vec![]))
            }
            Some(Kind::Identifier) => {
                let token = self.consume(Kind::Identifier)?;
                if annotated {
                    self.variable_annotation()?;
                }
                let name = token.text();
                let form = ast::constant(&name).map_or_else(|| Form::Name(name), Form::Literal);
                Ok(self.at_token(form, &token, vec![]))
            }
            _ => Err(self.error("error_invalid_expression")),
        }
    }
}

pub fn parse(code: &[u16], environment: &Environment) -> Result<Program> {
    parse_registered(code, environment).0
}

/// Editor workspace registration survives a later syntax error in the same
/// file. Name-error diagnostics consult it without executing/importing a module.
pub fn registered_functions(code: &[u16], environment: &Environment) -> BTreeSet<String> {
    parse_registered(code, environment).1
}
fn parse_registered(
    code: &[u16],
    environment: &Environment,
) -> (Result<Program>, BTreeSet<String>) {
    let code = lexer::normalize(code);
    let mut parser = Parser {
        tokens: Tokens::new(&code),
        // More than most programs need; what is not used costs nothing.
        nodes: Vec::with_capacity(code.len() / 5),
        variables: FxHashSet::default(),
        imports: BTreeSet::new(),
        functions: BTreeMap::new(),
        environment,
    };
    let mut bindings = Bindings {
        root: true,
        ..Bindings::default()
    };
    let root = match parser.block(-1, &mut bindings, true, true) {
        Ok(root) => root,
        Err(error) => return (Err(error), parser.functions.into_keys().collect()),
    };
    if parser.current().is_some() {
        return (
            Err(parser.error("error_code_after_block")),
            parser.functions.into_keys().collect(),
        );
    }
    let names = parser.functions.keys().cloned().collect();
    let tree_size = tree_size(&parser.nodes, root);
    (
        Ok(Program {
            tree_size,
            nodes: parser.nodes,
            root,
            globals: bindings.vars.into_iter().collect(),
            variables: parser.variables.into_iter().collect(),
            wildcard_modules: parser.imports,
            functions: parser.functions,
        }),
        names,
    )
}

/// Nodes a walk of `children` from `root` visits, counting repeats.
fn tree_size(nodes: &[Node], root: Id) -> usize {
    let mut size = 0;
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        size += 1;
        // ForNode's binding pattern is separate from the native Node.slots.
        pending.extend_from_slice(&nodes[id].children);
    }
    size
}

/// Additional source checks performed by CodeWindow after Parser.Parse.
pub fn validate(program: &Program) -> Result<()> {
    let mut pending = vec![(program.root, false)];
    while let Some((id, visited)) = pending.pop() {
        let node = &program.nodes[id];
        if !visited {
            pending.push((id, true));
            for child in node.children.iter().rev() {
                pending.push((*child, false));
            }
            continue;
        }
        let error = |key: &str, start: i32, end: i32| {
            Err(Error {
                key: key.into(),
                start,
                end,
            })
        };
        match &node.form {
            Form::Binary { op, .. } if op == "or" => {
                if matches!(program.nodes[node.children[0]].form, Form::Comparison(_))
                    && matches!(program.nodes[node.children[1]].form, Form::Literal(_))
                {
                    return error("error_nonsensical_or", node.start, node.end);
                }
            }
            Form::If | Form::While => {
                let condition = &program.nodes[node.children[0]];
                if let Form::Literal(Literal::Resource { bag, .. }) = &condition.form {
                    let key = match bag.as_str() {
                        "Items" => Some("error_item_condition"),
                        "Entities" => Some("error_entity_condition"),
                        "Grounds" => Some("error_ground_condition"),
                        "Unlocks" => Some("error_unlock_condition"),
                        _ => None,
                    };
                    if let Some(key) = key {
                        return error(key, condition.start, condition.end);
                    }
                }
            }
            Form::Comparison(operators) => {
                // The original exits on every first-pair path. Later links in
                // a chained comparison are deliberately not examined here.
                if let Some(op) = operators.first() {
                    let left = &program.nodes[node.children[0]];
                    let right = &program.nodes[node.children[1]];
                    let farm = |node: &Node| match &node.form {
                        Form::Literal(Literal::Resource { bag, .. })
                            if matches!(bag.as_str(), "Items" | "Entities" | "Unlocks") =>
                        {
                            Some(bag.clone())
                        }
                        _ => None,
                    };
                    let pair = if let Some(bag) = farm(left) {
                        Some((bag, right))
                    } else {
                        farm(right).map(|bag| (bag, left))
                    };
                    if let Some((bag, other)) = pair
                        && (!matches!(&**op, "==" | "!=" | "in" | "not in")
                            || matches!(
                                other.form,
                                Form::Literal(Literal::Number(_) | Literal::Bool(_))
                            ))
                    {
                        let key = match bag.as_str() {
                            "Items" => "error_compared_item_with_number",
                            "Entities" => "error_compared_entity_with_number",
                            _ => "error_compared_unlock_with_number",
                        };
                        return error(key, node.start, node.end);
                    }
                }
            }
            _ => (),
        }
    }
    Ok(())
}

impl<'a> Parser<'a> {
    fn current(&self) -> Option<Token<'a>> {
        self.tokens.current()
    }
    fn kind(&self) -> Option<Kind> {
        self.tokens.kind()
    }
    fn look(&self) -> Option<Kind> {
        self.tokens.look()
    }
    fn start(&self) -> i32 {
        self.current()
            .map_or(self.tokens.last_index as i32, |t| t.start as i32)
    }
    fn end(&self) -> i32 {
        self.current()
            .map_or(self.tokens.last_index as i32, |t| t.end() as i32)
    }
    fn error(&self, key: &str) -> Error {
        Error {
            key: key.into(),
            start: self.start(),
            end: self.end(),
        }
    }
    fn span_error(&self, key: &str, start: i32, end: i32) -> Error {
        Error {
            key: key.into(),
            start,
            end,
        }
    }
    fn take(&mut self, expected: Option<Kind>, key: Option<&str>, back: bool) -> Result<Token<'a>> {
        let Some(token) = self.current() else {
            return Err(self.error(key.unwrap_or("error_unexpected_token")));
        };
        if expected.is_some_and(|kind| kind != token.kind) {
            return Err(self.span_error(
                key.unwrap_or("error_unexpected_token"),
                token.start as i32 - i32::from(back) + i32::from(token.kind == Kind::Newline),
                if back {
                    token.start as i32
                } else {
                    token.end() as i32
                },
            ));
        }
        self.tokens.advance();
        Ok(token)
    }
    fn consume(&mut self, kind: Kind) -> Result<Token<'a>> {
        self.take(Some(kind), None, false)
    }
    fn node(&mut self, form: Form, start: i32, end: i32, children: impl Into<Children>) -> Id {
        let id = self.nodes.len();
        self.nodes.push(Node {
            form,
            start,
            end,
            children: children.into(),
        });
        id
    }
    fn at_token(&mut self, form: Form, token: &Token, children: impl Into<Children>) -> Id {
        self.node(form, token.start as i32, token.end() as i32, children)
    }
    fn sequence_node(&mut self, children: Vec<Id>) -> Id {
        self.node(Form::Sequence, 0, 0, children)
    }
    fn linebreaks(&mut self) {
        while self.kind() == Some(Kind::Newline) {
            self.tokens.advance();
        }
    }
    fn indentation(&mut self) -> Result<i32> {
        if self.kind() != Some(Kind::Newline) {
            return Err(self.error("error_new_line_expected"));
        }
        while self.look() == Some(Kind::Newline) {
            self.tokens.advance();
        }
        let token = self.current().expect("newline exists");
        let spaces = token.value.iter().filter(|unit| **unit == 32).count();
        let tabs = token.value.iter().filter(|unit| **unit == 9).count();
        if spaces > 0 && tabs > 0 {
            return Err(self.span_error("error_mixed_indentation", self.start() + 1, self.end()));
        }
        Ok((spaces + tabs * 4) as i32)
    }
    fn colon(&mut self) -> Result<Token<'a>> {
        if self.kind() == Some(Kind::Newline) {
            self.take(Some(Kind::Colon), Some("error_missing_colon"), true)?;
        }
        self.consume(Kind::Colon)
    }
    fn block(
        &mut self,
        previous: i32,
        bindings: &mut Bindings,
        global: bool,
        is_static: bool,
    ) -> Result<Id> {
        if global && self.current().is_none() {
            return Ok(self.sequence_node(vec![]));
        }
        if self.kind() != Some(Kind::Newline) {
            return Err(self.error("error_no_statements"));
        }
        let start = self.start() + 1;
        let end = self.end();
        let indentation = self.indentation()?;
        if indentation <= previous {
            return Err(self.span_error("error_not_enough_indentation", start, end));
        }
        let mut children = vec![];
        let mut next_indent = indentation;
        while next_indent == indentation {
            self.consume(Kind::Newline)?;
            children.push(self.statement(indentation, bindings, global, is_static)?);
            if self.kind() != Some(Kind::Newline) {
                break;
            }
            next_indent = self.indentation()?;
        }
        if next_indent > indentation {
            return Err(self.span_error(
                "error_too_much_indentation",
                self.start() + 1,
                self.end(),
            ));
        }
        if !global && children.is_empty() {
            return Err(self.span_error("error_no_statements", self.start() + 1, self.end()));
        }
        Ok(self.sequence_node(children))
    }
    fn statement(
        &mut self,
        indentation: i32,
        bindings: &mut Bindings,
        global: bool,
        is_static: bool,
    ) -> Result<Id> {
        match self.kind() {
            Some(Kind::Def) => {
                let definition = self.function(indentation, global, is_static)?;
                let Form::Definition { name, .. } = self.nodes[definition].form.clone() else {
                    unreachable!()
                };
                self.bind(&name, bindings);
                Ok(definition)
            }
            Some(Kind::Pass | Kind::Break | Kind::Continue | Kind::Return) => {
                let token = self.take(None, None, false)?;
                let form = match token.kind {
                    Kind::Pass => Form::Pass,
                    Kind::Break => Form::Break,
                    Kind::Continue => Form::Continue,
                    _ => Form::Return,
                };
                let mut children = vec![];
                if token.kind == Kind::Return
                    && self.current().is_some()
                    && self.kind() != Some(Kind::Newline)
                {
                    children.push(self.tuple(false, Kind::CloseParen, None, false)?);
                }
                Ok(self.at_token(form, &token, children))
            }
            Some(Kind::Global) => {
                self.consume(Kind::Global)?;
                let token = self.consume(Kind::Identifier)?;
                self.variable_annotation()?;
                let name = token.text();
                if bindings.vars.contains(&name) {
                    return Err(self.span_error(
                        "error_assign_before_global",
                        token.start as i32,
                        token.end() as i32,
                    ));
                }
                bindings.globals.insert(name.clone());
                if bindings.root {
                    bindings.vars.insert(name);
                }
                Ok(self.at_token(Form::Global, &token, vec![]))
            }
            Some(Kind::Import) => {
                let token = self.consume(Kind::Import)?;
                let modules = self.identifiers(Some("error_invalid_import"))?;
                for name in &modules {
                    self.bind(name, bindings);
                }
                Ok(self.node(
                    Form::Import {
                        modules,
                        unpack: false,
                        unpack_all: false,
                        variables: vec![],
                        is_static,
                    },
                    token.start as i32,
                    self.start() - 1,
                    vec![],
                ))
            }
            Some(Kind::From) => {
                let token = self.consume(Kind::From)?;
                let module = self
                    .take(Some(Kind::Identifier), Some("error_invalid_import"), false)?
                    .text();
                self.take(Some(Kind::Import), Some("error_invalid_import"), false)?;
                if self.current().is_some_and(|token| token.is("*")) {
                    if !global {
                        return Err(self.error("error_wildcard_imports_not_allowed_in_function"));
                    }
                    self.consume(Kind::Multiply)?;
                    self.imports.insert(module.clone());
                    return Ok(self.node(
                        Form::Import {
                            modules: vec![module],
                            unpack: true,
                            unpack_all: true,
                            variables: vec![],
                            is_static,
                        },
                        token.start as i32,
                        self.start(),
                        vec![],
                    ));
                }
                let variables = self.identifiers(None)?;
                for name in &variables {
                    self.bind(name, bindings);
                }
                Ok(self.node(
                    Form::Import {
                        modules: vec![module],
                        unpack: true,
                        unpack_all: false,
                        variables,
                        is_static,
                    },
                    token.start as i32,
                    self.start(),
                    vec![],
                ))
            }
            Some(Kind::While | Kind::For | Kind::If) => self.flow(indentation, bindings, false),
            _ => {
                let left = self.tuple(false, Kind::Assign, None, true)?;
                if self.kind() == Some(Kind::Assign) {
                    let token = self.consume(Kind::Assign)?;
                    let right = self.tuple(false, Kind::CloseParen, None, false)?;
                    self.pattern(left, bindings)?;
                    return Ok(self.at_token(Form::Assignment(token.op()), &token, [left, right]));
                }
                if let Form::Name(name) = &self.nodes[left].form
                    && ast::BUILTINS.contains(&name.as_str())
                {
                    let node = &self.nodes[left];
                    return Err(self.span_error("error_not_a_statement2", node.start, node.end));
                }
                Ok(left)
            }
        }
    }
    fn bind(&mut self, name: &str, bindings: &mut Bindings) {
        let add = |names: &mut FxHashSet<String>| {
            if !names.contains(name) {
                names.insert(name.into());
            }
        };
        if !bindings.globals.contains(name) {
            add(&mut bindings.vars);
            if bindings.root {
                add(&mut bindings.globals);
            }
        }
        add(&mut self.variables);
    }
    fn pattern(&mut self, id: Id, bindings: &mut Bindings) -> Result<()> {
        let node = &self.nodes[id];
        match &node.form {
            Form::Name(name) => {
                let name = name.clone();
                self.bind(&name, bindings);
            }
            Form::Tuple | Form::List => {
                for child in self.nodes[node.children[0]].children.clone().iter() {
                    self.pattern(*child, bindings)?;
                }
            }
            Form::Bracket => self.pattern(node.children[0], bindings)?,
            Form::Binary { op, .. }
                if op == "."
                    || (op == "[]" && self.nodes[node.children[1]].children.len() == 1) => {}
            _ => return Err(self.span_error("error_invalid_assign_expr", node.start, node.end)),
        }
        Ok(())
    }
}
