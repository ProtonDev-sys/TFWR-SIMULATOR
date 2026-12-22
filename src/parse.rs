use crate::{
    ast::{
        BAGS, Children, Environment, Form, Function, Id, Import, Literal, Node, Op, Operators,
        Program, Word, Words,
    },
    lexer::{self, Kind, Token, Tokens},
};
use std::{collections::BTreeSet, sync::LazyLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub key: String,
    pub start: i32,
    pub end: i32,
}
/// Boxed, so that a result fits in registers.
type Result<T> = std::result::Result<T, Box<Error>>;

/// Finds the number of a name by its UTF-16 text.
struct Dictionary {
    /// A name's hash and its number plus one; zero is a free slot.
    slots: Vec<(u32, u32)>,
    words: Words,
}
impl Dictionary {
    /// The names every program has.
    fn new() -> Self {
        static KNOWN: LazyLock<Vec<(u32, u32)>> = LazyLock::new(|| {
            let mut slots = vec![(0, 0); 1 << 11];
            for (number, name) in Words::known().enumerate() {
                let hash = Dictionary::hash(&name.encode_utf16().collect::<Vec<_>>());
                Dictionary::place(&mut slots, (hash, number as u32 + 1));
            }
            slots
        });
        Self {
            slots: KNOWN.clone(),
            words: Words::default(),
        }
    }
    #[inline]
    fn hash(name: &[u16]) -> u32 {
        const SEED: u64 = 0xf135_7aea_2e62_a9c5;
        let (parts, rest) = name.as_chunks::<4>();
        let mut hash = name.len() as u64;
        for &[a, b, c, d] in parts {
            let part = u64::from(a) | u64::from(b) << 16 | u64::from(c) << 32 | u64::from(d) << 48;
            hash = (hash.rotate_left(5) ^ part).wrapping_mul(SEED);
        }
        let mut last = 0;
        for unit in rest {
            last = last << 16 | u64::from(*unit);
        }
        ((hash.rotate_left(5) ^ last).wrapping_mul(SEED) >> 32) as u32
    }
    fn place(slots: &mut [(u32, u32)], slot: (u32, u32)) {
        let mask = slots.len() - 1;
        let mut at = slot.0 as usize & mask;
        while slots[at].1 != 0 {
            at = (at + 1) & mask;
        }
        slots[at] = slot;
    }
    fn word(&mut self, name: &[u16]) -> Word {
        let hash = Self::hash(name);
        let mask = self.slots.len() - 1;
        let mut at = hash as usize & mask;
        loop {
            let (known, number) = self.slots[at];
            if number == 0 {
                break;
            }
            let word = Word::new(number - 1);
            if known == hash && Self::same(&self.words[word], name) {
                return word;
            }
            at = (at + 1) & mask;
        }
        let word = self.words.add(name);
        self.slots[at] = (hash, word.index() as u32 + 1);
        if self.words.count() * 2 > self.slots.len() {
            let mut slots = vec![(0, 0); self.slots.len() * 4];
            for slot in self.slots.iter().filter(|slot| slot.1 != 0) {
                Self::place(&mut slots, *slot);
            }
            self.slots = slots;
        }
        word
    }
    #[inline]
    fn same(text: &str, name: &[u16]) -> bool {
        let mut units = 0;
        let mut bytes = text.bytes();
        for unit in name {
            units |= *unit;
            if bytes.next().map(u16::from) != Some(*unit) {
                // Only names in ASCII have as many bytes as units.
                return units >= 128 && text.encode_utf16().eq(name.iter().copied());
            }
        }
        if units >= 128 {
            return text.encode_utf16().eq(name.iter().copied());
        }
        bytes.next().is_none()
    }
}

/// What a function, or the module, did with a name so far.
const ASSIGNED: u32 = 1;
const GLOBAL: u32 = 2;
/// The function whose body is being parsed, or the module.
struct Scope {
    /// Zero is the module.
    serial: u32,
    /// Where its part of the parser's `assigned` and `replaced` begins.
    assigned: usize,
    replaced: usize,
    /// Its number in the program.
    function: Option<u32>,
}

