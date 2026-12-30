//! String contexts.

use super::{Builtin, builtin};
use crate::{
    attrs::Attribute,
    context::{Context, Element},
    error::{Result, bail},
    eval::{Evaluator, INTERPOLATE},
    source::Pos,
    symbol::sym,
    value::{Ref, Value},
};
use std::{collections::BTreeMap, rc::Rc};
use store::StorePath;

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("addDrvOutputDependencies", 1, |evaluator, args, pos| {
        let string = evaluator.force_string(args[0])?;
        let elements: Vec<_> = evaluator.contexts.elements(*string.header()).cloned().collect();
        let [Element::Path(path) | Element::Closure(path)] = &elements[..] else {
            bail!(pos, "expected a string that refers to one derivation");
        };
        if path.derivation_name().is_none() {
            bail!(pos, "'{path}' is no derivation");
        }
        let context = evaluator.contexts.of([Element::Closure(path.clone())]);
        Ok(evaluator.str_with(&string, context))
    }),
    builtin("appendContext", 2, append_context),
    builtin("getContext", 1, get_context),
    builtin("hasContext", 1, |evaluator, args, _| {
        Ok(Value::Bool(evaluator.force_string(args[0])?.header().is_some()))
    }),
    builtin("unsafeDiscardOutputDependency", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let string = evaluator.coerce(value, INTERPOLATE, pos)?;
        let elements: Vec<_> = evaluator.contexts.elements(*string.header()).cloned().collect();
        let context = evaluator.contexts.of(elements.into_iter().map(|element| match element {
            Element::Closure(path) => Element::Path(path),
            element => element,
        }));
        Ok(evaluator.str_with(&string, context))
    }),
    builtin("unsafeDiscardStringContext", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let string = evaluator.coerce(value, INTERPOLATE, pos)?;
        Ok(if string.header().is_none() { Value::String(string) } else { evaluator.str(&string) })
    }),
];

/// What a string needs of one store path.
#[derive(Default)]
struct Need {
    path: bool,
    all_outputs: bool,
    outputs: Vec<Rc<str>>,
}

fn get_context<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let context: Context<'e> = *evaluator.force_string(args[0])?.header();
    let mut needs = BTreeMap::<StorePath, Need>::new();
    for element in evaluator.contexts.elements(context) {
        match element.clone() {
            Element::Path(path) => needs.entry(path).or_default().path = true,
            Element::Closure(path) => needs.entry(path).or_default().all_outputs = true,
            Element::Output(path, output) => needs.entry(path).or_default().outputs.push(output),
        }
    }
    let mut attributes = Vec::new();
    for (path, mut need) in needs {
        let flag =
            |name| Attribute { name, pos: Pos::NONE, value: evaluator.slot(Value::Bool(true)) };
        let mut fields = Vec::new();
        fields.extend(need.path.then(|| flag(sym::PATH)));
        fields.extend(need.all_outputs.then(|| flag(sym::ALL_OUTPUTS)));
        if !need.outputs.is_empty() {
            need.outputs.sort_unstable();
            let outputs: Vec<_> = need
                .outputs
                .iter()
                .map(|output| evaluator.slot(evaluator.str(output.as_bytes())))
                .collect();
            let value = evaluator.slot(evaluator.list(&outputs));
            fields.push(Attribute { name: sym::OUTPUTS, pos: Pos::NONE, value });
        }
        let value = evaluator.slot(evaluator.attrs(fields));
        let name = evaluator.symbols.intern(path.to_string().as_bytes());
        attributes.push(Attribute { name, pos: Pos::NONE, value });
    }
    Ok(evaluator.attrs(attributes))
}

/// Adds a context in the form that `getContext` returns.
fn append_context<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let string = evaluator.force_string(args[0])?;
    let mut elements = Vec::new();
    for attribute in evaluator.force_attrs(args[1])?.iter() {
        let path: StorePath =
            String::from_utf8_lossy(evaluator.symbols.name(attribute.name)).parse()?;
        if !evaluator.files.is_valid(&path)? {
            bail!(pos, "'{path}' is not in the store");
        }
        let need = evaluator.force_attrs(attribute.value)?;
        let mut flag = |name| need.get(name).map_or(Ok(false), |slot| evaluator.force_bool(slot));
        if flag(sym::PATH)? {
            elements.push(Element::Path(path.clone()));
        }
        let all_outputs = flag(sym::ALL_OUTPUTS)?;
        let outputs = need.get(sym::OUTPUTS).map(|slot| evaluator.force_list(slot)).transpose()?;
        let outputs = outputs.map_or(&[][..], |outputs| outputs.as_slice());
        if (all_outputs || !outputs.is_empty()) && path.derivation_name().is_none() {
            bail!(pos, "'{path}' is no derivation and has no outputs");
        }
        if all_outputs {
            elements.push(Element::Closure(path.clone()));
        }
        for output in outputs {
            let output = String::from_utf8_lossy(evaluator.force_text(output)?);
            elements.push(Element::Output(path.clone(), output.into()));
        }
    }
    let added = evaluator.contexts.of(elements);
    let context = evaluator.contexts.union(*string.header(), added);
    Ok(evaluator.str_with(&string, context))
}
