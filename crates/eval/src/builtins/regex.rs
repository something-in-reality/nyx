//! POSIX extended regular expressions with the results of Nix.
//!
//! Which of several matches Nix reports is part of the language, as the groups of a match are values. A match starts at
//! the first position that has one, and:
//!
//! - All alternatives are tried. The longest match is taken, and of several with the same length the first.
//! - A repetition ends only where a further iteration leads to no match, even if a longer match is lost by that. At each
//!   position it does at most two iterations that match nothing.
//!
//! An expression is compiled to a graph of states that is searched in depth. The search remembers its results, so its
//! time is proportional to the states and the length of the text.

use crate::stack::with_stack;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::ops::Range;

/// A compiled regular expression.
#[derive(Debug)]
pub(super) struct Regex {
    states: Vec<State>,
    start: StateId,
    groups: usize,
}

/// The ranges of the whole match and of each group. A group that took no part has none.
pub(super) type Match = Vec<Option<Range<usize>>>;

type StateId = u32;

/// The number of states of the largest expression, which `{…}` can multiply.
const MAX_STATES: usize = 100_000;

#[derive(Clone, Debug)]
enum State {
    /// The end of the expression.
    Accept,
    /// One of a set of bytes.
    Byte(Box<Class>, StateId),
    /// `^`
    TextStart(StateId),
    /// `$`
    TextEnd(StateId),
    Open(usize, StateId),
    Close(usize, StateId),
    Alternatives(StateId, StateId),
    /// A further iteration, or what follows the repetition.
    Repeat(StateId, StateId),
}

type Class = [bool; 256];

/// The syntax of an expression.
#[derive(Debug)]
enum Node {
    Empty,
    Byte(Box<Class>),
    TextStart,
    TextEnd,
    Group(usize, Box<Self>),
    Sequence(Vec<Self>),
    Alternatives(Box<Self>, Box<Self>),
    /// A least and a greatest number of iterations.
    Repeat(Box<Self>, usize, Option<usize>),
}

impl Regex {
    /// Compiles an expression. Returns none if it is invalid.
    pub(super) fn new(pattern: &[u8]) -> Option<Self> {
        let mut parser = Parser { rest: pattern, groups: 0 };
        let node = parser.alternatives()?;
        if !parser.rest.is_empty() {
            return None;
        }
        let mut regex = Self { states: vec![State::Accept], start: 0, groups: parser.groups };
        regex.start = regex.compile(&node, 0)?;
        Some(regex)
    }

    /// Matches the whole text.
    pub(super) fn match_whole(&self, text: &[u8]) -> Option<Match> {
        Search::new(self, text, Some(text.len())).run(0)
    }

    /// The matches in the text from the start to the end.
    pub(super) fn matches(&self, text: &[u8]) -> impl Iterator<Item = Match> {
        let mut last: Option<Range<usize>> = None;
        std::iter::from_fn(move || {
            let mut next = 0;
            if let Some(range) = &last {
                next = range.end;
                if range.is_empty() {
                    // A longer match at the same position comes first.
                    let mut search = Search::new(self, text, None);
                    search.excluded = Some(next);
                    if let Some(found) = search.run(next) {
                        last.clone_from(&found[0]);
                        return Some(found);
                    }
                    next += 1;
                }
            }
            let mut search = Search::new(self, text, None);
            let found = (next..=text.len()).find_map(|start| search.run(start))?;
            last.clone_from(&found[0]);
            Some(found)
        })
    }

    fn add(&mut self, state: State) -> Option<StateId> {
        self.states.push(state);
        (self.states.len() <= MAX_STATES).then_some(())?;
        StateId::try_from(self.states.len() - 1).ok()
    }

    /// Adds the states of `node`, followed by `next`, and returns the first.
    fn compile(&mut self, node: &Node, next: StateId) -> Option<StateId> {
        match node {
            Node::Empty => Some(next),
            Node::Byte(class) => self.add(State::Byte(class.clone(), next)),
            Node::TextStart => self.add(State::TextStart(next)),
            Node::TextEnd => self.add(State::TextEnd(next)),
            Node::Group(index, node) => {
                let close = self.add(State::Close(*index, next))?;
                let start = self.compile(node, close)?;
                self.add(State::Open(*index, start))
            }
            Node::Sequence(nodes) => {
                nodes.iter().rev().try_fold(next, |next, node| self.compile(node, next))
            }
            Node::Alternatives(left, right) => {
                let (left, right) = (self.compile(left, next)?, self.compile(right, next)?);
                self.add(State::Alternatives(left, right))
            }
            Node::Repeat(node, least, greatest) => {
                let mut start = next;
                if let Some(greatest) = greatest {
                    for _ in *least..*greatest {
                        let body = self.compile(node, start)?;
                        start = self.add(State::Repeat(body, next))?;
                    }
                } else {
                    start = self.add(State::Repeat(next, next))?;
                    let body = self.compile(node, start)?;
                    self.states[start as usize] = State::Repeat(body, next);
                }
                (0..*least).try_fold(start, |next, _| self.compile(node, next))
            }
        }
    }
}

