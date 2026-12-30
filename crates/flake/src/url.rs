//! URLs as they occur in flake references.

use std::{
    collections::BTreeMap,
    fmt::{self, Display, Write},
};

use crate::{Error, Result};

/// A URL without a fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Url {
    pub(crate) scheme: String,
    pub(crate) authority: Option<String>,
    /// The decoded parts between the slashes. It is empty if there is no path.
    pub(crate) path: Vec<String>,
    /// The decoded parameters that have a `=`.
    pub(crate) query: BTreeMap<String, String>,
}

impl Url {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::Url(text.to_owned());
        let (scheme, rest) = text.split_once(':').ok_or_else(invalid)?;
        let is_scheme = scheme.starts_with(|char: char| char.is_ascii_lowercase())
            && scheme
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'+' | b'-' | b'.'));
        // `[` and `]` are only in the address of a host.
        let is_allowed = |byte| matches!(byte, b'!' | b'$'..=b';' | b'=' | b'?'..=b'[' | b']' | b'_' | b'a'..=b'z' | b'~');
        if !is_scheme || !rest.bytes().all(is_allowed) {
            return Err(invalid());
        }
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = match rest.strip_prefix("//") {
            Some(rest) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                (Some(authority.to_owned()), path)
            }
            None => (None, rest),
        };
        if let Some(authority) = &authority {
            let host = authority.rsplit_once('@').map_or(&**authority, |(_, host)| host);
            let port =
                if host.starts_with('[') { host.split_once("]:") } else { host.split_once(':') };
            if port.is_some_and(|(_, port)| !port.bytes().all(|byte| byte.is_ascii_digit())) {
                return Err(invalid());
            }
        }
        let path = if path.is_empty() {
            Vec::new()
        } else {
            path.split('/').map(decode).collect::<Option<_>>().ok_or_else(invalid)?
        };
        Ok(Self {
            scheme: scheme.to_owned(),
            authority,
            path,
            query: parse_query(query).ok_or_else(invalid)?,
        })
    }

    /// The parts of the path that are not empty.
    pub(crate) fn segments(&self) -> impl Iterator<Item = &str> {
        self.path.iter().map(String::as_str).filter(|segment| !segment.is_empty())
    }
}

impl Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(authority) = &self.authority {
            write!(f, "//{authority}")?;
        }
        write_path(f, self.path.iter().map(String::as_str))?;
        write_query(f, &self.query)
    }
}

/// Writes the parts of a path, encoded, with slashes between them.
pub(crate) fn write_path<'a>(
    f: &mut fmt::Formatter<'_>,
    path: impl IntoIterator<Item = &'a str>,
) -> fmt::Result {
    for (index, segment) in path.into_iter().enumerate() {
        if index > 0 {
            f.write_char('/')?;
        }
        write_encoded(f, segment, ":@")?;
    }
    Ok(())
}

/// Writes `?` and the parameters if there are any.
pub(crate) fn write_query(
    f: &mut fmt::Formatter<'_>,
    query: &BTreeMap<String, String>,
) -> fmt::Result {
    for (index, (name, value)) in query.iter().enumerate() {
        f.write_char(if index == 0 { '?' } else { '&' })?;
        write_encoded(f, name, ":@/")?;
        f.write_char('=')?;
        write_encoded(f, value, ":@/")?;
    }
    Ok(())
}

fn write_encoded(f: &mut fmt::Formatter<'_>, text: &str, allowed: &str) -> fmt::Result {
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || b"-._~".contains(&byte)
            || allowed.as_bytes().contains(&byte)
        {
            f.write_char(char::from(byte))?;
        } else {
            write!(f, "%{byte:02X}")?;
        }
    }
    Ok(())
}

pub(crate) fn parse_query(query: &str) -> Option<BTreeMap<String, String>> {
    let mut parameters = BTreeMap::new();
    for (name, value) in query.split('&').filter_map(|parameter| parameter.split_once('=')) {
        // The first of several with a name is used.
        parameters.entry(decode(name)?).or_insert(decode(value)?);
    }
    Some(parameters)
}

/// Replaces each `%` and two digits by the byte that they stand for.
fn decode(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut bytes = parts.next()?.as_bytes().to_vec();
    for part in parts {
        bytes.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        bytes.extend_from_slice(&part.as_bytes()[2..]);
    }
    String::from_utf8(bytes).ok()
}
