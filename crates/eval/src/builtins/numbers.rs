//! Arithmetic.

use super::{Builtin, builtin};
use crate::{
    error::{Result, bail},
    eval::Evaluator,
    source::Pos,
    syntax::Operator,
    value::{Ref, Value},
};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("add", 2, |evaluator, args, pos| numbers(evaluator, args, Operator::Add, pos)),
    builtin("bitAnd", 2, |evaluator, args, _| bits(evaluator, args, |a, b| a & b)),
    builtin("bitOr", 2, |evaluator, args, _| bits(evaluator, args, |a, b| a | b)),
    builtin("bitXor", 2, |evaluator, args, _| bits(evaluator, args, |a, b| a ^ b)),
    builtin("ceil", 1, |evaluator, args, pos| round(evaluator, args[0], f64::ceil, pos)),
    builtin("div", 2, |evaluator, args, pos| numbers(evaluator, args, Operator::Divide, pos)),
    builtin("floor", 1, |evaluator, args, pos| round(evaluator, args[0], f64::floor, pos)),
    builtin("lessThan", 2, |evaluator, args, pos| {
        let (left, right) = (evaluator.force(args[0])?, evaluator.force(args[1])?);
        evaluator.less(left, right, pos).map(Value::Bool)
    }),
    builtin("mul", 2, |evaluator, args, pos| numbers(evaluator, args, Operator::Multiply, pos)),
    builtin("sub", 2, |evaluator, args, pos| numbers(evaluator, args, Operator::Subtract, pos)),
];

/// `left operator right` for numbers, as a float if one of them is.
#[expect(clippy::cast_precision_loss, reason = "the language converts integers so")]
pub(crate) fn arithmetic<'e>(
    operator: Operator,
    left: Value<'e>,
    right: Value<'e>,
    pos: Pos,
) -> Result<Value<'e>> {
    let (left, right) = match (left, right) {
        (Value::Int(left), Value::Int(right)) => {
            let result = match operator {
                Operator::Add => left.checked_add(right),
                Operator::Subtract => left.checked_sub(right),
                Operator::Multiply => left.checked_mul(right),
                _ if right == 0 => bail!(pos, "division by zero"),
                _ => left.checked_div(right),
            };
            return match result {
                Some(int) => Ok(Value::Int(int)),
                None => bail!(
                    pos,
                    "integer overflow in the operation {operator:?} of {left} and {right}"
                ),
            };
        }
        (Value::Float(left), Value::Float(right)) => (left, right),
        (Value::Int(left), Value::Float(right)) => (left as f64, right),
        (Value::Float(left), Value::Int(right)) => (left, right as f64),
        (Value::Int(_) | Value::Float(_), other) | (other, _) => {
            bail!(pos, "expected a number, found a {}", other.type_name())
        }
    };
    Ok(Value::Float(match operator {
        Operator::Add => left + right,
        Operator::Subtract => left - right,
        Operator::Multiply => left * right,
        _ if right == 0.0 => bail!(pos, "division by zero"),
        _ => left / right,
    }))
}

fn numbers<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    operator: Operator,
    pos: Pos,
) -> Result<Value<'e>> {
    let (left, right) = (evaluator.force(args[0])?, evaluator.force(args[1])?);
    arithmetic(operator, left, right, pos)
}

fn bits<'e>(
    evaluator: &mut Evaluator<'e>,
    args: &[Ref<'e>],
    operation: fn(i64, i64) -> i64,
) -> Result<Value<'e>> {
    Ok(Value::Int(operation(evaluator.force_int(args[0])?, evaluator.force_int(args[1])?)))
}

fn round<'e>(
    evaluator: &mut Evaluator<'e>,
    slot: Ref<'e>,
    round: fn(f64) -> f64,
    pos: Pos,
) -> Result<Value<'e>> {
    let float = match evaluator.force(slot)? {
        Value::Float(float) => round(float),
        value @ Value::Int(_) => return Ok(value),
        other => bail!(pos, "expected a number, found a {}", other.type_name()),
    };
    // 2^63 is a float, and the largest integer is not.
    let limit = 2_f64.powi(63);
    if !(-limit..limit).contains(&float) {
        bail!(pos, "{float} is not in the range of integers");
    }
    #[expect(clippy::cast_possible_truncation, reason = "the range is checked")]
    Ok(Value::Int(float as i64))
}
