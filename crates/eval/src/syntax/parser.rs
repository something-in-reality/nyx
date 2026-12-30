//! A recursive descent parser, with precedence climbing for operators.

use super::{
    Binding, Formal, Kind, Name, NameKind, Node, Operator, Parameter, Set,
    lexer::{Escape, Lexer, Part, Token},
};
use crate::{
    error::{Error, ErrorKind, Result},
    path::normalize,
    source::{Pos, Source},
    stack::with_stack,
    symbol::{Symbol, Symbols, sym},
};
use bumpalo::Bump;
use std::path::Path;

/// Parses the text of `source`. Relative paths are resolved against `directory`.
pub(crate) fn parse<'a>(
    arena: &'a Bump,
    symbols: &mut Symbols<'_>,
    source: &'a Source,
    directory: &Path,
) -> Result<Node<'a>> {
    let lexer = Lexer::new(&source.text);
    let mut parser =
        Parser { arena, symbols, source, directory, lexer, token: Token::End, start: 0, depth: 0 };
    parser.advance()?;
    let node = parser.expression()?;
    if parser.token != Token::End {
        return Err(parser.unexpected("the end of the expression"));
    }
    Ok(node)
}

/// How deep expressions may be nested.
const MAX_DEPTH: u32 = 10_000;

/// The precedence of the operators that are not binary.
const NEGATE: u8 = 14;
const HAS: u8 = 13;
const NOT: u8 = 8;

/// The operator that a token stands for, its precedence, and the least precedence of an operator in its right operand.
fn binary(token: Token<'_>) -> Option<(Operator, u8, u8)> {
    let Token::Punctuation(symbol) = token else { return None };
    Some(match symbol {
        "->" => (Operator::Implies, 1, 1),
        "||" => (Operator::Or, 2, 3),
        "&&" => (Operator::And, 3, 4),
        "==" => (Operator::Equal, 4, 5),
        "!=" => (Operator::NotEqual, 4, 5),
        "<" => (Operator::Less, 5, 6),
        "<=" => (Operator::LessOrEqual, 5, 6),
        ">" => (Operator::Greater, 5, 6),
        ">=" => (Operator::GreaterOrEqual, 5, 6),
        "//" => (Operator::Update, 6, 6),
        "+" => (Operator::Add, 9, 10),
        "-" => (Operator::Subtract, 9, 10),
        "*" => (Operator::Multiply, 10, 11),
        "/" => (Operator::Divide, 10, 11),
        "++" => (Operator::Concat, 12, 12),
        _ => return None,
    })
}

/// Whether operators of this precedence cannot be chained.
fn is_nonassociative(precedence: u8) -> bool {
    matches!(precedence, 4 | 5)
}