struct Parser<'a> {
    tokens: Tokens<'a>,
    program: Program,
    dictionary: Dictionary,
    /// Children of the nodes being parsed, those of the innermost last, and
    /// the operators of the comparisons.
    children: Vec<Id>,
    operators: Vec<Op>,
    scope: Scope,
    scopes: u32,
    /// By name: the number of the scope that last used it, times four, and
    /// what that did with it. What another scope did comes back at the end
    /// of the function that replaced it.
    uses: Vec<u32>,
    replaced: Vec<(Word, u32)>,
    /// The names that the current scope, and those around it, assign.
    assigned: Vec<Word>,
    /// By name: whether it is a variable, and the bags it is a member of.
    variables: Vec<bool>,
    members: Vec<u8>,
    /// The members of bags that occur, if there is no environment yet.
    resources: Vec<(u8, Word)>,
    /// Nodes that are not in the tree of children.
    apart: usize,
    /// How many brackets are around what is being parsed.
    brackets: usize,
    environment: Option<&'a Environment>,
    lowered: Vec<u16>,
}

impl<'a> Parser<'a> {
    fn identifiers(&mut self, error: Option<&'static str>) -> Result<Vec<Word>> {
        let mut names = vec![];
        if self.kind() == Some(Kind::OpenParen) {
            self.tokens.advance();
            self.linebreaks();
            names.push(self.identifier(error)?);
            self.linebreaks();
            loop {
                if self.kind() != Some(Kind::Comma) {
                    self.take(Some(Kind::CloseParen), error, false)?;
                    break;
                }
                self.tokens.advance();
                self.linebreaks();
                if self.kind() == Some(Kind::CloseParen) {
                    self.tokens.advance();
                    break;
                }
                names.push(self.identifier(error)?);
                self.linebreaks();
            }
        } else {
            names.push(self.identifier(error)?);
            while self.kind() == Some(Kind::Comma) {
                self.tokens.advance();
                names.push(self.identifier(error)?);
            }
            if let Some(error) = error
                && self.kind().is_some_and(|kind| kind != Kind::Newline)
            {
                return Err(self.error(error));
            }
        }
        Ok(names)
    }
    fn identifier(&mut self, error: Option<&'static str>) -> Result<Word> {
        let token = self.take(Some(Kind::Identifier), error, false)?;
        Ok(self.word(&token))
    }
    fn function(&mut self, indentation: i32, global: bool, is_static: bool) -> Result<Id> {
        let token = self.consume(Kind::Def)?;
        let name = self.identifier(None)?;
        if self.kind() == Some(Kind::OpenBracket) {
            self.type_list()?;
        }
        self.consume(Kind::OpenParen)?;
        self.linebreaks();
        self.scopes += 1;
        let scope = Scope {
            serial: self.scopes,
            assigned: self.assigned.len(),
            replaced: self.replaced.len(),
            function: None,
        };
        let outer = std::mem::replace(&mut self.scope, scope);
        let mut parameters = vec![];
        let children = self.children.len();
        // The body comes before the defaults.
        self.children.push(Id::default());
        while self.kind() != Some(Kind::CloseParen) {
            let name = self.identifier(None)?;
            parameters.push(name);
            self.assign(name);
            self.variable(name);
            self.variable_annotation()?;
            self.linebreaks();
            if self.kind() == Some(Kind::Assign) {
                self.tokens.advance();
                self.linebreaks();
                let default = self.expression(0, true, Kind::NoToken, false)?;
                self.children.push(default);
            } else if self.children.len() > children + 1 {
                return Err(self.span_error(
                    "error_missing_default_parameter",
                    token.start as i32,
                    self.end(),
                ));
            }
            if self.kind() != Some(Kind::Comma) {
                break;
            }
            self.tokens.advance();
            self.linebreaks();
        }
        self.consume(Kind::CloseParen)?;
        if self.kind() == Some(Kind::Arrow) {
            self.tokens.advance();
            self.type_expression(false)?;
        }
        let colon = self.colon()?;
        let number = self.program.functions.len() as u32;
        let node = self.node(
            Form::Function(number),
            token.start as i32,
            colon.end() as i32,
            Children::default(),
        );
        self.scope.function = Some(number);
        if let Some(outer) = outer.function {
            self.program.functions[outer as usize].nests = true;
        }
        self.program.functions.push(Function {
            node,
            name,
            parameters: parameters.into(),
            locals: Box::default(),
            parent: outer.function,
            nests: false,
            imports: false,
            global,
        });
        self.children[children] = self.block(indentation, false, true)?;
        self.program.nodes[node].children = self.children_from(children);
        let words = &self.dictionary.words;
        let locals = &mut self.assigned[self.scope.assigned..];
        locals.sort_unstable_by(|a, b| words[*a].cmp(&words[*b]));
        self.program.functions[number as usize].locals = Box::from(&*locals);
        self.assigned.truncate(self.scope.assigned);
        for (name, uses) in self.replaced.drain(self.scope.replaced..).rev() {
            self.uses[name.index()] = uses;
        }
        self.scope = outer;
        Ok(self.at_token(Form::Definition { name, is_static }, &token, node))
    }
    fn flow(&mut self, indentation: i32, is_elif: bool) -> Result<Id> {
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
                let nodes = self.program.nodes.len();
                let pattern = self.tuple(false, Kind::In, None, false)?;
                self.apart += self.program.nodes.len() - nodes;
                self.pattern(pattern)?;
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
        let body = self.block(indentation, false, false)?;
        let mut otherwise = None;
        if conditional && self.look() == Some(Kind::Else) && self.indentation()? == indentation {
            self.take(Some(Kind::Newline), Some("error_new_line_expected"), false)?;
            self.consume(Kind::Else)?;
            self.colon()?;
            otherwise = Some(self.block(indentation, false, false)?);
        } else if conditional
            && self.look() == Some(Kind::Elif)
            && self.indentation()? == indentation
        {
            self.take(Some(Kind::Newline), Some("error_new_line_expected"), false)?;
            otherwise = Some(self.flow(indentation, true)?);
        }
        let children = match otherwise {
            None => Children::from([condition, body]),
            Some(otherwise) => self.program.list(&[condition, body, otherwise]),
        };
        let id = self.at_token(form, &token, children);
        self.inspect(id);
        Ok(id)
    }
    fn tuple(
        &mut self,
        linebreaks: bool,
        end: Kind,
        first: Option<Id>,
        leftmost: bool,
    ) -> Result<Id> {
        let children = self.children.len();
        if first.is_some() || self.kind() != Some(end) {
            let first = match first {
                Some(first) => first,
                None => self.expression(0, linebreaks, end, leftmost)?,
            };
            if self.kind() != Some(Kind::Comma) {
                return Ok(first);
            }
            self.tokens.advance();
            self.children.push(first);
            self.items(end, false, linebreaks)?;
        }
        let sequence = self.sequence_node(children);
        Ok(self.node(Form::Tuple, self.start(), self.start(), sequence))
    }
    /// Expressions up to `end` as children of a node to come, and whether
    /// they were pairs.
    fn items(&mut self, end: Kind, allow_pairs: bool, linebreaks: bool) -> Result<bool> {
        let mut pairs = true;
        let mut first = true;
        if linebreaks {
            self.linebreaks();
        }
        if self.kind() != Some(end)
            && (linebreaks || self.kind().is_some_and(|kind| kind != Kind::Newline))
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
                    self.tokens.advance();
                    if linebreaks {
                        self.linebreaks();
                    }
                    let value = self.expression(0, linebreaks, end, false)?;
                    self.children.extend([item, value]);
                } else {
                    if pairs && !first {
                        return Err(self.error("error_invalid_expression"));
                    }
                    self.children.push(item);
                    pairs = false;
                }
                first = false;
                if linebreaks {
                    self.linebreaks();
                }
                let comma = self.kind() == Some(Kind::Comma);
                if comma {
                    self.tokens.advance();
                    if linebreaks {
                        self.linebreaks();
                    }
                }
                if self.kind() == Some(end)
                    || (!linebreaks && self.kind().is_none_or(|kind| kind == Kind::Newline))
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
        Ok(pairs)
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
    /// Parses operators from `lowest` up: `or`, `and`, `not`, comparisons,
    /// sums, products, signs, powers, and then calls and the like. Where `in`
    /// is excluded, no comparison is part of the expression.
    fn expression(
        &mut self,
        lowest: u8,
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
            (self.at_token(form, &token, value), level - 1)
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
                .map(|kind| PRECEDENCE[kind as usize])
                .filter(|found| (lowest..=level).contains(found))
                .filter(|found| *found != 3 || exclude != Kind::In)
            else {
                return Ok(left);
            };
            level = found;
            if level == 3 {
                let operands = self.children.len();
                let operators = self.operators.len();
                self.children.push(left);
                while matches!(self.kind(), Some(Kind::Compare | Kind::In)) {
                    let token = self.take(None, None, false)?;
                    self.operators.push(token.op());
                    let operand = self.expression(4, linebreaks, exclude, false)?;
                    self.children.push(operand);
                }
                let all = &mut self.program.operators;
                let first = all.len() as u32;
                all.extend(self.operators.drain(operators..));
                let form = Form::Comparison(Operators {
                    first,
                    count: all.len() as u32 - first,
                });
                let children = self.children_from(operands);
                left = self.node(form, self.program.nodes[left].start, self.end(), children);
                self.inspect(left);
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
            if token.kind == Kind::Or {
                self.inspect(left);
            }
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
                    let indices = self.children.len();
                    let index = self.slice_index(false)?;
                    self.children.push(index);
                    if self.kind() == Some(Kind::Colon) {
                        self.tokens.advance();
                        let index = self.slice_index(true)?;
                        self.children.push(index);
                        if self.kind() == Some(Kind::Colon) {
                            self.tokens.advance();
                            self.linebreaks();
                            if self.kind() != Some(Kind::CloseBracket) {
                                let index = self.expression(0, true, Kind::NoToken, false)?;
                                self.children.push(index);
                            }
                        }
                    }
                    self.linebreaks();
                    self.consume(Kind::CloseBracket)?;
                    let sequence = self.sequence_node(indices);
                    left = self.at_token(
                        Form::Binary {
                            op: Op::INDEX,
                            category: Kind::OpenParen,
                        },
                        &token,
                        [left, sequence],
                    );
                }
                Some(Kind::OpenParen) => {
                    let token = self.consume(Kind::OpenParen)?;
                    let children = self.children.len();
                    self.items(Kind::CloseParen, false, true)?;
                    let arguments = self.sequence_node(children);
                    self.consume(Kind::CloseParen)?;
                    left = self.at_token(Form::Call, &token, [left, arguments]);
                }
                Some(Kind::Dot) => {
                    let token = self.consume(Kind::Dot)?;
                    let name = self.consume(Kind::Identifier)?;
                    if let Form::Literal(Literal::Bag(bag)) = self.program.nodes[left].form {
                        let member = self.member(bag, &name).ok_or_else(|| {
                            self.span_error(
                                "error_invalid_const",
                                self.program.nodes[left].start,
                                self.program.nodes[left].end,
                            )
                        })?;
                        // The bag itself is not part of the tree.
                        let node = &mut self.program.nodes[left];
                        node.form = Form::Literal(Literal::Resource { bag, name: member });
                        node.end = name.end() as i32;
                    } else {
                        let form = Form::Name(self.word(&name));
                        let right = self.at_token(form, &name, Children::default());
                        left = self.at_token(
                            Form::Binary {
                                op: Op::DOT,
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
    /// The name of a member of a bag, which is in lower case, if it exists.
    fn member(&mut self, bag: u8, token: &Token) -> Option<Word> {
        let invariant = crate::case::Culture::Invariant;
        let lower = |unit: &u16| match *unit {
            unit @ 0..128 => u16::from((unit as u8).to_ascii_lowercase()),
            unit => crate::case::lower_unit(unit, invariant),
        };
        self.lowered.clear();
        self.lowered.extend(token.value.iter().map(lower));
        let word = self.dictionary.word(&self.lowered);
        let known = entry(&mut self.members, word);
        if *known & 1 << bag == 0 {
            if let Some(environment) = self.environment {
                let name = &self.dictionary.words[word];
                if !environment.members[usize::from(bag)].contains(name) {
                    return None;
                }
            } else {
                self.resources.push((bag, word));
            }
            *known |= 1 << bag;
        }
        Some(word)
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
                Children::default(),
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
                self.tokens.advance();
                self.brackets += 1;
                self.program.deep |= self.brackets > 200;
                let value = self.tuple(true, Kind::CloseParen, None, false)?;
                self.brackets -= 1;
                self.linebreaks();
                self.consume(Kind::CloseParen)?;
                Ok(self.node(
                    Form::Bracket,
                    self.program.nodes[value].start,
                    self.program.nodes[value].end,
                    value,
                ))
            }
            Some(Kind::OpenBracket | Kind::OpenBrace) => {
                let token = self.take(None, None, false)?;
                let brace = token.kind == Kind::OpenBrace;
                let end = if brace {
                    Kind::CloseBrace
                } else {
                    Kind::CloseBracket
                };
                let children = self.children.len();
                let pairs = self.items(end, brace, true)?;
                let sequence = self.sequence_node(children);
                self.consume(end)?;
                let form = if !brace {
                    Form::List
                } else if pairs {
                    Form::Dict
                } else {
                    Form::Set
                };
                Ok(self.at_token(form, &token, sequence))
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
                    let form = Form::Literal(Literal::Number((value as f64).into()));
                    return Ok(self.at_token(form, &token, Children::default()));
                }
                let text = token.text();
                let digits = |byte: u8| byte.is_ascii_digit() || byte == b'.';
                let value = Some(&text)
                    .filter(|text| text.bytes().all(digits))
                    .and_then(|text| crate::decimal::parse_literal(text))
                    .ok_or_else(|| {
                        self.span_error(
                            "error_invalid_number_format",
                            token.start as i32,
                            token.end() as i32,
                        )
                    })?;
                let form = Form::Literal(Literal::Number(value.into()));
                Ok(self.at_token(form, &token, Children::default()))
            }
            Some(Kind::String) => {
                let token = self.consume(Kind::String)?;
                let text = self.program.texts.len() as u32;
                let value = &token.value[1..token.value.len() - 1];
                self.program.texts.push(value.to_vec());
                let form = Form::Literal(Literal::Text(text));
                Ok(self.at_token(form, &token, Children::default()))
            }
            Some(Kind::Identifier) => {
                let token = self.consume(Kind::Identifier)?;
                if annotated {
                    self.variable_annotation()?;
                }
                let name = self.word(&token);
                let form = name.constant().map_or(Form::Name(name), Form::Literal);
                Ok(self.at_token(form, &token, Children::default()))
            }
            _ => Err(self.error("error_invalid_expression")),
        }
    }
}

/// Between `or` and powers, by the kind of an operator, except unary ones.
const PRECEDENCE: [u8; Kind::Unknown as usize + 1] = {
    let mut levels = [u8::MAX; Kind::Unknown as usize + 1];
    levels[Kind::Or as usize] = 0;
    levels[Kind::And as usize] = 1;
    levels[Kind::Compare as usize] = 3;
    levels[Kind::In as usize] = 3;
    levels[Kind::Add as usize] = 4;
    levels[Kind::Multiply as usize] = 5;
    levels[Kind::Exponent as usize] = 7;
    levels
};

/// A name's value in a table by name.
#[inline]
fn entry<T: Clone + Default>(table: &mut Vec<T>, word: Word) -> &mut T {
    if table.len() <= word.index() {
        table.resize((word.index() + 1).next_power_of_two(), T::default());
    }
    &mut table[word.index()]
}

/// Parses code whose environment may not be known yet.
fn parse_with(
    code: &[u16],
    environment: Option<&Environment>,
) -> (std::result::Result<(), Error>, Program, Vec<(u8, Word)>) {
    let code = lexer::normalize(code);
    let mut parser = Parser {
        tokens: Tokens::new(&code),
        program: Program {
            // More than most programs need; what is not used costs nothing.
            nodes: Vec::with_capacity(code.len() / 4),
            ..Program::default()
        },
        dictionary: Dictionary::new(),
        children: vec![],
        operators: vec![],
        scope: Scope {
            serial: 0,
            assigned: 0,
            replaced: 0,
            function: None,
        },
        scopes: 0,
        uses: vec![],
        replaced: vec![],
        assigned: vec![],
        variables: vec![],
        members: vec![],
        resources: vec![],
        apart: 0,
        brackets: 0,
        environment,
        lowered: vec![],
    };
    let result = parser.module();
    let Parser {
        mut program,
        dictionary,
        resources,
        apart,
        assigned,
        ..
    } = parser;
    program.words = dictionary.words;
    program.globals = assigned;
    // Every node but these is in the tree once.
    program.tree_size = program.nodes.len() - apart;
    let result = result.map(|root| program.root = root);
    (result.map_err(|error| *error), program, resources)
}

pub fn parse(code: &[u16], environment: &Environment) -> std::result::Result<Program, Error> {
    let (result, program, _) = parse_with(code, Some(environment));
    result.map(|()| program)
}

/// Editor workspace registration survives a later syntax error in the same
/// file. Name-error diagnostics consult it without executing/importing a module.
pub fn registered_functions(code: &[u16], environment: &Environment) -> BTreeSet<String> {
    let (_, program, _) = parse_with(code, Some(environment));
    let functions = program.functions.iter().filter(|function| function.global);
    functions
        .map(|function| program.words[function.name].to_owned())
        .collect()
}

/// A program parsed before its environment is known.
pub struct Early {
    result: std::result::Result<Program, Error>,
    /// The members of bags in it, up to the error if there is one.
    resources: Vec<(u8, String)>,
}
impl Early {
    pub fn parse(code: &[u16]) -> Self {
        let (result, program, resources) = parse_with(code, None);
        let name = |(bag, word)| (bag, program.words[word].to_owned());
        Self {
            resources: resources.into_iter().map(name).collect(),
            result: result.map(|()| program),
        }
    }
    /// What `parse` gives for this code, the one that was parsed early.
    pub fn finish(
        self,
        code: &[u16],
        environment: &Environment,
    ) -> std::result::Result<Program, Error> {
        let known =
            |(bag, name): &(u8, String)| environment.members[usize::from(*bag)].contains(name);
        if self.resources.iter().all(known) {
            self.result
        } else {
            // The first unknown member is an error of its own.
            parse(code, environment)
        }
    }
}

/// What `validate` reports of this node on its own.
fn flaw(program: &Program, id: Id) -> Option<Error> {
    let node = &program.nodes[id];
    let error = |key: &str, node: &Node| {
        Some(Error {
            key: key.into(),
            start: node.start,
            end: node.end,
        })
    };
    let child = |index: usize| &program.nodes[program.children(node)[index]];
    let bag = |node: &Node| match node.form {
        Form::Literal(Literal::Resource { bag, .. }) => Some(BAGS[usize::from(bag)]),
        _ => None,
    };
    match node.form {
        Form::Binary { op, .. } if op == "or" => {
            if matches!(child(0).form, Form::Comparison(_))
                && matches!(child(1).form, Form::Literal(_))
            {
                return error("error_nonsensical_or", node);
            }
        }
        Form::If | Form::While => {
            let condition = child(0);
            let key = match bag(condition) {
                Some("Items") => "error_item_condition",
                Some("Entities") => "error_entity_condition",
                Some("Grounds") => "error_ground_condition",
                Some("Unlocks") => "error_unlock_condition",
                _ => return None,
            };
            return error(key, condition);
        }
        Form::Comparison(operators) => {
            // The original exits on every first-pair path. Later links in
            // a chained comparison are deliberately not examined here.
            let op = program.operators(operators).first()?;
            let (left, right) = (child(0), child(1));
            let farm =
                |node| bag(node).filter(|bag| ["Items", "Entities", "Unlocks"].contains(bag));
            let (bag, other) = farm(left)
                .map(|bag| (bag, right))
                .or_else(|| farm(right).map(|bag| (bag, left)))?;
            if !matches!(&**op, "==" | "!=" | "in" | "not in")
                || matches!(
                    other.form,
                    Form::Literal(Literal::Number(_) | Literal::Bool(_))
                )
            {
                let key = match bag {
                    "Items" => "error_compared_item_with_number",
                    "Entities" => "error_compared_entity_with_number",
                    _ => "error_compared_unlock_with_number",
                };
                return error(key, node);
            }
        }
        _ => {}
    }
    None
}

/// Additional source checks performed by CodeWindow after Parser.Parse.
pub fn validate(program: &Program) -> std::result::Result<(), Error> {
    if !program.flawed {
        return Ok(());
    }
    // The first in the order the original visits the nodes. It never visits
    // the pattern of a `for`.
    let mut pending = vec![(program.root, false)];
    while let Some((id, visited)) = pending.pop() {
        if !visited {
            pending.push((id, true));
            let children = program.children(&program.nodes[id]);
            pending.extend(children.iter().rev().map(|child| (*child, false)));
        } else if let Some(error) = flaw(program, id) {
            return Err(error);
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
    #[cold]
    fn error(&self, key: &str) -> Box<Error> {
        self.span_error(key, self.start(), self.end())
    }
    #[cold]
    fn span_error(&self, key: &str, start: i32, end: i32) -> Box<Error> {
        Box::new(Error {
            key: key.into(),
            start,
            end,
        })
    }
    /// Consumes a token of this kind, if one is expected.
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
        let id = Id::new(self.program.nodes.len());
        self.program.nodes.push(Node {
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
    /// The children being parsed from number `first` on.
    fn children_from(&mut self, first: usize) -> Children {
        let children = self.program.list(&self.children[first..]);
        self.children.truncate(first);
        children
    }
    fn sequence_node(&mut self, first: usize) -> Id {
        let children = self.children_from(first);
        self.node(Form::Sequence, 0, 0, children)
    }
    fn word(&mut self, token: &Token) -> Word {
        self.dictionary.word(token.value)
    }
    /// Notes whether `validate` has something to report of a new node.
    fn inspect(&mut self, id: Id) {
        self.program.flawed = self.program.flawed || flaw(&self.program, id).is_some();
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
        let tabs = token.value.iter().filter(|unit| **unit == 9).count();
        // Nothing else follows a line break in its token.
        let spaces = token.value.len() - 1 - tabs;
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
    /// The whole code.
    fn module(&mut self) -> Result<Id> {
        let root = self.block(-1, true, true)?;
        if self.current().is_some() {
            return Err(self.error("error_code_after_block"));
        }
        Ok(root)
    }
    fn block(&mut self, previous: i32, global: bool, is_static: bool) -> Result<Id> {
        if global && self.current().is_none() {
            return Ok(self.sequence_node(self.children.len()));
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
        let children = self.children.len();
        let mut next_indent = indentation;
        while next_indent == indentation {
            self.consume(Kind::Newline)?;
            let statement = self.statement(indentation, global, is_static)?;
            self.children.push(statement);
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
        if !global && self.children.len() == children {
            return Err(self.span_error("error_no_statements", self.start() + 1, self.end()));
        }
        Ok(self.sequence_node(children))
    }
    fn statement(&mut self, indentation: i32, global: bool, is_static: bool) -> Result<Id> {
        match self.kind() {
            Some(Kind::Def) => {
                let definition = self.function(indentation, global, is_static)?;
                let Form::Definition { name, .. } = self.program.nodes[definition].form else {
                    unreachable!()
                };
                self.bind(name);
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
                let children = if token.kind == Kind::Return
                    && self.kind().is_some_and(|kind| kind != Kind::Newline)
                {
                    self.tuple(false, Kind::CloseParen, None, false)?.into()
                } else {
                    Children::default()
                };
                Ok(self.at_token(form, &token, children))
            }
            Some(Kind::Global) => {
                self.tokens.advance();
                let token = self.consume(Kind::Identifier)?;
                self.variable_annotation()?;
                let name = self.word(&token);
                if self.used(name) & ASSIGNED != 0 {
                    return Err(self.span_error(
                        "error_assign_before_global",
                        token.start as i32,
                        token.end() as i32,
                    ));
                }
                *self.usage(name) |= GLOBAL;
                if self.scope.serial == 0 {
                    self.assign(name);
                }
                Ok(self.at_token(Form::Global, &token, Children::default()))
            }
            Some(Kind::Import) => {
                let token = self.consume(Kind::Import)?;
                let modules = self.identifiers(Some("error_invalid_import"))?;
                Ok(self.import(&modules, &token, |modules| Import {
                    modules,
                    unpack: false,
                    unpack_all: false,
                    variables: vec![],
                    is_static,
                    bound: Box::default(),
                }))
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
                    self.program.wildcard_modules.insert(module.clone());
                    return Ok(self.import(&[], &token, |variables| Import {
                        modules: vec![module],
                        unpack: true,
                        unpack_all: true,
                        variables,
                        is_static,
                        bound: Box::default(),
                    }));
                }
                let variables = self.identifiers(None)?;
                Ok(self.import(&variables, &token, |variables| Import {
                    modules: vec![module],
                    unpack: true,
                    unpack_all: false,
                    variables,
                    is_static,
                    bound: Box::default(),
                }))
            }
            Some(Kind::While | Kind::For | Kind::If) => self.flow(indentation, false),
            _ => {
                let left = self.tuple(false, Kind::Assign, None, true)?;
                if self.kind() == Some(Kind::Assign) {
                    let token = self.consume(Kind::Assign)?;
                    let right = self.tuple(false, Kind::CloseParen, None, false)?;
                    self.pattern(left)?;
                    return Ok(self.at_token(Form::Assignment(token.op()), &token, [left, right]));
                }
                let node = &self.program.nodes[left];
                if let Form::Name(name) = node.form
                    && name.builtin().is_some()
                {
                    return Err(self.span_error("error_not_a_statement2", node.start, node.end));
                }
                Ok(left)
            }
        }
    }
    /// The node of an import statement that binds these names.
    fn import(
        &mut self,
        bound: &[Word],
        token: &Token,
        import: impl FnOnce(Vec<String>) -> Import,
    ) -> Id {
        for name in bound {
            self.bind(*name);
        }
        if let Some(function) = self.scope.function {
            self.program.functions[function as usize].imports = true;
        }
        let names = bound.iter().map(|name| self.dictionary.words[*name].into());
        let import = Import {
            bound: bound.into(),
            ..import(names.collect())
        };
        // The position after `import` differs from that after `from`.
        let end = self.start() - i32::from(!import.unpack);
        self.program.imports.push(import);
        self.node(
            Form::Import(self.program.imports.len() as u32 - 1),
            token.start as i32,
            end,
            Children::default(),
        )
    }
    /// What the current scope did with a name so far.
    fn used(&self, name: Word) -> u32 {
        match self.uses.get(name.index()) {
            Some(uses) if uses / 4 == self.scope.serial => uses % 4,
            _ => 0,
        }
    }
    fn usage(&mut self, name: Word) -> &mut u32 {
        let serial = self.scope.serial;
        let uses = entry(&mut self.uses, name);
        if *uses / 4 != serial {
            self.replaced.push((name, *uses));
            *uses = serial * 4;
        }
        uses
    }
    /// The current scope has a variable of this name.
    fn assign(&mut self, name: Word) {
        let uses = self.usage(name);
        if *uses & ASSIGNED == 0 {
            *uses |= ASSIGNED;
            self.assigned.push(name);
        }
    }
    fn variable(&mut self, name: Word) {
        let known = entry(&mut self.variables, name);
        if !*known {
            *known = true;
            self.program.variables.push(name);
        }
    }
    fn bind(&mut self, name: Word) {
        if self.used(name) & GLOBAL == 0 {
            self.assign(name);
            if self.scope.serial == 0 {
                *self.usage(name) |= GLOBAL;
            }
        }
        self.variable(name);
    }
    fn pattern(&mut self, id: Id) -> Result<()> {
        let nodes = &self.program.nodes;
        let node = &nodes[id];
        match node.form {
            Form::Name(name) => self.bind(name),
            Form::Tuple | Form::List => {
                let targets = self.program.children(node)[0];
                for index in 0..self.program.children(&self.program.nodes[targets]).len() {
                    self.pattern(self.program.children(&self.program.nodes[targets])[index])?;
                }
            }
            Form::Bracket => self.pattern(self.program.children(node)[0])?,
            Form::Binary { op, .. }
                if op == Op::DOT
                    || (op == Op::INDEX
                        && self
                            .program
                            .children(&nodes[self.program.children(node)[1]])
                            .len()
                            == 1) => {}
            _ => return Err(self.span_error("error_invalid_assign_expr", node.start, node.end)),
        }
        Ok(())
    }
}