/// The repetitions with an iteration that started at the current position, once for each.
type Iterations = SmallVec<[StateId; 4]>;

/// The start of a group, and its end if it has one.
type Group = (usize, Option<usize>);

/// The search for the best match at a position.
#[derive(Debug)]
struct Search<'a> {
    regex: &'a Regex,
    text: &'a [u8],
    /// Where a match has to end.
    end: Option<usize>,
    /// Where a match may not end.
    excluded: Option<usize>,
    /// Whether there is a match from a choice at a position.
    results: FxHashMap<(StateId, usize, Iterations), bool>,
    groups: Vec<Group>,
    best: Option<Match>,
}

impl<'a> Search<'a> {
    fn new(regex: &'a Regex, text: &'a [u8], end: Option<usize>) -> Self {
        let groups = vec![(0, None); regex.groups + 1];
        let results = FxHashMap::default();
        Self { regex, text, end, excluded: None, results, groups, best: None }
    }

    /// The match at `start`. If there is none, the results hold for the next position too.
    fn run(&mut self, start: usize) -> Option<Match> {
        self.groups[0].0 = start;
        self.visit(self.regex.start, start, Iterations::new());
        self.best.take()
    }

    /// Whether there is a match from `state` on. The best one so far is in `self.best`.
    fn visit(&mut self, mut state: StateId, mut pos: usize, mut iterations: Iterations) -> bool {
        // The groups that this call changes, as they were before.
        let mut changed: SmallVec<[(usize, Group); 4]> = SmallVec::new();
        let regex = self.regex;
        let found = loop {
            match &regex.states[state as usize] {
                State::Accept => break self.accept(pos),
                State::Byte(class, next) => match self.text.get(pos) {
                    Some(&byte) if class[usize::from(byte)] => {
                        (state, pos) = (*next, pos + 1);
                        iterations.clear();
                    }
                    _ => break false,
                },
                State::TextStart(next) if pos == 0 => state = *next,
                State::TextEnd(next) if pos == self.text.len() => state = *next,
                State::TextStart(_) | State::TextEnd(_) => break false,
                State::Open(index, next) => {
                    changed.push((*index, self.groups[*index]));
                    self.groups[*index].0 = pos;
                    state = *next;
                }
                State::Close(index, next) => {
                    changed.push((*index, self.groups[*index]));
                    self.groups[*index].1 = Some(pos);
                    state = *next;
                }
                State::Alternatives(..) | State::Repeat(..) => {
                    let key = (state, pos, iterations);
                    if let Some(&found) = self.results.get(&key) {
                        break found;
                    }
                    let found = with_stack(|| self.choose(&key));
                    self.results.insert(key, found);
                    break found;
                }
            }
        };
        for (index, group) in changed.into_iter().rev() {
            self.groups[index] = group;
        }
        found
    }

    fn choose(&mut self, (state, pos, iterations): &(StateId, usize, Iterations)) -> bool {
        match self.regex.states[*state as usize] {
            State::Alternatives(left, right) => {
                let found = self.visit(left, *pos, iterations.clone());
                self.visit(right, *pos, iterations.clone()) || found
            }
            State::Repeat(body, next) => {
                let mut further = iterations.clone();
                further.push(*state);
                let is_allowed = iterations.iter().filter(|&other| other == state).count() < 2;
                is_allowed && self.visit(body, *pos, further)
                    || self.visit(next, *pos, iterations.clone())
            }
            _ => unreachable!("only choices are remembered"),
        }
    }

    fn accept(&mut self, pos: usize) -> bool {
        if self.excluded == Some(pos) || self.end.is_some_and(|end| end != pos) {
            return false;
        }
        let is_longer = |best: &Match| best[0].as_ref().is_some_and(|best| best.end < pos);
        if self.best.as_ref().is_none_or(is_longer) {
            self.groups[0].1 = Some(pos);
            let range = |&(start, end): &Group| end.map(|end| start..end);
            self.best = Some(self.groups.iter().map(range).collect());
        }
        true
    }
}

#[derive(Debug)]
struct Parser<'p> {
    rest: &'p [u8],
    groups: usize,
}

