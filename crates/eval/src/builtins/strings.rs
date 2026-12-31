//! Strings, regular expressions, versions and hashes.

use super::{
    Builtin, builtin,
    regex::{Match, Regex},
};
use crate::{
    error::{Result, bail},
    eval::{Builder, Evaluator, INTERPOLATE, PATH_TEXT},
    source::Pos,
    symbol::sym,
    value::{Ref, Value},
};
use rustc_hash::FxHashMap;
use std::{cmp::Ordering, ops::Range, rc::Rc};
use store::{Algorithm, Encoding, Hash};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("compareVersions", 2, |evaluator, args, _| {
        let (left, right) = (evaluator.force_text(args[0])?, evaluator.force_text(args[1])?);
        Ok(Value::Int(compare_versions(left, right) as i64))
    }),
    builtin("concatStringsSep", 2, |evaluator, args, pos| {
        let separator = evaluator.force_string(args[0])?;
        let list = evaluator.force_list(args[1])?;
        let mut builder = Builder { text: Vec::new(), context: *separator.header() };
        for (index, element) in list.as_slice().iter().enumerate() {
            if index > 0 {
                builder.text.extend_from_slice(&separator);
            }
            let element = evaluator.force(element)?;
            evaluator.append(&mut builder, element, INTERPOLATE, pos)?;
        }
        Ok(evaluator.finish(&builder))
    }),
    builtin("convertHash", 1, convert_hash),
    builtin("hashString", 2, |evaluator, args, _| {
        let algorithm = evaluator.algorithm(args[0])?;
        let hash = Hash::of(algorithm, &*evaluator.force_string(args[1])?);
        Ok(evaluator.str(hash.encode(Encoding::Base16).as_bytes()))
    }),
    builtin("match", 2, |evaluator, args, pos| {
        let regex = evaluator.regex(args[0], pos)?;
        let text = evaluator.force_string(args[1])?;
        Ok(regex.match_whole(&text).map_or(Value::Null, |found| evaluator.groups(&text, &found)))
    }),
    builtin("parseDrvName", 1, |evaluator, args, _| {
        let text = evaluator.force_text(args[0])?;
        let (name, version) = match version_dash(text) {
            Some(dash) => (&text[..dash], &text[dash + 1..]),
            None => (text, &b""[..]),
        };
        Ok(evaluator
            .record([(sym::NAME, evaluator.str(name)), (sym::VERSION, evaluator.str(version))]))
    }),
    builtin("replaceStrings", 3, replace_strings),
    builtin("split", 2, split),
    builtin("splitVersion", 1, |evaluator, args, _| {
        let components = components(evaluator.force_text(args[0])?);
        let components: Vec<_> =
            components.map(|component| evaluator.slot(evaluator.str(component))).collect();
        Ok(evaluator.list(&components))
    }),
    builtin("stringLength", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let length = evaluator.coerce(value, INTERPOLATE, pos)?.len();
        Ok(Value::Int(i64::try_from(length).expect("a string fits in memory")))
    }),
    builtin("substring", 3, |evaluator, args, pos| {
        let start = evaluator.force_int(args[0])?;
        let length = evaluator.force_int(args[1])?;
        let value = evaluator.force(args[2])?;
        let text = evaluator.coerce(value, INTERPOLATE, pos)?;
        let Ok(start) = usize::try_from(start) else {
            bail!(pos, "the start {start} of a substring is negative")
        };
        let rest = text.get(start..).unwrap_or_default();
        // A negative length stands for the rest of the string.
        let length = usize::try_from(length).unwrap_or(usize::MAX).min(rest.len());
        Ok(evaluator.str_with(&rest[..length], *text.header()))
    }),
];

impl<'e> Evaluator<'e> {
    pub(super) fn algorithm(&mut self, slot: Ref<'e>) -> Result<Algorithm> {
        Ok(String::from_utf8_lossy(self.force_text(slot)?).parse()?)
    }

    /// The compiled regular expression in `slot`.
    fn regex(&mut self, slot: Ref<'e>, pos: Pos) -> Result<Rc<Regex>> {
        let pattern = self.force_text(slot)?;
        if let Some(regex) = self.regexes.0.get(pattern) {
            return Ok(Rc::clone(regex));
        }
        let Some(regex) = Regex::new(pattern) else {
            bail!(pos, "invalid regular expression '{}'", String::from_utf8_lossy(pattern));
        };
        let regex = Rc::new(regex);
        self.regexes.0.insert(pattern.into(), Rc::clone(&regex));
        Ok(regex)
    }

    /// The part of `text` in each group of a match, or null for a group that took no part.
    fn groups(&self, text: &[u8], found: &Match) -> Value<'e> {
        let group = |range: &Option<Range<usize>>| {
            self.slot(range.clone().map_or(Value::Null, |range| self.str(&text[range])))
        };
        self.list(&found[1..].iter().map(group).collect::<Vec<_>>())
    }
}

/// Compiled regular expressions by their pattern.
#[derive(Debug, Default)]
pub(crate) struct Regexes(FxHashMap<Box<[u8]>, Rc<Regex>>);

