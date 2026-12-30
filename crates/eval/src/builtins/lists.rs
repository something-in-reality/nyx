//! Lists.

use super::{Builtin, builtin};
use crate::{
    attrs::Attribute,
    error::{Result, bail},
    eval::Evaluator,
    source::Pos,
    symbol::sym,
    thin::Thin,
    value::{Ref, Value},
};
use rustc_hash::FxHashMap;

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("all", 2, |evaluator, args, pos| Ok(Value::Bool(!any(evaluator, args, false, pos)?))),
    builtin("any", 2, |evaluator, args, pos| any(evaluator, args, true, pos).map(Value::Bool)),
    builtin("concatLists", 1, |evaluator, args, _| {
        let lists = evaluator.force_list(args[0])?.as_slice();
        let lists =
            lists.iter().map(|list| evaluator.force_list(list)).collect::<Result<Vec<_>>>()?;
        Ok(Value::List(evaluator.concat(&lists)))
    }),
    builtin("concatMap", 2, concat_map),
    builtin("elem", 2, elem),
    builtin("elemAt", 2, |evaluator, args, pos| {
        let list = evaluator.force_list(args[0])?;
        let index = evaluator.force_int(args[1])?;
        match usize::try_from(index).ok().and_then(|index| list.as_slice().get(index)) {
            Some(element) => evaluator.force(element),
            None => bail!(pos, "a list of {} elements has no index {index}", list.len()),
        }
    }),
    builtin("filter", 2, filter),
    builtin("foldl'", 3, foldl),
    builtin("genList", 2, gen_list),
    builtin("genericClosure", 1, generic_closure),
    builtin("groupBy", 2, group_by),
    builtin("head", 1, |evaluator, args, pos| match evaluator.force_list(args[0])?.as_slice() {
        [first, ..] => evaluator.force(first),
        [] => bail!(pos, "the list is empty"),
    }),
    builtin("length", 1, |evaluator, args, _| {
        let length = evaluator.force_list(args[0])?.len();
        Ok(Value::Int(i64::try_from(length).expect("a list fits in memory")))
    }),
    builtin("map", 2, map),
    builtin("partition", 2, partition),
    builtin("sort", 2, sort),
    builtin("tail", 1, |evaluator, args, pos| match evaluator.force_list(args[0])?.as_slice() {
        [_, rest @ ..] => Ok(evaluator.list(rest)),
        [] => bail!(pos, "the list is empty"),
    }),
];

/// Whether the predicate returns `wanted` for some element.
fn any<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    wanted: bool,
    pos: Pos,
) -> Result<bool> {
    let predicate = evaluator.force_function(args[0])?;
    for element in evaluator.force_list(args[1])?.as_slice() {
        if evaluator.test(predicate, &[element], pos)? == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

fn elem<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let wanted = evaluator.force(args[0])?;
    for element in evaluator.force_list(args[1])?.as_slice() {
        let element = evaluator.force(element)?;
        if evaluator.equal(wanted, element)? {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn map<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], _: Pos) -> Result<Value<'e>> {
    let list = evaluator.force_list(args[1])?;
    if !list.is_empty() {
        evaluator.force_function(args[0])?;
    }
    let element = |index: usize| evaluator.lazy_call(args[0], &[list[index]]);
    Ok(Value::List(Thin::from_fn(evaluator.arena, (), list.len(), element)))
}

fn concat_map<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let function = evaluator.force_function(args[0])?;
    let mut lists = Vec::new();
    for element in evaluator.force_list(args[1])?.as_slice() {
        match evaluator.call(function, &[element], pos)? {
            Value::List(list) => lists.push(list),
            other => {
                bail!(pos, "expected the function to return a list, found a {}", other.type_name())
            }
        }
    }
    Ok(Value::List(evaluator.concat(&lists)))
}

fn filter<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let list = evaluator.force_list(args[1])?;
    if list.is_empty() {
        return Ok(Value::List(list));
    }
    let predicate = evaluator.force_function(args[0])?;
    let mut kept = Vec::new();
    for element in list.as_slice() {
        if evaluator.test(predicate, &[element], pos)? {
            kept.push(*element);
        }
    }
    Ok(if kept.len() == list.len() { Value::List(list) } else { evaluator.list(&kept) })
}

fn partition<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let predicate = evaluator.force_function(args[0])?;
    let (mut right, mut wrong) = (Vec::new(), Vec::new());
    for element in evaluator.force_list(args[1])?.as_slice() {
        let part =
            if evaluator.test(predicate, &[element], pos)? { &mut right } else { &mut wrong };
        part.push(*element);
    }
    Ok(evaluator
        .record([(sym::RIGHT, evaluator.list(&right)), (sym::WRONG, evaluator.list(&wrong))]))
}