impl Parser<'_> {
    fn take(&mut self, byte: u8) -> bool {
        let found = self.rest.first() == Some(&byte);
        if found {
            self.rest = &self.rest[1..];
        }
        found
    }

    fn next(&mut self) -> Option<u8> {
        self.rest.split_off_first().copied()
    }

    fn alternatives(&mut self) -> Option<Node> {
        let mut node = self.sequence()?;
        while self.take(b'|') {
            node = Node::Alternatives(Box::new(node), Box::new(self.sequence()?));
        }
        Some(node)
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut nodes = Vec::new();
        while !matches!(self.rest.first(), None | Some(b'|' | b')')) {
            let node = self.atom()?;
            nodes.push(match node {
                Node::TextStart | Node::TextEnd => node,
                _ => self.quantifiers(node)?,
            });
        }
        Some(if nodes.is_empty() { Node::Empty } else { Node::Sequence(nodes) })
    }

    fn atom(&mut self) -> Option<Node> {
        Some(match self.next()? {
            b'^' => Node::TextStart,
            b'$' => Node::TextEnd,
            b'.' => Node::Byte(Box::new([true; 256])),
            b'(' => {
                self.groups += 1;
                let index = self.groups;
                let node = with_stack(|| self.alternatives())?;
                self.take(b')').then(|| Node::Group(index, Box::new(node)))?
            }
            b'[' => Node::Byte(self.class()?),
            b'*' | b'+' | b'?' | b'{' => return None,
            b'\\' => {
                let escaped = self.next()?;
                br"^$\.*+?()[{|".contains(&escaped).then(|| single(escaped))?
            }
            byte => single(byte),
        })
    }

    fn quantifiers(&mut self, mut node: Node) -> Option<Node> {
        while let Some(byte @ (b'*' | b'+' | b'?' | b'{')) = self.rest.first() {
            self.rest = &self.rest[1..];
            let (least, greatest) = match byte {
                b'*' => (0, None),
                b'+' => (1, None),
                b'?' => (0, Some(1)),
                _ => {
                    let least = self.number()?;
                    let greatest = if !self.take(b',') {
                        Some(least)
                    } else if self.rest.first() == Some(&b'}') {
                        None
                    } else {
                        Some(self.number()?)
                    };
                    self.take(b'}').then_some(())?;
                    (least, greatest)
                }
            };
            if greatest.is_some_and(|greatest| greatest < least) {
                return None;
            }
            node = Node::Repeat(Box::new(node), least, greatest);
        }
        Some(node)
    }

    fn number(&mut self) -> Option<usize> {
        let length = self.rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let (digits, rest) = self.rest.split_at(length);
        self.rest = rest;
        str::from_utf8(digits).ok()?.parse().ok()
    }

    /// A bracket expression after its `[`. A backslash stands for itself in it.
    fn class(&mut self) -> Option<Box<Class>> {
        let mut class = Box::new([false; 256]);
        let is_negated = self.take(b'^');
        let mut is_first = true;
        // Whether the last element was a range or a named class, which only a `-` at the end may follow.
        let mut is_range = false;
        while is_first || !self.take(b']') {
            is_first = false;
            if is_range && matches!(self.rest, [b'-', other, ..] if *other != b']') {
                return None;
            }
            let low = match (self.next()?, self.rest.first()) {
                (b'[', Some(b':')) => {
                    let name = self.named(b':')?;
                    let contains = named_class(name)?;
                    (0..=u8::MAX).filter(contains).for_each(|byte| class[usize::from(byte)] = true);
                    is_range = true;
                    continue;
                }
                (b'[', Some(&kind @ (b'.' | b'='))) => match self.named(kind)? {
                    &[byte] if byte != b'-' => byte,
                    _ => return None,
                },
                (byte, _) => byte,
            };
            let high = match self.rest {
                [b'-', b'[', b':' | b'.' | b'=', ..] => return None,
                [b'-', high, ..] if *high != b']' => {
                    is_range = true;
                    self.rest = &self.rest[2..];
                    *high
                }
                _ => {
                    is_range = false;
                    low
                }
            };
            (low <= high).then_some(())?;
            class[usize::from(low)..=usize::from(high)].fill(true);
        }
        if is_negated {
            class.iter_mut().for_each(|contained| *contained = !*contained);
        }
        Some(class)
    }

    /// The name in `[:name:]`, `[.name.]` or `[=name=]` after its first `[`.
    fn named(&mut self, kind: u8) -> Option<&[u8]> {
        let rest = &self.rest[1..];
        let end = memchr::memmem::find(rest, &[kind, b']'])?;
        self.rest = &rest[end + 2..];
        Some(&rest[..end])
    }
}

fn single(byte: u8) -> Node {
    let mut class = [false; 256];
    class[usize::from(byte)] = true;
    Node::Byte(Box::new(class))
}

fn named_class(name: &[u8]) -> Option<fn(&u8) -> bool> {
    Some(match name.to_ascii_lowercase().as_slice() {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |byte| matches!(byte, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"d" | b"digit" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |byte| matches!(byte, b' '..=b'~'),
        b"punct" => u8::is_ascii_punctuation,
        b"s" | b"space" => |byte| matches!(byte, b' ' | b'\t'..=b'\r'),
        b"upper" => u8::is_ascii_uppercase,
        b"w" => |byte| byte.is_ascii_alphanumeric() || *byte == b'_',
        b"xdigit" => u8::is_ascii_hexdigit,
        _ => return None,
    })
}