/// A part of an indented string before its indentation is removed.
enum Piece<'a> {
    Text(&'a [u8]),
    Escaped(Escape<'a>),
    Node(Node<'a>),
}

struct Parser<'a, 'p, 's> {
    arena: &'a Bump,
    symbols: &'p mut Symbols<'s>,
    source: &'a Source,
    directory: &'p Path,
    /// Reads what follows `token`.
    lexer: Lexer<'a>,
    token: Token<'a>,
    /// The offset of `token`.
    start: usize,
    depth: u32,
}

impl<'a> Parser<'a, '_, '_> {
    fn pos(&self) -> Pos {
        self.source.at(self.start)
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::new(ErrorKind::Syntax, self.pos(), message)
    }

    fn unexpected(&self, expected: &str) -> Error {
        let found = match self.token {
            Token::End => "the end of the text".into(),
            _ => String::from_utf8_lossy(&self.source.text[self.start..self.lexer.offset])
                .into_owned(),
        };
        self.error(format!("syntax error: expected {expected}, found `{found}`"))
    }

    fn advance(&mut self) -> Result<()> {
        let skipped = self.lexer.skip_trivia();
        self.start = self.lexer.offset;
        self.token = skipped.and_then(|()| self.lexer.token()).map_err(|message| {
            Error::new(ErrorKind::Syntax, self.source.at(self.start), message)
        })?;
        Ok(())
    }

    /// The token after the current one.
    fn peek(&self) -> Token<'a> {
        let mut lexer = self.lexer;
        lexer.skip_trivia().and_then(|()| lexer.token()).unwrap_or(Token::End)
    }

    fn at(&self, symbol: &str) -> bool {
        matches!(self.token, Token::Punctuation(token) if token == symbol)
    }

    /// Skips `symbol` if it is the current token.
    fn eat(&mut self, symbol: &str) -> Result<bool> {
        let found = self.at(symbol);
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.eat(symbol)? { Ok(()) } else { Err(self.unexpected(&format!("`{symbol}`"))) }
    }

    fn expect_token(&mut self, token: Token<'_>, name: &str) -> Result<()> {
        if self.token == token {
            self.advance()
        } else {
            Err(self.unexpected(&format!("`{name}`")))
        }
    }

    fn identifier(&mut self) -> Result<Symbol> {
        let Token::Identifier(name) = self.token else { return Err(self.unexpected("a name")) };
        self.advance()?;
        Ok(self.symbols.intern(name))
    }

    fn node(&self, node: Node<'a>) -> &'a Node<'a> {
        self.arena.alloc(node)
    }

    fn slice<T: Copy>(&self, items: &[T]) -> &'a [T] {
        self.arena.alloc_slice_copy(items)
    }

    /// Runs `parse`, which is a level of the expression, with enough stack.
    fn nested(&mut self, parse: impl FnOnce(&mut Self) -> Result<Node<'a>>) -> Result<Node<'a>> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error("the expression is nested too deeply"));
        }
        let node = with_stack(|| parse(self));
        self.depth -= 1;
        node
    }

    /// Any expression.
    fn expression(&mut self) -> Result<Node<'a>> {
        self.nested(Self::expression_inner)
    }

    fn expression_inner(&mut self) -> Result<Node<'a>> {
        let pos = self.pos();
        let kind = match self.token {
            Token::Identifier(name) if matches!(self.peek(), Token::Punctuation(":" | "@")) => {
                let name = self.symbols.intern(name);
                self.advance()?;
                let parameter =
                    if self.eat("@")? { self.formals(Some(name))? } else { Parameter::Name(name) };
                self.function(parameter)?
            }
            Token::Punctuation("{") if self.is_formals() => {
                let parameter = self.formals(None)?;
                self.function(parameter)?
            }
            Token::Let if self.peek() != Token::Punctuation("{") => {
                self.advance()?;
                let bindings = self.bindings(Token::In)?;
                Kind::Let(bindings, self.body()?)
            }
            Token::With => {
                self.advance()?;
                let scope = self.expression()?;
                self.expect(";")?;
                Kind::With(self.node(scope), self.body()?)
            }
            Token::Assert => {
                self.advance()?;
                let condition = self.expression()?;
                self.expect(";")?;
                Kind::Assert(self.node(condition), self.body()?)
            }
            Token::If => {
                self.advance()?;
                let condition = self.expression()?;
                self.expect_token(Token::Then, "then")?;
                let then = self.expression()?;
                self.expect_token(Token::Else, "else")?;
                let otherwise = self.expression()?;
                Kind::If(self.arena.alloc([condition, then, otherwise]))
            }
            _ => return self.operation(0),
        };
        Ok(Node { pos, kind })
    }

    fn body(&mut self) -> Result<&'a Node<'a>> {
        let body = self.expression()?;
        Ok(self.node(body))
    }

    fn function(&mut self, parameter: Parameter<'a>) -> Result<Kind<'a>> {
        self.expect(":")?;
        Ok(Kind::Lambda(self.arena.alloc(parameter), self.body()?))
    }

    /// Whether the `{` at the current token opens a parameter instead of a set.
    fn is_formals(&self) -> bool {
        let mut lexer = self.lexer;
        let mut next = || lexer.skip_trivia().and_then(|()| lexer.token()).unwrap_or(Token::End);
        match next() {
            Token::Punctuation("...") => true,
            Token::Punctuation("}") => matches!(next(), Token::Punctuation(":" | "@")),
            Token::Identifier(_) => matches!(next(), Token::Punctuation("," | "?" | "}")),
            _ => false,
        }
    }

    /// `{ a, b ? 1, ... }`, with a name before or after it.
    fn formals(&mut self, mut name: Option<Symbol>) -> Result<Parameter<'a>> {
        self.expect("{")?;
        let mut formals = Vec::new();
        let mut ellipsis = false;
        while !self.at("}") {
            if self.eat("...")? {
                ellipsis = true;
                break;
            }
            let pos = self.pos();
            let formal = self.identifier()?;
            let default = if self.eat("?")? { Some(self.expression()?) } else { None };
            formals.push(Formal { pos, name: formal, default });
            if !self.at("}") {
                self.expect(",")?;
            }
        }
        self.expect("}")?;
        if name.is_none() && self.eat("@")? {
            name = Some(self.identifier()?);
        }
        Ok(Parameter::Set { formals: self.slice(&formals), ellipsis, name })
    }

    /// Operators of at least the given precedence and their operands.
    fn operation(&mut self, least: u8) -> Result<Node<'a>> {
        let pos = self.pos();
        let mut left = if self.eat("!")? {
            let operand = self.nested(|parser| parser.operation(NOT))?;
            Node { pos, kind: Kind::Not(self.node(operand)) }
        } else if self.eat("-")? {
            let operand = self.nested(|parser| parser.operation(NEGATE))?;
            Node { pos, kind: Kind::Negate(self.node(operand)) }
        } else {
            self.application()?
        };
        let mut chained = None;
        loop {
            let pos = self.pos();
            if self.at("?") && HAS >= least {
                self.advance()?;
                let path = self.attribute_path()?;
                left = Node { pos, kind: Kind::Has(self.node(left), path) };
                continue;
            }
            let Some((operator, precedence, right)) =
                binary(self.token).filter(|&(_, p, _)| p >= least)
            else {
                return Ok(left);
            };
            if chained == Some(precedence) {
                return Err(self.error("syntax error: comparisons cannot be chained"));
            }
            chained = is_nonassociative(precedence).then_some(precedence);
            self.advance()?;
            let operand = self.nested(|parser| parser.operation(right))?;
            left = Node { pos, kind: Kind::Binary(operator, self.arena.alloc([left, operand])) };
        }
    }

    /// A function and its arguments.
    fn application(&mut self) -> Result<Node<'a>> {
        let function = self.selection()?;
        let mut arguments = Vec::new();
        while self.starts_simple() {
            arguments.push(self.selection()?);
        }
        if arguments.is_empty() {
            return Ok(function);
        }
        Ok(Node {
            pos: function.pos,
            kind: Kind::Call(self.node(function), self.slice(&arguments)),
        })
    }

    fn starts_simple(&self) -> bool {
        match self.token {
            Token::Identifier(_)
            | Token::Int(_)
            | Token::Float(_)
            | Token::Path(_)
            | Token::SearchPath(_)
            | Token::Url(_)
            | Token::Quote
            | Token::Indented
            | Token::Rec
            | Token::Let => true,
            Token::Punctuation(symbol) => matches!(symbol, "(" | "{" | "["),
            _ => false,
        }
    }

    /// `simple.path or default`
    fn selection(&mut self) -> Result<Node<'a>> {
        let subject = self.simple()?;
        if !self.eat(".")? {
            return Ok(subject);
        }
        let path = self.attribute_path()?;
        let default = if self.token == Token::Or {
            self.advance()?;
            let default = self.selection()?;
            Some(self.node(default))
        } else {
            None
        };
        Ok(Node { pos: subject.pos, kind: Kind::Select(self.node(subject), path, default) })
    }

    fn simple(&mut self) -> Result<Node<'a>> {
        let pos = self.pos();
        let kind = match self.token {
            Token::Identifier(name) => Kind::Variable(self.symbols.intern(name)),
            Token::Int(int) => Kind::Int(int),
            Token::Float(float) => Kind::Float(float),
            Token::Url(url) => Kind::String(url),
            Token::SearchPath(name) => Kind::SearchPath(name),
            Token::Path(text) => {
                let kind = self.path(text)?;
                self.advance()?;
                return Ok(Node { pos, kind });
            }
            Token::Quote | Token::Indented => {
                let kind = if self.token == Token::Quote {
                    self.string()?
                } else {
                    self.indented_string()?
                };
                self.advance()?;
                return Ok(Node { pos, kind });
            }
            Token::Punctuation("(") => {
                self.advance()?;
                let node = self.expression()?;
                self.expect(")")?;
                return Ok(node);
            }
            Token::Punctuation("[") => {
                self.advance()?;
                let mut elements = Vec::new();
                while !self.at("]") {
                    elements.push(self.nested(Self::selection)?);
                }
                Kind::List(self.slice(&elements))
            }
            Token::Punctuation("{") => {
                self.advance()?;
                let bindings = self.bindings(Token::Punctuation("}"))?;
                return Ok(Node { pos, kind: Kind::Set(Set { recursive: false, bindings }) });
            }
            Token::Rec => {
                self.advance()?;
                self.expect("{")?;
                let bindings = self.bindings(Token::Punctuation("}"))?;
                return Ok(Node { pos, kind: Kind::Set(Set { recursive: true, bindings }) });
            }
            // `let { …; body = …; }`
            Token::Let => {
                self.advance()?;
                self.expect("{")?;
                let bindings = self.bindings(Token::Punctuation("}"))?;
                let set =
                    self.node(Node { pos, kind: Kind::Set(Set { recursive: true, bindings }) });
                let body = Name { pos, kind: NameKind::Static(sym::BODY) };
                return Ok(Node { pos, kind: Kind::Select(set, self.slice(&[body]), None) });
            }
            _ => return Err(self.unexpected("an expression")),
        };
        self.advance()?;
        Ok(Node { pos, kind })
    }

    /// Definitions up to and including the token `end`.
    fn bindings(&mut self, end: Token<'_>) -> Result<&'a [Binding<'a>]> {
        let mut bindings = Vec::new();
        while self.token != end {
            bindings.push(if self.token == Token::Inherit {
                self.inherit()?
            } else {
                self.definition()?
            });
            self.expect(";")?;
        }
        self.advance()?;
        Ok(self.slice(&bindings))
    }

    fn definition(&mut self) -> Result<Binding<'a>> {
        let path = self.attribute_path()?;
        self.expect("=")?;
        Ok(Binding::Define { path, value: self.expression()? })
    }

    fn inherit(&mut self) -> Result<Binding<'a>> {
        self.advance()?;
        let mut source = None;
        if self.eat("(")? {
            let node = self.expression()?;
            source = Some(self.node(node));
            self.expect(")")?;
        }
        let mut names = Vec::new();
        while !self.at(";") {
            let name = self.name()?;
            let NameKind::Static(symbol) = name.kind else {
                return Err(Error::new(
                    ErrorKind::Syntax,
                    name.pos,
                    "`inherit` takes no dynamic names",
                ));
            };
            names.push((name.pos, symbol));
        }
        Ok(Binding::Inherit { source, names: self.slice(&names) })
    }

    fn attribute_path(&mut self) -> Result<&'a [Name<'a>]> {
        let mut path = vec![self.name()?];
        while self.eat(".")? {
            path.push(self.name()?);
        }
        Ok(self.slice(&path))
    }

    /// `name`, `"name"` or `${name}`.
    fn name(&mut self) -> Result<Name<'a>> {
        let pos = self.pos();
        let node = match self.token {
            Token::Identifier(name) => Node { pos, kind: Kind::String(name) },
            Token::Or => Node { pos, kind: Kind::String(b"or") },
            Token::Quote => Node { pos, kind: self.string()? },
            Token::Punctuation("${") => self.interpolation()?,
            _ => return Err(self.unexpected("an attribute name")),
        };
        self.advance()?;
        let kind = match node.kind {
            Kind::String(name) => NameKind::Static(self.symbols.intern(name)),
            _ => NameKind::Dynamic(self.node(node)),
        };
        Ok(Name { pos, kind })
    }

    /// The expression after `${`. The `}` stays the current token, as the text of a string may follow it.
    fn interpolation(&mut self) -> Result<Node<'a>> {
        self.advance()?;
        let node = self.expression()?;
        if self.at("}") { Ok(node) } else { Err(self.unexpected("`}`")) }
    }

    /// The error of a string without end, which starts at the current token.
    fn in_string<T>(&self, part: Result<T, &'static str>) -> Result<T> {
        part.map_err(|message| self.error(message))
    }

    /// The string that the current token opens. The closing quotes are read, but not the token after them.
    fn string(&mut self) -> Result<Kind<'a>> {
        let mut nodes = Vec::new();
        let mut text = Vec::new();
        loop {
            let part = self.lexer.string_part();
            match self.in_string(part)? {
                Part::Text(raw) => push_with_unix_line_ends(&mut text, raw),
                Part::Escaped(escape) => push_escape(&mut text, &escape),
                Part::Interpolation => {
                    self.push_text(&mut nodes, &mut text);
                    nodes.push(self.interpolation()?);
                }
                Part::End => return Ok(self.concatenation(nodes, text)),
            }
        }
    }

    /// Moves `text` to a node, unless it is empty.
    fn push_text(&self, nodes: &mut Vec<Node<'a>>, text: &mut Vec<u8>) {
        if !text.is_empty() {
            nodes.push(Node { pos: self.pos(), kind: Kind::String(self.slice(text)) });
            text.clear();
        }
    }

    /// The string of `nodes`, followed by `text`.
    fn concatenation(&self, mut nodes: Vec<Node<'a>>, mut text: Vec<u8>) -> Kind<'a> {
        if nodes.is_empty() {
            return Kind::String(self.slice(&text));
        }
        self.push_text(&mut nodes, &mut text);
        Kind::Interpolation(self.slice(&nodes))
    }

    fn indented_string(&mut self) -> Result<Kind<'a>> {
        let mut pieces = Vec::new();
        loop {
            let part = self.lexer.indented_part();
            pieces.push(match self.in_string(part)? {
                Part::Text(text) => Piece::Text(text),
                Part::Escaped(escape) => Piece::Escaped(escape),
                Part::Interpolation => Piece::Node(self.interpolation()?),
                Part::End => break,
            });
        }
        let indentation = indentation(&pieces);
        let mut nodes = Vec::new();
        let mut text = Vec::new();
        // The offset in `text` of the last line, if it has text alone.
        let mut line = None;
        // The spaces to remove before the next other character.
        let mut remaining = indentation;
        for piece in pieces {
            match piece {
                Piece::Text(raw) => {
                    for &byte in raw {
                        match byte {
                            b' ' if remaining > 0 => remaining -= 1,
                            b'\n' => {
                                text.push(byte);
                                line = Some(text.len());
                                remaining = indentation;
                            }
                            _ => {
                                text.push(byte);
                                remaining = if byte == b' ' { remaining } else { 0 };
                            }
                        }
                    }
                }
                Piece::Escaped(escape) => {
                    push_escape(&mut text, &escape);
                    line = None;
                    remaining = if text.ends_with(b"\n") { indentation } else { 0 };
                }
                Piece::Node(node) => {
                    self.push_text(&mut nodes, &mut text);
                    nodes.push(node);
                    (line, remaining) = (None, 0);
                }
            }
        }
        // A last line of spaces, before the closing quotes, is left out.
        if let Some(line) = line.filter(|&line| text[line..].iter().all(|&byte| byte == b' ')) {
            text.truncate(line);
        }
        Ok(self.concatenation(nodes, text))
    }

    /// The path that starts with the current token. Its end is read, but not the token after it.
    fn path(&mut self, text: &'a [u8]) -> Result<Kind<'a>> {
        let mut absolute = match text {
            [b'/', ..] => Vec::new(),
            [b'~', ..] => {
                let home = std::env::home_dir()
                    .ok_or_else(|| self.error("the home directory is not known"))?;
                home.into_os_string().into_encoded_bytes()
            }
            _ => [self.directory.as_os_str().as_encoded_bytes(), b"/"].concat(),
        };
        absolute.extend_from_slice(text.strip_prefix(b"~").unwrap_or(text));
        let mut start = normalize(&absolute);
        let mut slash = text.ends_with(b"/");
        if slash && start != b"/" {
            start.push(b'/');
        }
        let mut nodes = vec![Node { pos: self.pos(), kind: Kind::Path(self.slice(&start)) }];
        loop {
            match self.lexer.path_part() {
                Part::Interpolation => {
                    nodes.push(self.interpolation()?);
                    slash = false;
                }
                Part::Text(text) => {
                    slash = text.ends_with(b"/");
                    if memchr::memmem::find(text, b"//").is_some() {
                        return Err(self.error("the path has an empty component"));
                    }
                    nodes.push(Node { pos: self.pos(), kind: Kind::String(text) });
                }
                _ if slash => return Err(self.error("the path has a trailing slash")),
                _ if nodes.len() == 1 => return Ok(nodes[0].kind),
                _ => return Ok(Kind::PathInterpolation(self.slice(&nodes))),
            }
        }
    }
}