fn group_by<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let function = evaluator.force_function(args[0])?;
    let mut groups = FxHashMap::<_, Vec<_>>::default();
    for element in evaluator.force_list(args[1])?.as_slice() {
        let name = evaluator.call(function, &[element], pos)?;
        let name = evaluator.force_text(evaluator.slot(name))?;
        groups.entry(evaluator.symbols.intern(name)).or_default().push(*element);
    }
    let attribute = |(name, group): (_, Vec<_>)| Attribute {
        name,
        pos: Pos::NONE,
        value: evaluator.slot(evaluator.list(&group)),
    };
    Ok(evaluator.attrs(groups.into_iter().map(attribute).collect()))
}

fn gen_list<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let length = evaluator.force_int(args[1])?;
    let Ok(length) = usize::try_from(length) else {
        bail!(pos, "a list cannot have {length} elements")
    };
    if length > 0 {
        evaluator.force_function(args[0])?;
    }
    let element = |index| {
        let index = i64::try_from(index).expect("the length is an integer");
        evaluator.lazy_call(args[0], &[evaluator.slot(Value::Int(index))])
    };
    Ok(Value::List(Thin::from_fn(evaluator.arena, (), length, element)))
}

/// Folds in a loop. Every intermediate result is evaluated, so no chain of thunks remains.
fn foldl<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let function = evaluator.force_function(args[0])?;
    let mut result = args[1];
    for element in evaluator.force_list(args[2])?.as_slice() {
        let value = evaluator.call(function, &[result, element], pos)?;
        result = evaluator.slot(value);
    }
    evaluator.force(result)
}

/// Merge sort, which is stable and defined for every comparison function, unlike the sort of the standard library.
fn sort<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let list = evaluator.force_list(args[1])?;
    if list.is_empty() {
        return Ok(Value::List(list));
    }
    let less = evaluator.force_function(args[0])?;
    let mut sorted = list.to_vec();
    let mut merged = Vec::with_capacity(sorted.len());
    let mut width = 1;
    while width < sorted.len() {
        for run in sorted.chunks(2 * width) {
            let (mut left, mut right) = run.split_at(width.min(run.len()));
            while let ([first, left_rest @ ..], [second, right_rest @ ..]) = (left, right) {
                if evaluator.test(less, &[second, first], pos)? {
                    merged.push(*second);
                    right = right_rest;
                } else {
                    merged.push(*first);
                    left = left_rest;
                }
            }
            merged.extend_from_slice(left);
            merged.extend_from_slice(right);
        }
        std::mem::swap(&mut sorted, &mut merged);
        merged.clear();
        width *= 2;
    }
    Ok(evaluator.list(&sorted))
}

/// The items that `operator` reaches from `startSet`, breadth first, without those whose `key` came before.
fn generic_closure<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    pos: Pos,
) -> Result<Value<'e>> {
    let attrs = evaluator.force_attrs(args[0])?;
    let Some(start) = attrs.get(sym::START_SET) else { bail!(pos, "attribute 'startSet' missing") };
    let start = evaluator.force_list(start)?;
    if start.is_empty() {
        return Ok(Value::List(start));
    }
    let Some(operator) = attrs.get(sym::OPERATOR) else {
        bail!(pos, "attribute 'operator' missing")
    };
    let operator = evaluator.force_function(operator)?;

    // The items found, of which those from `next` on have not been given to `operator`.
    let mut items = Vec::new();
    let mut next = 0;
    // The keys of `items`, sorted.
    let mut keys = Vec::new();
    let mut found = start;
    loop {
        for item in found.as_slice() {
            let Some(key) = evaluator.force_attrs(item)?.get(sym::KEY) else {
                bail!(pos, "attribute 'key' missing")
            };
            let key = evaluator.force(key)?;
            if let Some(index) = insertion_point(evaluator, &keys, key, pos)? {
                keys.insert(index, key);
                items.push(*item);
            }
        }
        let Some(item) = items.get(next) else { break };
        next += 1;
        let value = evaluator.call(operator, &[item], pos)?;
        found = evaluator.force_list(evaluator.slot(value))?;
    }
    Ok(evaluator.list(&items))
}

/// Where `key` belongs in `keys`, or none if it is there.
fn insertion_point<'e>(
    evaluator: &mut Evaluator<'e>,
    keys: &[Value<'e>],
    key: Value<'e>,
    pos: Pos,
) -> Result<Option<usize>> {
    let (mut low, mut high) = (0, keys.len());
    while low < high {
        let middle = usize::midpoint(low, high);
        if evaluator.less(keys[middle], key, pos)? {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(match keys.get(low) {
        Some(&next) if !evaluator.less(key, next, pos)? => None,
        _ => Some(low),
    })
}
