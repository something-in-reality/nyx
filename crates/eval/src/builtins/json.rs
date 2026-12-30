//! JSON and TOML.

use super::{Builtin, builtin};
use crate::{
    attrs::Attribute,
    context::Context,
    error::{Result, bail},
    eval::{Builder, Evaluator, INTERPOLATE},
    source::Pos,
    symbol::sym,
    value::{Ref, Value},
};
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use std::{fmt, io::Write};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("fromJSON", 1, |evaluator, args, pos| {
        let text = evaluator.force_text(args[0])?;
        let mut deserializer = serde_json::Deserializer::from_slice(text);
        let value = Seed(evaluator).deserialize(&mut deserializer);
        match value.and_then(|value| deserializer.end().map(|()| value)) {
            Ok(value) => Ok(value),
            Err(error) => bail!(pos, "invalid JSON: {error}"),
        }
    }),
    builtin("fromTOML", 1, |evaluator, args, pos| {
        let text = evaluator.force_text(args[0])?;
        let table = str::from_utf8(text).map_err(toml::de::Error::custom).and_then(toml::from_str);
        match table {
            Ok(table) => from_toml(evaluator, toml::Value::Table(table), pos),
            Err(error) => bail!(pos, "invalid TOML: {error}"),
        }
    }),
    builtin("toJSON", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let mut json = Builder::default();
        evaluator.write_json(&mut json, value, pos)?;
        Ok(evaluator.finish(&json))
    }),
];

fn from_toml<'e>(evaluator: &mut Evaluator<'e>, value: toml::Value, pos: Pos) -> Result<Value<'e>> {
    Ok(match value {
        toml::Value::String(text) => evaluator.str(text.as_bytes()),
        toml::Value::Integer(int) => Value::Int(int),
        toml::Value::Float(float) => Value::Float(float),
        toml::Value::Boolean(bool) => Value::Bool(bool),
        toml::Value::Datetime(_) => bail!(pos, "dates and times are not supported"),
        toml::Value::Array(elements) => {
            let mut list = Vec::with_capacity(elements.len());
            for element in elements {
                let element = from_toml(evaluator, element, pos)?;
                list.push(evaluator.slot(element));
            }
            evaluator.list(&list)
        }
        toml::Value::Table(table) => {
            let mut attributes = Vec::with_capacity(table.len());
            for (name, value) in table {
                let value = from_toml(evaluator, value, pos)?;
                let name = evaluator.symbols.intern(name.as_bytes());
                attributes.push(Attribute { name, pos: Pos::NONE, value: evaluator.slot(value) });
            }
            evaluator.attrs(attributes)
        }
    })
}

/// Reads a value of the language from JSON.
struct Seed<'e, 'v>(&'v mut Evaluator<'e>);

