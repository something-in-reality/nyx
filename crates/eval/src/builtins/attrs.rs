//! Attribute sets.

use super::{Builtin, builtin};
use crate::{
    error::{Result, bail},
    eval::Evaluator,
    source::Pos,
    symbol::{Symbol, sym},
    thin::Thin,
    value::{Attribute, Ref, Value},
};
use rustc_hash::{FxHashMap, FxHashSet};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("attrNames", 1, |evaluator, args, _| {
        let attrs = evaluator.force_attrs(args[0])?;
        let name = |attribute: Attribute<'_>| {
            evaluator.slot(evaluator.str(evaluator.symbols.name(attribute.name)))
        };
        let names: Vec<_> = evaluator.sorted(attrs).into_iter().map(name).collect();
        Ok(evaluator.list(&names))
    }),
    builtin("attrValues", 1, |evaluator, args, _| {
        let attrs = evaluator.force_attrs(args[0])?;
        let values: Vec<_> =
            evaluator.sorted(attrs).into_iter().map(|attribute| attribute.value).collect();
        Ok(evaluator.list(&values))
    }),
    builtin("catAttrs", 2, cat_attrs),
    builtin("functionArgs", 1, function_args),
    builtin("getAttr", 2, |evaluator, args, pos| {
        let name = evaluator.force_text(args[0])?;
        let attrs = evaluator.force_attrs(args[1])?;
        match evaluator.symbols.find(name).and_then(|name| attrs.get(name)) {
            Some(slot) => evaluator.force(slot),
            None => bail!(pos, "attribute '{}' missing", String::from_utf8_lossy(name)),
        }
    }),
    builtin("hasAttr", 2, |evaluator, args, _| {
        let name = evaluator.force_text(args[0])?;
        let attrs = evaluator.force_attrs(args[1])?;
        Ok(Value::Bool(evaluator.symbols.find(name).and_then(|name| attrs.get(name)).is_some()))
    }),
    builtin("intersectAttrs", 2, intersect_attrs),
    builtin("listToAttrs", 1, list_to_attrs),
    builtin("mapAttrs", 2, map_attrs),
    builtin("removeAttrs", 2, remove_attrs),
    builtin("unsafeGetAttrPos", 2, |evaluator, args, _| {
        let name = evaluator.force_text(args[0])?;
        let attrs = evaluator.force_attrs(args[1])?;
        let attribute = evaluator.symbols.find(name).and_then(|name| attrs.attribute(name));
        Ok(attribute.map_or(Value::Null, |attribute| evaluator.position(attribute.pos)))
    }),
    builtin("zipAttrsWith", 2, zip_attrs_with),
];

impl<'e> Evaluator<'e> {
    /// The file, line and column of `pos`, or null if it is in no file.
    pub(crate) fn position(&self, pos: Pos) -> Value<'e> {
        let Some(location) = self.sources.locate(pos) else { return Value::Null };
        let Some(file) = &location.source.path else { return Value::Null };
        let int = |number: usize| {
            Value::Int(i64::try_from(number).expect("a source is smaller than 4 GB"))
        };
        self.record([
            (sym::FILE, self.str(file.as_os_str().as_encoded_bytes())),
            (sym::LINE, int(location.line)),
            (sym::COLUMN, int(location.column)),
        ])
    }
}

fn cat_attrs<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let name = evaluator.force_text(args[0])?;
    let name = evaluator.symbols.intern(name);
    let mut values = Vec::new();
    for element in evaluator.force_list(args[1])?.as_slice() {
        values.extend(evaluator.force_attrs(element)?.get(name));
    }
    Ok(evaluator.list(&values))
}

/// The names of the parameters of a function, and whether they have a default.
fn function_args<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let formals = match evaluator.force(args[0])? {
        Value::Lambda(id, _) => {
            evaluator.code.lambda(id).formals.as_ref().map_or(&[][..], |formals| formals.formals)
        }
        Value::Builtin(_) | Value::Partial(_) => &[],
        other => bail!(pos, "expected a function, found a {}", other.type_name()),
    };
    let attribute = |index: usize| Attribute {
        name: formals[index].name,
        pos: formals[index].pos,
        value: evaluator.slot(Value::Bool(formals[index].default.is_some())),
    };
    Ok(Value::Attrs(Thin::from_fn(evaluator.arena, (), formals.len(), attribute)))
}

fn intersect_attrs<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    _: Pos,
) -> Result<Value<'e>> {
    let names = evaluator.force_attrs(args[0])?;
    let values = evaluator.force_attrs(args[1])?;
    let common: Vec<_> = if names.len() < values.len() {
        names.iter().filter_map(|attribute| values.attribute(attribute.name)).copied().collect()
    } else {
        values.iter().filter(|attribute| names.get(attribute.name).is_some()).copied().collect()
    };
    Ok(Value::Attrs(Thin::new(evaluator.arena, (), &common)))
}

fn list_to_attrs<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let mut attributes = Vec::new();
    for element in evaluator.force_list(args[0])?.as_slice() {
        let element = evaluator.force_attrs(element)?;
        let Some(name) = element.get(sym::NAME) else { bail!(pos, "attribute 'name' missing") };
        let name = evaluator.force_text(name)?;
        let Some(value) = element.attribute(sym::VALUE) else {
            bail!(pos, "attribute 'value' missing")
        };
        attributes.push(Attribute { name: evaluator.symbols.intern(name), ..*value });
    }
    // The first of several attributes with the same name counts.
    attributes.sort_by_key(|attribute| attribute.name);
    attributes.dedup_by_key(|attribute| attribute.name);
    Ok(Value::Attrs(Thin::new(evaluator.arena, (), &attributes)))
}

fn map_attrs<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let attrs = evaluator.force_attrs(args[1])?;
    let attribute = |index: usize| {
        let attribute = attrs[index];
        let name = evaluator.slot(evaluator.str(evaluator.symbols.name(attribute.name)));
        let value = evaluator.lazy_call(args[0], &[name, attribute.value]);
        Attribute { name: attribute.name, pos: Pos::NONE, value }
    };
    Ok(Value::Attrs(Thin::from_fn(evaluator.arena, (), attrs.len(), attribute)))
}

fn remove_attrs<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let attrs = evaluator.force_attrs(args[0])?;
    let mut names = FxHashSet::default();
    for name in evaluator.force_list(args[1])?.as_slice() {
        let name = evaluator.force_text(name)?;
        names.extend(evaluator.symbols.find(name));
    }
    let kept: Vec<_> =
        attrs.iter().filter(|attribute| !names.contains(&attribute.name)).copied().collect();
    Ok(Value::Attrs(Thin::new(evaluator.arena, (), &kept)))
}

/// Calls the function with each name and the list of its values in all sets.
fn zip_attrs_with<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    _: Pos,
) -> Result<Value<'e>> {
    evaluator.force_function(args[0])?;
    let mut values = FxHashMap::<Symbol, Vec<Ref<'e>>>::default();
    for element in evaluator.force_list(args[1])?.as_slice() {
        for attribute in evaluator.force_attrs(element)?.as_slice() {
            values.entry(attribute.name).or_default().push(attribute.value);
        }
    }
    let attribute = |(name, values): (Symbol, Vec<_>)| {
        let arguments = [
            evaluator.slot(evaluator.str(evaluator.symbols.name(name))),
            evaluator.slot(evaluator.list(&values)),
        ];
        Attribute { name, pos: Pos::NONE, value: evaluator.lazy_call(args[0], &arguments) }
    };
    Ok(evaluator.attrs(values.into_iter().map(attribute).collect()))
}
