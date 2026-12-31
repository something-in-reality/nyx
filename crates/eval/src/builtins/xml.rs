//! XML.

use super::{Builtin, builtin};
use crate::{
    attrs::Attrs,
    code::Lambda,
    error::Result,
    eval::{Builder, Evaluator},
    symbol::sym,
    value::{Ref, Value},
};
use rustc_hash::FxHashSet;
use std::io::Write;

pub(super) const BUILTINS: &[Builtin] = &[builtin("toXML", 1, |evaluator, args, _| {
    let mut writer =
        Writer { out: Builder::default(), depth: 0, derivations: FxHashSet::default() };
    writer.out.text.extend_from_slice(b"<?xml version='1.0' encoding='utf-8'?>\n");
    writer.element("expr", &[], |writer| writer.value(evaluator, args[0]))?;
    Ok(evaluator.finish(&writer.out))
})];

struct Writer<'e> {
    out: Builder<'e>,
    depth: usize,
    /// The paths of the derivations whose attributes are written already.
    derivations: FxHashSet<&'e [u8]>,
}

type Attribute<'a> = (&'a str, &'a [u8]);

impl<'e> Writer<'e> {
    /// Writes a tag that starts with `open`, without its end.
    fn tag(&mut self, open: &str, attributes: &[Attribute<'_>]) {
        let text = &mut self.out.text;
        text.extend(std::iter::repeat_n(b' ', 2 * self.depth));
        text.extend_from_slice(open.as_bytes());
        for (name, value) in attributes {
            write!(text, " {name}=\"").expect("a vector accepts all writes");
            for byte in *value {
                match byte {
                    b'"' => text.extend_from_slice(b"&quot;"),
                    b'<' => text.extend_from_slice(b"&lt;"),
                    b'>' => text.extend_from_slice(b"&gt;"),
                    b'&' => text.extend_from_slice(b"&amp;"),
                    b'\n' => text.extend_from_slice(b"&#xA;"),
                    _ => text.push(*byte),
                }
            }
            text.push(b'"');
        }
    }

    fn empty(&mut self, name: &str, attributes: &[Attribute<'_>]) {
        self.tag(&format!("<{name}"), attributes);
        self.out.text.extend_from_slice(b" />\n");
    }

    fn element(
        &mut self,
        name: &str,
        attributes: &[Attribute<'_>],
        content: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        self.tag(&format!("<{name}"), attributes);
        self.out.text.extend_from_slice(b">\n");
        self.depth += 1;
        content(self)?;
        self.depth -= 1;
        self.tag(&format!("</{name}"), &[]);
        self.out.text.extend_from_slice(b">\n");
        Ok(())
    }

    fn value(&mut self, evaluator: &mut Evaluator<'e>, slot: Ref<'e>) -> Result<()> {
        match evaluator.force(slot)? {
            Value::Null => self.empty("null", &[]),
            Value::Bool(bool) => {
                self.empty("bool", &[("value", if bool { b"true" } else { b"false" })]);
            }
            Value::Int(int) => self.empty("int", &[("value", int.to_string().as_bytes())]),
            Value::Float(float) => self.empty("float", &[("value", general(float).as_bytes())]),
            Value::String(string) => {
                self.out.context = evaluator.contexts.union(self.out.context, *string.header());
                self.empty("string", &[("value", &string)]);
            }
            Value::Path(path) => self.empty("path", &[("value", &path)]),
            Value::List(list) => self.element("list", &[], |writer| {
                list.as_slice().iter().try_for_each(|element| {
                    evaluator.nested(|evaluator| writer.value(evaluator, element))
                })
            })?,
            Value::Attrs(attrs) if evaluator.is_derivation(attrs)? => {
                self.derivation(evaluator, attrs)?;
            }
            Value::Attrs(attrs) => {
                self.element("attrs", &[], |writer| writer.attributes(evaluator, attrs))?;
            }
            Value::Lambda(id, _) => self.function(evaluator, evaluator.code.lambda(id))?,
            Value::Builtin(_) | Value::Partial(_) => self.empty("unevaluated", &[]),
        }
        Ok(())
    }

    fn attributes(&mut self, evaluator: &mut Evaluator<'e>, attrs: Attrs<'e>) -> Result<()> {
        for attribute in evaluator.sorted(attrs) {
            let name = evaluator.symbols.name(attribute.name);
            self.element("attr", &[("name", name)], |writer| {
                evaluator.nested(|evaluator| writer.value(evaluator, attribute.value))
            })?;
        }
        Ok(())
    }

    fn derivation(&mut self, evaluator: &mut Evaluator<'e>, attrs: Attrs<'e>) -> Result<()> {
        let mut path = |name| -> Result<Option<&'e [u8]>> {
            let Some(slot) = attrs.get(name) else { return Ok(None) };
            Ok(match evaluator.force(slot)? {
                Value::String(path) => Some(path.as_slice()),
                _ => None,
            })
        };
        let (derivation, output) = (path(sym::DRV_PATH)?, path(sym::OUT_PATH)?);
        let fields: Vec<_> = [("drvPath", derivation), ("outPath", output)]
            .iter()
            .filter_map(|(n, p)| p.map(|p| (*n, p)))
            .collect();
        self.element("derivation", &fields, |writer| {
            if derivation.is_some_and(|derivation| !writer.derivations.insert(derivation)) {
                writer.empty("repeated", &[]);
                return Ok(());
            }
            writer.attributes(evaluator, attrs)
        })
    }

    fn function(&mut self, evaluator: &Evaluator<'e>, lambda: &Lambda<'e>) -> Result<()> {
        let name = lambda.name.map(|name| evaluator.symbols.name(name));
        self.element("function", &[], |writer| {
            let Some(formals) = &lambda.formals else {
                writer.empty("varpat", &[("name", name.unwrap_or_default())]);
                return Ok(());
            };
            let mut fields = Vec::new();
            fields.extend(formals.ellipsis.then_some(("ellipsis", &b"1"[..])));
            fields.extend(name.map(|name| ("name", name)));
            writer.element("attrspat", &fields, |writer| {
                let mut names: Vec<_> = formals
                    .formals
                    .iter()
                    .map(|formal| evaluator.symbols.name(formal.name))
                    .collect();
                names.sort_unstable();
                for name in names {
                    writer.empty("attr", &[("name", name)]);
                }
                Ok(())
            })
        })
    }
}

/// The format `%g` of C: six significant digits without trailing zeros.
pub(crate) fn general(float: f64) -> String {
    let scientific = format!("{float:.5e}");
    let Some((digits, exponent)) = scientific.split_once('e') else { return scientific };
    let exponent: i32 = exponent.parse().unwrap_or_default();
    let trim = |digits: &str| {
        let digits = if digits.contains('.') { digits.trim_end_matches('0') } else { digits };
        digits.trim_end_matches('.').to_owned()
    };
    if (-4..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or_default();
        trim(&format!("{float:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(digits), exponent.abs())
    }
}