/// The texts between the matches of a regular expression, and between them the groups of each match.
fn split<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let regex = evaluator.regex(args[0], pos)?;
    let text = evaluator.force_string(args[1])?;
    let mut parts = Vec::new();
    let mut end = 0;
    for found in regex.matches(&text) {
        let Some(range) = found[0].clone() else { continue };
        parts.push(evaluator.slot(evaluator.str(&text[end..range.start])));
        parts.push(evaluator.slot(evaluator.groups(&text, &found)));
        end = range.end;
    }
    if parts.is_empty() {
        return Ok(evaluator.list(&[args[1]]));
    }
    parts.push(evaluator.slot(evaluator.str(&text[end..])));
    Ok(evaluator.list(&parts))
}

/// Replaces the first of the texts that is at each position. An empty text is before each byte and at the end.
fn replace_strings<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let from = evaluator.force_list(args[0])?.as_slice();
    let to = evaluator.force_list(args[1])?.as_slice();
    if from.len() != to.len() {
        bail!(pos, "the lists of texts and replacements have different lengths");
    }
    let from = from.iter().map(|text| evaluator.force_string(text)).collect::<Result<Vec<_>>>()?;
    let string = evaluator.force_string(args[2])?;
    let mut builder = Builder { text: Vec::with_capacity(string.len()), context: *string.header() };
    let mut rest = string.as_slice();
    loop {
        let found = from.iter().position(|text| rest.starts_with(text));
        let mut skipped = 0;
        if let Some(index) = found {
            let replacement = evaluator.force_string(to[index])?;
            builder.text.extend_from_slice(&replacement);
            builder.context = evaluator.contexts.union(builder.context, *replacement.header());
            skipped = from[index].len();
        }
        if skipped == 0 {
            let Some(byte) = rest.first() else { break };
            builder.text.push(*byte);
            skipped = 1;
        } else if skipped == rest.len() && !from.iter().any(|text| text.is_empty()) {
            break;
        }
        rest = &rest[skipped..];
    }
    Ok(evaluator.finish(&builder))
}

/// The parts of a version: runs of digits and runs of other characters, without `.` and `-`.
fn components(mut version: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let is_separator = |byte: &u8| matches!(byte, b'.' | b'-');
        let start = version.iter().position(|byte| !is_separator(byte))?;
        version = &version[start..];
        let is_number = version[0].is_ascii_digit();
        let is_end = |byte: &u8| is_separator(byte) || byte.is_ascii_digit() != is_number;
        let (component, rest) =
            version.split_at(version.iter().position(is_end).unwrap_or(version.len()));
        version = rest;
        Some(component)
    })
}

/// Compares the components in turn. A missing one is empty.
fn compare_versions(left: &[u8], right: &[u8]) -> Ordering {
    let (mut left, mut right) = (components(left), components(right));
    loop {
        let ordering = match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (left, right) => {
                compare_components(left.unwrap_or_default(), right.unwrap_or_default())
            }
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
}

/// `pre` is less than all others, then come an empty component before a number, texts, and numbers.
fn compare_components(left: &[u8], right: &[u8]) -> Ordering {
    let number =
        |component: &[u8]| str::from_utf8(component).ok().and_then(|text| text.parse::<u32>().ok());
    match (number(left), number(right)) {
        (Some(left), Some(right)) => left.cmp(&right),
        (None, None) => (left != b"pre", left).cmp(&(right != b"pre", right)),
        (left, _) => {
            if left.is_some() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
    }
}

fn convert_hash<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let attrs = evaluator.force_attrs(args[0])?;
    let algorithm = attrs.get(sym::HASH_ALGO).map(|slot| evaluator.algorithm(slot)).transpose()?;
    let mut text = |name| match attrs.get(name) {
        Some(slot) => {
            let value = evaluator.force(slot)?;
            Ok(String::from_utf8_lossy(&evaluator.coerce(value, PATH_TEXT, pos)?).into_owned())
        }
        None => bail!(pos, "attribute '{}' missing", evaluator.symbols.display(name)),
    };
    let hash = Hash::parse(&text(sym::HASH)?, algorithm)?;
    let encoding = match &*text(sym::TO_HASH_FORMAT)? {
        "base16" => Encoding::Base16,
        "nix32" | "base32" => Encoding::Nix32,
        "base64" => Encoding::Base64,
        "sri" => Encoding::Sri,
        other => bail!(pos, "'{other}' is no hash format"),
    };
    Ok(evaluator.str(hash.encode(encoding).as_bytes()))
}

/// Splits the name of a package from its version, which starts after the first dash before something other than a letter.
/// `builtins.parseDrvName` does the same.
#[must_use]
pub fn split_name(name: &str) -> (&str, &str) {
    version_dash(name.as_bytes()).map_or((name, ""), |dash| (&name[..dash], &name[dash + 1..]))
}

fn version_dash(name: &[u8]) -> Option<usize> {
    name.windows(2).position(|pair| pair[0] == b'-' && !pair[1].is_ascii_alphabetic())
}