impl<'e, 'de> DeserializeSeed<'de> for Seed<'e, '_> {
    type Value = Value<'e>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value<'e>, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'e, 'de> Visitor<'de> for Seed<'e, '_> {
    type Value = Value<'e>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a value of the Nix language")
    }

    fn visit_unit<E>(self) -> Result<Value<'e>, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, bool: bool) -> Result<Value<'e>, E> {
        Ok(Value::Bool(bool))
    }

    fn visit_i64<E>(self, int: i64) -> Result<Value<'e>, E> {
        Ok(Value::Int(int))
    }

    fn visit_u64<E: serde::de::Error>(self, int: u64) -> Result<Value<'e>, E> {
        i64::try_from(int)
            .map(Value::Int)
            .map_err(|_| E::custom(format!("{int} is not in the range of integers")))
    }

    fn visit_f64<E>(self, float: f64) -> Result<Value<'e>, E> {
        Ok(Value::Float(float))
    }

    fn visit_str<E>(self, text: &str) -> Result<Value<'e>, E> {
        Ok(self.0.str(text.as_bytes()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<Value<'e>, A::Error> {
        let mut list = Vec::new();
        while let Some(value) = elements.next_element_seed(Seed(self.0))? {
            list.push(self.0.slot(value));
        }
        Ok(self.0.list(&list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value<'e>, A::Error> {
        let mut attributes = Vec::new();
        while let Some(name) = entries.next_key::<std::borrow::Cow<'_, str>>()? {
            let value = entries.next_value_seed(Seed(self.0))?;
            let value = self.0.slot(value);
            attributes.push(Attribute {
                name: self.0.symbols.intern(name.as_bytes()),
                pos: Pos::NONE,
                value,
            });
        }
        // The last of several entries with the same name counts.
        attributes.reverse();
        attributes.sort_by_key(|attribute| attribute.name);
        attributes.dedup_by_key(|attribute| attribute.name);
        Ok(self.0.attrs(attributes))
    }
}

impl<'e> Evaluator<'e> {
    /// Appends `value` as JSON to `json`, with the context of all strings in it.
    pub(crate) fn write_json(
        &mut self,
        json: &mut Builder<'e>,
        value: Value<'e>,
        pos: Pos,
    ) -> Result<()> {
        match value {
            Value::Null => json.text.extend_from_slice(b"null"),
            Value::Bool(bool) => json.text.extend_from_slice(if bool { b"true" } else { b"false" }),
            Value::Int(int) => write!(json.text, "{int}").expect("a vector accepts all writes"),
            Value::Float(float) => write_float(&mut json.text, float),
            Value::String(_) | Value::Path(_) => {
                let string = self.coerce(value, INTERPOLATE, pos)?;
                write_string(&mut json.text, &string, pos)?;
                self.add_context(json, *string.header());
            }
            Value::List(list) => {
                json.text.push(b'[');
                for (index, element) in list.as_slice().iter().enumerate() {
                    if index > 0 {
                        json.text.push(b',');
                    }
                    self.write_json_slot(json, element, pos)?;
                }
                json.text.push(b']');
            }
            Value::Attrs(attrs) if attrs.get(sym::TO_STRING).is_some() => {
                let string = self.coerce(value, INTERPOLATE, pos)?;
                write_string(&mut json.text, &string, pos)?;
                self.add_context(json, *string.header());
            }
            Value::Attrs(attrs) => {
                if let Some(path) = attrs.get(sym::OUT_PATH) {
                    return self.write_json_slot(json, path, pos);
                }
                json.text.push(b'{');
                for (index, attribute) in self.sorted(attrs).into_iter().enumerate() {
                    if index > 0 {
                        json.text.push(b',');
                    }
                    write_string(&mut json.text, self.symbols.name(attribute.name), pos)?;
                    json.text.push(b':');
                    self.write_json_slot(json, attribute.value, pos).map_err(|error| {
                        let message = format!(
                            "while evaluating the attribute '{}'",
                            self.symbols.display(attribute.name)
                        );
                        error.during(attribute.pos, message)
                    })?;
                }
                json.text.push(b'}');
            }
            Value::Lambda(..) | Value::Builtin(_) | Value::Partial(_) => {
                bail!(pos, "a function cannot be converted to JSON")
            }
        }
        Ok(())
    }

    fn write_json_slot(&mut self, json: &mut Builder<'e>, slot: Ref<'e>, pos: Pos) -> Result<()> {
        let value = self.force(slot)?;
        self.nested(|evaluator| evaluator.write_json(json, value, pos))
    }

    fn add_context(&mut self, builder: &mut Builder<'e>, context: Context<'e>) {
        builder.context = self.contexts.union(builder.context, context);
    }
}

pub(super) fn write_string(out: &mut Vec<u8>, text: &[u8], pos: Pos) -> Result<()> {
    let Ok(text) = str::from_utf8(text) else {
        bail!(pos, "the string '{}' is not valid UTF-8", String::from_utf8_lossy(text));
    };
    serde_json::to_writer(out, text).expect("a vector accepts all writes");
    Ok(())
}

/// The shortest digits that give the same float, with an exponent if it is less than -4 or greater than 15.
fn write_float(out: &mut Vec<u8>, float: f64) {
    if !float.is_finite() {
        out.extend_from_slice(b"null");
        return;
    }
    let scientific = format!("{float:e}");
    let (digits, exponent) = scientific.split_once('e').expect("the format has an exponent");
    let exponent: i32 = exponent.parse().expect("the exponent is an integer");
    if (-4..15).contains(&exponent) {
        write!(out, "{float:?}")
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        write!(out, "{digits}e{sign}{:02}", exponent.abs())
    }
    .expect("a vector accepts all writes");
}
