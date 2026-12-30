//! Types, errors, evaluation order and imports.

use super::{Builtin, builtin};
use crate::{
    error::{Error, ErrorKind, Result},
    eval::{Coercion, Evaluator, PATH_TEXT},
    source::Pos,
    symbol::sym,
    value::{Ref, Value},
};
use rustc_hash::FxHashSet;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("abort", 1, |evaluator, args, pos| {
        let message = message(evaluator, args[0], pos)?;
        Err(Error::new(ErrorKind::Aborted, pos, format!("evaluation aborted: {message}")))
    }),
    builtin("addErrorContext", 2, |evaluator, args, pos| match evaluator.force(args[1]) {
        Err(error) => {
            let message = message(evaluator, args[0], pos)?;
            Err(error.during(Pos::NONE, message))
        }
        value => value,
    }),
    builtin("break", 1, |evaluator, args, _| evaluator.force(args[0])),
    builtin("deepSeq", 2, |evaluator, args, _| {
        deep_force(evaluator, args[0], &mut FxHashSet::default())?;
        evaluator.force(args[1])
    }),
    builtin("getEnv", 1, |evaluator, args, _| {
        let name = evaluator.force_text(args[0])?;
        if evaluator.settings.is_pure {
            return Ok(evaluator.str(b""));
        }
        let value = std::env::var_os(crate::path::as_path(name)).unwrap_or_default();
        Ok(evaluator.str(value.as_encoded_bytes()))
    }),
    builtin("import", 1, |evaluator, args, pos| {
        let path = evaluator.path_argument(args[0], pos)?;
        let slot = evaluator.import(&path, None)?;
        evaluator.force(slot)
    }),
    builtin("isAttrs", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Attrs(_)))
    }),
    builtin("isBool", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Bool(_)))
    }),
    builtin("isFloat", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Float(_)))
    }),
    builtin("isFunction", 1, |evaluator, args, _| {
        is(evaluator, args, |value| value.type_name() == "lambda")
    }),
    builtin("isInt", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Int(_)))
    }),
    builtin("isList", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::List(_)))
    }),
    builtin("isNull", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Null))
    }),
    builtin("isPath", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::Path(_)))
    }),
    builtin("isString", 1, |evaluator, args, _| {
        is(evaluator, args, |value| matches!(value, Value::String(_)))
    }),
    builtin("scopedImport", 2, |evaluator, args, pos| {
        let scope = evaluator.force_attrs(args[0])?;
        let path = evaluator.path_argument(args[1], pos)?;
        let slot = evaluator.import(&path, Some(scope))?;
        evaluator.force(slot)
    }),
    builtin("seq", 2, |evaluator, args, _| {
        evaluator.force(args[0])?;
        evaluator.force(args[1])
    }),
    builtin("throw", 1, |evaluator, args, pos| {
        let message = message(evaluator, args[0], pos)?;
        Err(Error::new(ErrorKind::Thrown, pos, message))
    }),
    builtin("toString", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        evaluator.coerce(value, Coercion { any: true, copy: false }, pos).map(Value::String)
    }),
    builtin("trace", 2, |evaluator, args, _| {
        let message = match evaluator.force(args[0])? {
            Value::String(message) => String::from_utf8_lossy(&message).into_owned(),
            other => format!("«{}»", other.type_name()),
        };
        eprintln!("trace: {message}");
        evaluator.force(args[1])
    }),
    // Nix evaluates the message only with the setting `trace-verbose`.
    builtin("traceVerbose", 2, |evaluator, args, _| evaluator.force(args[1])),
    builtin("tryEval", 1, |evaluator, args, _| {
        let (success, value) = match evaluator.force(args[0]) {
            Ok(value) => (true, value),
            Err(error) if error.is_catchable() => (false, Value::Bool(false)),
            Err(error) => return Err(error),
        };
        Ok(evaluator.record([(sym::SUCCESS, Value::Bool(success)), (sym::VALUE, value)]))
    }),
    builtin("typeOf", 1, |evaluator, args, _| {
        let name = evaluator.force(args[0])?.type_name();
        Ok(evaluator.str(name.as_bytes()))
    }),
    builtin("warn", 2, |evaluator, args, _| {
        let message = evaluator.force_string(args[0])?;
        eprintln!("evaluation warning: {}", String::from_utf8_lossy(&message));
        evaluator.force(args[1])
    }),
];

/// The seconds since 1970.
pub(super) fn current_time() -> i64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(time.as_secs()).unwrap_or(i64::MAX)
}

fn is<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    predicate: fn(&Value<'_>) -> bool,
) -> Result<Value<'e>> {
    let value = evaluator.force(args[0])?;
    Ok(Value::Bool(predicate(&value)))
}

fn message<'e>(evaluator: &mut Evaluator<'e>, slot: Ref<'e>, pos: Pos) -> Result<String> {
    let value = evaluator.force(slot)?;
    let message = evaluator.coerce(value, PATH_TEXT, pos)?;
    Ok(String::from_utf8_lossy(&message).into_owned())
}

/// Evaluates everything that `slot` contains. `seen` has the slots of lists and sets, which may contain themselves.
fn deep_force<'e>(
    evaluator: &mut Evaluator<'e>,
    slot: Ref<'e>,
    seen: &mut FxHashSet<*const std::cell::Cell<crate::value::State<'e>>>,
) -> Result<()> {
    match evaluator.force(slot)? {
        Value::List(list) if seen.insert(slot) => {
            for element in list.as_slice() {
                evaluator.nested(|evaluator| deep_force(evaluator, element, seen))?;
            }
        }
        Value::Attrs(attrs) if seen.insert(slot) => {
            for attribute in attrs.iter() {
                evaluator.nested(|evaluator| deep_force(evaluator, attribute.value, seen))?;
            }
        }
        _ => {}
    }
    Ok(())
}