fn push_escape(text: &mut Vec<u8>, escape: &Escape<'_>) {
    match escape {
        Escape::Raw(raw) => text.extend_from_slice(raw),
        Escape::Byte(byte) => text.push(*byte),
    }
}

/// Appends `raw` with `\r\n` and `\r` replaced by `\n`.
fn push_with_unix_line_ends(text: &mut Vec<u8>, raw: &[u8]) {
    for (index, &byte) in raw.iter().enumerate() {
        match byte {
            b'\r' if raw.get(index + 1) == Some(&b'\n') => {}
            b'\r' => text.push(b'\n'),
            _ => text.push(byte),
        }
    }
}

/// The least number of spaces before the first other character of a line. Lines of spaces alone do not count.
fn indentation(pieces: &[Piece<'_>]) -> usize {
    let mut least = usize::MAX;
    // The spaces since the start of the line, or none after another character.
    let mut spaces = Some(0);
    for piece in pieces {
        let text = if let Piece::Text(text) = piece { *text } else { b"." };
        for &byte in text {
            match (byte, spaces) {
                (b'\n', _) => spaces = Some(0),
                (b' ', Some(count)) => spaces = Some(count + 1),
                (_, Some(count)) => {
                    least = least.min(count);
                    spaces = None;
                }
                (_, None) => {}
            }
        }
    }
    least
}
