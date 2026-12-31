//! What the arguments of a command stand for.

use std::collections::BTreeSet;
use std::env;

use anyhow::{Context as _, Result, bail, ensure};
use store::StorePath;

use crate::stores::follow;

/// A store path, or an attribute of a flake or of the expression in the options.
#[derive(Debug)]
pub(crate) enum Installable {
    Path(StorePath, OutputNames),
    Attribute(Attribute, OutputNames),
}

/// An attribute.
#[derive(Clone, Debug)]
pub(crate) struct Attribute {
    /// The flake, or `None` for the expression in the options.
    pub(crate) flake: Option<String>,
    /// The attribute, as it was given.
    pub(crate) name: String,
}

/// What an attribute of a flake is for, which says where it may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Package,
    Shell,
    App,
    Formatter,
}

/// The outputs of a derivation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OutputNames {
    /// Those that the attribute `meta.outputsToInstall` has, for example.
    Default,
    All,
    Named(BTreeSet<String>),
}

impl Installable {
    /// Parses `<flake>[#<attribute>][^<outputs>]` or `<store path>[^<outputs>]`. The path may be that of a symbolic
    /// link to a store path.
    ///
    /// If the options have an expression, the text is only an attribute of it, or empty for the expression itself.
    pub(crate) fn parse(text: &str, has_expression: bool) -> Result<Self> {
        let (text, outputs) = OutputNames::split(text);
        if text.contains('/') && !text.contains('#') {
            let path = env::current_dir()?.join(text);
            if let Some(path) = follow(&path) {
                let is_derivation = path.derivation_name().is_some();
                ensure!(
                    outputs == OutputNames::Default || is_derivation,
                    "'{path}' is not a derivation"
                );
                return Ok(Self::Path(path, outputs));
            }
        }
        let (flake, name) = if has_expression {
            (None, text)
        } else {
            let (flake, name) = text.split_once('#').unwrap_or((text, ""));
            (Some(if flake.is_empty() { "." } else { flake }.to_owned()), name)
        };
        Ok(Self::Attribute(Attribute { flake, name: name.to_owned() }, outputs))
    }

    /// The attribute, for a command that has no use for store paths.
    pub(crate) fn attribute(text: &str, has_expression: bool) -> Result<Attribute> {
        match Self::parse(text, has_expression)? {
            Self::Attribute(attribute, OutputNames::Default) => Ok(attribute),
            _ => bail!("'{text}' is not an attribute"),
        }
    }
}

impl Attribute {
    /// The names on the way to the attribute, one after the other in each place where it may be.
    pub(crate) fn candidates(&self, system: &str, purpose: Purpose) -> Result<Vec<Vec<String>>> {
        if self.flake.is_none() {
            return Ok(vec![parse_attribute(&self.name)?]);
        }
        if let Some(name) = self.name.strip_prefix('.') {
            return Ok(vec![parse_attribute(name)?]);
        }
        let names = parse_attribute(&self.name)?;
        let below =
            |name: &str, rest: &[String]| [&[name.to_owned(), system.to_owned()], rest].concat();
        let (before, legacy): (&[&str], &[&str]) = match purpose {
            Purpose::Package => (&[], &[]),
            Purpose::Shell => (&["devShells"], &["devShell"]),
            Purpose::App => (&["apps"], &["defaultApp"]),
            Purpose::Formatter => return Ok(vec![below("formatter", &names)]),
        };
        let places = |places: &[&str], rest: &[String]| {
            places.iter().map(|place| below(place, rest)).collect::<Vec<_>>()
        };
        Ok(if names.is_empty() {
            let default = ["default".to_owned()];
            [
                places(before, &default),
                places(legacy, &[]),
                places(&["packages"], &default),
                places(&["defaultPackage"], &[]),
            ]
            .concat()
        } else {
            [places(before, &names), places(&["packages", "legacyPackages"], &names), vec![names]]
                .concat()
        })
    }
}

/// Parses names separated by dots, which may be in double quotes.
fn parse_attribute(text: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (name, after) = match rest.strip_prefix('"') {
            Some(quoted) => quoted
                .split_once('"')
                .with_context(|| format!("a quote is missing in the attribute '{text}'"))?,
            None if rest.starts_with('.') => bail!("the attribute '{text}' has an empty name"),
            None => rest.split_at(rest.find('.').unwrap_or(rest.len())),
        };
        names.push(name.to_owned());
        rest = match after.strip_prefix('.') {
            Some(rest) if !rest.is_empty() => rest,
            None if after.is_empty() => "",
            _ => bail!("the attribute '{text}' is malformed"),
        };
    }
    Ok(names)
}

impl OutputNames {
    /// Splits `^<names>` or `^*` from the end of `text`.
    fn split(text: &str) -> (&str, Self) {
        let is_name = |name: &str| {
            let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"+-._?=".contains(&byte);
            !name.is_empty() && name.bytes().all(is_allowed)
        };
        match text.rsplit_once('^') {
            Some((text, "*")) => (text, Self::All),
            Some((text, names)) if names.split(',').all(is_name) => {
                (text, Self::Named(names.split(',').map(str::to_owned).collect()))
            }
            _ => (text, Self::Default),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_have_default_places() {
        let candidates = |name: &str, purpose| {
            let attribute = Attribute { flake: Some(".".to_owned()), name: name.to_owned() };
            attribute
                .candidates("s", purpose)
                .unwrap()
                .iter()
                .map(|names| names.join("/"))
                .collect::<Vec<_>>()
        };
        assert_eq!(candidates("", Purpose::Package), ["packages/s/default", "defaultPackage/s"]);
        assert_eq!(
            candidates("", Purpose::Shell),
            ["devShells/s/default", "devShell/s", "packages/s/default", "defaultPackage/s"]
        );
        assert_eq!(
            candidates("a.\"b.c\"", Purpose::Package),
            ["packages/s/a/b.c", "legacyPackages/s/a/b.c", "a/b.c"]
        );
        assert_eq!(
            candidates("a", Purpose::App),
            ["apps/s/a", "packages/s/a", "legacyPackages/s/a", "a"]
        );
        assert_eq!(candidates("", Purpose::Formatter), ["formatter/s"]);
        assert_eq!(candidates(".a", Purpose::App), ["a"]);
        for malformed in ["a..b", "a.", "\"a", "\"a\"b"] {
            assert!(parse_attribute(malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn outputs_are_at_the_end() {
        assert_eq!(OutputNames::split("a#b"), ("a#b", OutputNames::Default));
        assert_eq!(OutputNames::split("a#b^*"), ("a#b", OutputNames::All));
        let names = ["dev".to_owned(), "out".to_owned()].into();
        assert_eq!(OutputNames::split("a#b^out,dev"), ("a#b", OutputNames::Named(names)));
    }
}
