//! Values in the syntax of the language, as `nix eval` prints them.

use std::collections::HashSet;
use std::io::Write as _;

use crate::{
    Error, Evaluator, Thunk,
    attrs::Attrs,
    error::Result,
    source::Pos,
    stack,
    symbol::sym,
    value::{Ref, Value},
};

/// The words that are no names of attributes without quotes.
const KEYWORDS: [&[u8]; 9] =
    [b"assert", b"else", b"if", b"in", b"inherit", b"let", b"rec", b"then", b"with"];

struct Printer {
    text: Vec<u8>,
    /// The addresses of the sets and lists so far, which are printed once.
    seen: HashSet<usize>,
}

impl<'e> Evaluator<'e> {
    /// The value in the syntax of the language, with everything in it. What has no syntax is a description in `«…»`,
    /// among it derivations, a set or list that was printed before, and the errors of what is in the value.
    ///
    /// # Errors
    ///
    /// If the evaluation of the value itself fails.
    pub fn show(&mut self, thunk: Thunk<'e>) -> Result<String, Error> {
        let mut printer = Printer { text: Vec::new(), seen: HashSet::new() };
        stack::with_large_stack(|| {
            let value = self.force(thunk.0)?;
            self.nested(|evaluator| evaluator.show_value(&mut printer, value))
        })?;
        Ok(String::from_utf8_lossy(&printer.text).into_owned())
    }

    /// Calls the function `thunk` with those of `arguments` that it has parameters for. Another value, and a function
    /// whose parameter is not a set, is returned as it is.
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or a parameter has neither an argument nor a default.
    pub fn call_with(
        &mut self,
        thunk: Thunk<'e>,
        arguments: &[(String, Thunk<'e>)],
    ) -> Result<Thunk<'e>, Error> {
        let mut function = thunk.0;
        let value = loop {
            match stack::with_large_stack(|| self.force(function))? {
                Value::Attrs(attrs) if let Some(functor) = attrs.get(sym::FUNCTOR) => {
                    function = self.lazy_call(functor, &[function]);
                }
                value => break value,
            }
        };
        let Value::Lambda(id, _) = value else { return Ok(Thunk(function)) };
        let Some(formals) = &self.code.lambda(id).formals else { return Ok(Thunk(function)) };
        let mut passed = Vec::new();
        for (name, value) in arguments {
            let symbol = self.symbols.intern(name.as_bytes());
            if formals.ellipsis || formals.formals.iter().any(|formal| formal.name == symbol) {
                passed.push((name.clone(), *value));
            }
        }
        let argument = self.thunk(crate::Data::Attributes(passed));
        Ok(Thunk(self.lazy_call(function, &[argument.0])))
    }

    /// Writes something in a value.
    fn show_slot(&mut self, printer: &mut Printer, slot: Ref<'e>) -> Result<()> {
        self.nested(|evaluator| {
            let result = evaluator.force(slot);
            let result = result.and_then(|value| evaluator.show_value(printer, value));
            if let Err(error) = result {
                printer.text.extend(format!("«error: {error}»").bytes());
            }
            Ok(())
        })
    }

    fn show_value(&mut self, printer: &mut Printer, value: Value<'e>) -> Result<()> {
        match value {
            Value::Null => printer.text.extend(b"null"),
            Value::Bool(bool) => printer.text.extend(bool.to_string().bytes()),
            Value::Int(int) => printer.text.extend(int.to_string().bytes()),
            Value::Float(float) => {
                printer.text.extend(crate::builtins::general(float).bytes());
            }
            Value::String(string) => quote(&mut printer.text, &string),
            Value::Path(path) => printer.text.extend(path.as_slice()),
            Value::List(list) => {
                let elements = list.as_slice();
                if !elements.is_empty() && !printer.seen.insert(elements.as_ptr().addr()) {
                    printer.text.extend("«repeated»".bytes());
                    return Ok(());
                }
                printer.text.extend(b"[ ");
                for element in elements {
                    self.show_slot(printer, element)?;
                    printer.text.push(b' ');
                }
                printer.text.push(b']');
            }
            Value::Attrs(attrs) => self.show_attrs(printer, attrs)?,
            Value::Lambda(id, _) => {
                let lambda = self.code.lambda(id);
                printer.text.extend("«lambda ".bytes());
                if let Some(label) = lambda.label {
                    printer.text.extend(self.symbols.name(label));
                    printer.text.push(b' ');
                }
                self.show_position(printer, lambda.pos);
            }
            Value::Builtin(builtin) => {
                printer.text.extend(format!("«primop {}»", builtin.name).bytes());
            }
            Value::Partial(application) => {
                let name = application.header().name;
                printer.text.extend(format!("«partially applied primop {name}»").bytes());
            }
        }
        Ok(())
    }

    fn show_position(&self, printer: &mut Printer, pos: Pos) {
        match self.sources.locate(pos) {
            Some(location) => {
                write!(printer.text, "@ {location}»").expect("a vector accepts all writes");
            }
            None => printer.text.extend("@ «none»»".bytes()),
        }
    }

    fn show_attrs(&mut self, printer: &mut Printer, attrs: Attrs<'e>) -> Result<()> {
        if self.is_derivation(attrs)? {
            let path = attrs.get(sym::DRV_PATH).map(|path| self.force_string(path)).transpose()?;
            printer.text.extend("«derivation".bytes());
            if let Some(path) = path {
                printer.text.push(b' ');
                printer.text.extend(path.as_slice());
            }
            printer.text.extend("»".bytes());
            return Ok(());
        }
        let attributes = self.sorted(attrs);
        // All empty sets are the same one.
        let address = if attributes.is_empty() { 0 } else { attrs.address() };
        if !printer.seen.insert(address) {
            printer.text.extend("«repeated»".bytes());
            return Ok(());
        }
        printer.text.extend(b"{ ");
        for attribute in attributes {
            let name = self.symbols.name(attribute.name);
            if is_identifier(name) {
                printer.text.extend(name);
            } else {
                quote(&mut printer.text, name);
            }
            printer.text.extend(b" = ");
            self.show_slot(printer, attribute.value)?;
            printer.text.extend(b"; ");
        }
        printer.text.push(b'}');
        Ok(())
    }
}

fn is_identifier(name: &[u8]) -> bool {
    let is_start = |byte: &u8| byte.is_ascii_alphabetic() || *byte == b'_';
    name.first().is_some_and(is_start)
        && name.iter().all(|byte| is_start(byte) || byte.is_ascii_digit() || b"'-".contains(byte))
        && !KEYWORDS.contains(&name)
}

/// Writes a string literal.
fn quote(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    let mut rest = text;
    while let [byte, after @ ..] = rest {
        rest = after;
        match byte {
            b'"' | b'\\' => out.extend([b'\\', *byte]),
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            b'\t' => out.extend(b"\\t"),
            b'$' if after.first() == Some(&b'{') => out.extend(b"\\$"),
            byte => out.push(*byte),
        }
    }
    out.push(b'"');
}
