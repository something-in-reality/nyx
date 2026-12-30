//! Evaluates compiled code.

use crate::{
    Settings,
    attrs::{Attribute, Attrs},
    builtins::{self, Regexes},
    code::{Call, Code, Expr, ExprId, Formals, Lambda, Name, NameKind, Select, Set, WithVariable},
    compile::compile,
    context::{Context, Contexts, Element},
    error::{Error, ErrorKind, Result, bail},
    files::Files,
    path::{as_path, normalize},
    source::{Pos, Sources},
    stack::with_stack,
    symbol::{Symbol, Symbols, sym},
    syntax::{self, Operator},
    thin::Thin,
    value::{Closure, Env, List, Ref, State, Str, Value},
};
use bumpalo::Bump;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::{cell::Cell, path::Path};
use store::HashModulo;

/// How deep calls may be nested, as in Nix. It ends an infinite recursion of functions.
const MAX_CALL_DEPTH: u32 = 10_000;

/// Evaluates expressions of the Nix language, and has everything that they share.
#[derive(Debug)]
pub struct Evaluator<'e> {
    pub(crate) arena: &'e Bump,
    pub(crate) settings: Settings,
    pub(crate) symbols: Symbols<'e>,
    pub(crate) contexts: Contexts<'e>,
    pub(crate) sources: Sources,
    pub(crate) code: Code<'e>,
    pub(crate) globals: FxHashMap<Symbol, Ref<'e>>,
    pub(crate) files: Files,
    /// The values of imported files by their resolved path.
    imports: FxHashMap<Vec<u8>, Ref<'e>>,
    pub(crate) modulo: HashModulo,
    pub(crate) regexes: Regexes,
    depth: u32,
}

/// What to do when a value is converted to a string.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Coercion {
    /// Convert null, booleans, numbers and lists as `toString` does.
    pub(crate) any: bool,
    /// Replace a path by its copy in the store.
    pub(crate) copy: bool,
}

/// `${…}` in a string.
pub(crate) const INTERPOLATE: Coercion = Coercion { any: false, copy: true };
/// The text of a path or a string.
pub(crate) const PATH_TEXT: Coercion = Coercion { any: false, copy: false };

/// A string that is being built.
#[derive(Debug, Default)]
pub(crate) struct Builder<'e> {
    pub(crate) text: Vec<u8>,
    pub(crate) context: Context<'e>,
}

impl<'e> Evaluator<'e> {
    /// An evaluator whose values live in `arena`.
    ///
    /// # Errors
    ///
    /// If the settings contradict each other; see [`Settings`].
    pub fn new(arena: &'e Bump, settings: Settings) -> Result<Self> {
        let mut evaluator = Self {
            arena,
            files: Files::new(&settings)?,
            settings,
            symbols: Symbols::new(arena),
            contexts: Contexts::new(arena),
            sources: Sources::default(),
            code: Code::default(),
            globals: FxHashMap::default(),
            imports: FxHashMap::default(),
            modulo: HashModulo::default(),
            regexes: Regexes::default(),
            depth: 0,
        };
        builtins::define(&mut evaluator);
        Ok(evaluator)
    }

    pub(crate) fn slot(&self, value: Value<'e>) -> Ref<'e> {
        self.arena.alloc(Cell::new(State::Value(value)))
    }

    /// A slot for the call of `function` with `arguments`.
    pub(crate) fn lazy_call(&self, function: Ref<'e>, arguments: &[Ref<'e>]) -> Ref<'e> {
        self.arena.alloc(Cell::new(State::Call(Thin::new(self.arena, function, arguments))))
    }

    pub(crate) fn str(&self, text: &[u8]) -> Value<'e> {
        self.str_with(text, None)
    }

    pub(crate) fn str_with(&self, text: &[u8], context: Context<'e>) -> Value<'e> {
        Value::String(Thin::new(self.arena, context, text))
    }

    pub(crate) fn path(&self, path: &[u8]) -> Value<'e> {
        Value::Path(Thin::new(self.arena, (), path))
    }

    pub(crate) fn list(&self, elements: &[Ref<'e>]) -> Value<'e> {
        Value::List(Thin::new(self.arena, (), elements))
    }

    /// A set of attributes with different names.
    pub(crate) fn attrs(&self, mut attributes: Vec<Attribute<'e>>) -> Value<'e> {
        attributes.sort_unstable_by_key(|attribute| attribute.name);
        Value::Attrs(Attrs::new(self.arena, &attributes))
    }

    /// A set of evaluated attributes without positions.
    pub(crate) fn record<const N: usize>(&self, fields: [(Symbol, Value<'e>); N]) -> Value<'e> {
        let attribute = |(name, value)| Attribute { name, pos: Pos::NONE, value: self.slot(value) };
        self.attrs(fields.map(attribute).to_vec())
    }

    /// The attributes in the order of their names.
    pub(crate) fn sorted(&self, attrs: Attrs<'e>) -> Vec<Attribute<'e>> {
        let mut attributes = attrs.iter().copied().collect::<Vec<_>>();
        attributes.sort_unstable_by_key(|attribute| self.symbols.name(attribute.name));
        attributes
    }

    /// Parses and compiles `text`, in which `scope` is defined.
    pub(crate) fn load(
        &mut self,
        file: Option<&Path>,
        text: &[u8],
        directory: &Path,
        scope: Attrs<'e>,
    ) -> Result<Ref<'e>> {
        let Some(source) = self.sources.add(file, text) else {
            bail!(Pos::NONE, "the sources are larger than 4 GB");
        };
        let tree = Bump::new();
        let node = syntax::parse(&tree, &mut self.symbols, &source, text, directory)?;
        let names = scope.iter().map(|attribute| attribute.name);
        let id = compile(self.arena, &mut self.code, &self.symbols, &self.globals, names, &node)?;
        let mut attributes = scope.iter();
        let env = Env(Thin::from_fn(self.arena, None, scope.len(), |_| {
            Cell::new(attributes.next().map(|attribute| attribute.value))
        }));
        Ok(self.delay(id, env))
    }

    /// Evaluates what is in `slot`.
    pub(crate) fn force(&mut self, slot: Ref<'e>) -> Result<Value<'e>> {
        match slot.get() {
            State::Value(value) => Ok(value),
            state => self.force_state(slot, state),
        }
    }

    #[inline(never)]
    fn force_state(&mut self, slot: Ref<'e>, state: State<'e>) -> Result<Value<'e>> {
        slot.set(State::Blackhole);
        let result = with_stack(|| match state {
            State::Value(value) => Ok(value),
            State::Thunk(Closure { id, env }) => self.eval(self.code.expression(id), env),
            State::Call(call) => {
                let function = self.force(call.header())?;
                self.call(function, call.as_slice(), Pos::NONE)
            }
            State::Blackhole => bail!(Pos::NONE, "infinite recursion encountered"),
        });
        // A thunk that fails gives the same error the next time.
        slot.set(result.as_ref().map_or(state, |&value| State::Value(value)));
        result
    }

    /// The slot of an expression that is evaluated when it is needed.
    fn delay(&mut self, id: ExprId, env: Env<'e>) -> Ref<'e> {
        match *self.code.expression(id) {
            Expr::Constant(slot) => return slot,
            Expr::Lambda(lambda) => return self.slot(Value::Lambda(lambda, env)),
            Expr::Variable { depth, index } => {
                if let Some(slot) = env.up(depth).get(index) {
                    return slot;
                }
            }
            _ => {}
        }
        self.arena.alloc(Cell::new(State::Thunk(Closure { id, env })))
    }

    fn scope(&self, outer: Env<'e>, length: usize) -> Env<'e> {
        Env(Thin::from_fn(self.arena, Some(outer), length, |_| Cell::new(None)))
    }

    /// Evaluates `expr` to weak head normal form.
    ///
    /// What continues in the same frame of the native stack is in this function, and the rest in others, to keep the
    /// frame small.
    fn eval(&mut self, mut expr: &'e Expr<'e>, mut env: Env<'e>) -> Result<Value<'e>> {
        loop {
            match expr {
                Expr::Constant(slot) => return self.force(slot),
                Expr::Variable { depth, index } => {
                    let slot = env.up(*depth).get(*index);
                    return self.force(
                        slot.expect("a scope is complete before its expressions are evaluated"),
                    );
                }
                Expr::WithVariable(variable) => return self.with_variable(variable, env),
                Expr::Position(pos) => return Ok(self.position(*pos)),
                Expr::Select(select) => return self.select(select, env),
                Expr::Has((subject, path)) => return self.has(subject, path, env).map(Value::Bool),
                Expr::Lambda(id) => return Ok(Value::Lambda(*id, env)),
                Expr::Call(call) => return self.eval_call(call, env),
                Expr::List(elements) => {
                    let list = Thin::from_fn(self.arena, (), elements.len(), |index| {
                        self.delay(elements[index], env)
                    });
                    return Ok(Value::List(list));
                }
                Expr::Set(set) => return self.set(set, env),
                Expr::Let(set, body) => {
                    env = self.enter(set, env);
                    expr = body;
                }
                Expr::With(scope, body) => {
                    let scope = self.delay(*scope, env);
                    env = self.scope(env, 1);
                    env.0[0].set(Some(scope));
                    expr = body;
                }
                Expr::Assert(condition, body, pos) => {
                    if !self.condition(condition, env, *pos)? {
                        return Err(Error::new(ErrorKind::Assertion, *pos, "assertion failed"));
                    }
                    expr = body;
                }
                Expr::If([condition, then, otherwise], pos) => {
                    expr = if self.condition(condition, env, *pos)? { then } else { otherwise };
                }
                Expr::Not(operand, pos) => {
                    return Ok(Value::Bool(!self.condition(operand, env, *pos)?));
                }
                Expr::Negate(operand, pos) => {
                    let value = self.eval(operand, env)?;
                    return builtins::arithmetic(Operator::Subtract, Value::Int(0), value, *pos);
                }
                Expr::Binary(
                    operator @ (Operator::And | Operator::Or | Operator::Implies),
                    [left, right],
                    pos,
                ) => {
                    let left = self.condition(left, env, *pos)?;
                    let decided = match operator {
                        Operator::And => !left,
                        _ => left == (*operator == Operator::Or),
                    };
                    if decided {
                        return Ok(Value::Bool(*operator != Operator::And));
                    }
                    return self.condition(right, env, *pos).map(Value::Bool);
                }
                Expr::Binary(operator, [left, right], pos) => {
                    let left = self.eval(left, env)?;
                    let right = self.eval(right, env)?;
                    return self.binary(*operator, left, right, *pos);
                }
                Expr::Interpolation(parts) => return self.interpolate(parts, env),
                Expr::PathInterpolation(parts) => return self.interpolate_path(parts, env),
            }
        }
    }

    fn condition(&mut self, expr: &'e Expr<'e>, env: Env<'e>, pos: Pos) -> Result<bool> {
        match self.eval(expr, env)? {
            Value::Bool(bool) => Ok(bool),
            other => bail!(pos, "expected a bool, found a {}", other.type_name()),
        }
    }

    #[inline(never)]
    fn with_variable(&mut self, variable: &WithVariable<'e>, env: Env<'e>) -> Result<Value<'e>> {
        for &depth in variable.scopes {
            let scope = env
                .up(depth)
                .get(0)
                .expect("a scope is complete before its expressions are evaluated");
            match self.force(scope)? {
                Value::Attrs(attrs) => {
                    if let Some(slot) = attrs.get(variable.name) {
                        return self.force(slot);
                    }
                }
                other => bail!(
                    variable.pos,
                    "expected a set after `with`, found a {}",
                    other.type_name()
                ),
            }
        }
        let message = format!("undefined variable '{}'", self.symbols.display(variable.name));
        Err(Error::new(ErrorKind::Syntax, variable.pos, message))
    }

    /// The name of an attribute, or none if it is dynamic and null.
    fn attribute_name(
        &mut self,
        expr: &'e Expr<'e>,
        env: Env<'e>,
        pos: Pos,
    ) -> Result<Option<Symbol>> {
        match self.eval(expr, env)? {
            Value::Null => Ok(None),
            Value::String(name) if name.header().is_none() => Ok(Some(self.symbols.intern(&name))),
            Value::String(_) => bail!(pos, "the name of an attribute cannot refer to a store path"),
            other => bail!(
                pos,
                "expected a string as the name of an attribute, found a {}",
                other.type_name()
            ),
        }
    }

    fn resolve_name(&mut self, name: &Name<'e>, env: Env<'e>) -> Result<Symbol> {
        match name.kind {
            NameKind::Static(symbol) => Ok(symbol),
            NameKind::Dynamic(expr) => match self.attribute_name(expr, env, name.pos)? {
                Some(symbol) => Ok(symbol),
                None => {
                    bail!(name.pos, "expected a string as the name of an attribute, found null")
                }
            },
        }
    }

    #[inline(never)]
    fn select(&mut self, select: &'e Select<'e>, env: Env<'e>) -> Result<Value<'e>> {
        let mut value = self.eval(&select.subject, env)?;
        for name in select.path {
            let symbol = self.resolve_name(name, env)?;
            let slot = match (value, &select.default) {
                (Value::Attrs(attrs), _) => attrs.get(symbol),
                (_, Some(_)) => None,
                (other, None) => {
                    let name_text = self.symbols.display(symbol);
                    bail!(
                        name.pos,
                        "expected a set with '{name_text}', found a {}",
                        other.type_name()
                    )
                }
            };
            value = match (slot, &select.default) {
                (Some(slot), _) => self.force(slot).map_err(|error| {
                    let message = format!(
                        "while evaluating the attribute '{}'",
                        self.symbols.display(symbol)
                    );
                    error.during(name.pos, message)
                })?,
                (None, Some(default)) => return self.eval(default, env),
                (None, None) => {
                    bail!(name.pos, "attribute '{}' missing", self.symbols.display(symbol))
                }
            };
        }
        Ok(value)
    }

    #[inline(never)]
    fn has(&mut self, subject: &'e Expr<'e>, path: &'e [Name<'e>], env: Env<'e>) -> Result<bool> {
        let mut value = self.eval(subject, env)?;
        for (index, name) in path.iter().enumerate() {
            let symbol = self.resolve_name(name, env)?;
            let Value::Attrs(attrs) = value else { return Ok(false) };
            let Some(slot) = attrs.get(symbol) else { return Ok(false) };
            if index + 1 < path.len() {
                value = self.force(slot)?;
            }
        }
        Ok(true)
    }

    /// The scope of a set.
    fn enter(&mut self, set: &'e Set<'e>, env: Env<'e>) -> Env<'e> {
        if !set.has_scope() {
            return env;
        }
        let attributes = if set.recursive { set.attributes } else { &[] };
        let scope = self.scope(env, attributes.len() + set.sources.len());
        let ids =
            attributes.iter().map(|attribute| attribute.value).chain(set.sources.iter().copied());
        for (cell, id) in scope.0.as_slice().iter().zip(ids) {
            cell.set(Some(if set.overrides().is_some() {
                // What a variable refers to may change.
                self.arena.alloc(Cell::new(State::Thunk(Closure { id, env: scope })))
            } else {
                self.delay(id, scope)
            }));
        }
        scope
    }

    #[inline(never)]
    fn set(&mut self, set: &'e Set<'e>, env: Env<'e>) -> Result<Value<'e>> {
        let scope = self.enter(set, env);
        let arena = self.arena;
        let attribute = |index: usize| {
            let definition = &set.attributes[index];
            let value = if set.recursive { scope.0[index].get() } else { None };
            let value = value.unwrap_or_else(|| self.delay(definition.value, scope));
            Attribute { name: definition.name, pos: definition.pos, value }
        };
        let mut attrs = Attrs::from_fn(arena, set.attributes.len(), attribute);
        if let Some(index) = set.overrides() {
            // They replace the variables of the set as well as its attributes.
            let overrides = scope.get(index).expect("all variables of the set are defined");
            let overrides = self.force_attrs(overrides)?;
            for (cell, definition) in scope.0.as_slice().iter().zip(set.attributes) {
                if let Some(value) = overrides.get(definition.name) {
                    cell.set(Some(value));
                }
            }
            attrs = attrs.update(overrides, arena);
        }
        if set.dynamic.is_empty() {
            return Ok(Value::Attrs(attrs));
        }
        let mut attributes = attrs.iter().copied().collect::<Vec<_>>();
        for (pos, name, value) in set.dynamic {
            let Some(name) = self.attribute_name(name, scope, *pos)? else { continue };
            if attributes.iter().any(|attribute| attribute.name == name) {
                bail!(*pos, "attribute '{}' is already defined", self.symbols.display(name));
            }
            attributes.push(Attribute { name, pos: *pos, value: self.delay(*value, scope) });
        }
        Ok(self.attrs(attributes))
    }

    #[inline(never)]
    fn eval_call(&mut self, call: &'e Call<'e>, env: Env<'e>) -> Result<Value<'e>> {
        let function = self.eval(&call.function, env)?;
        let arguments: SmallVec<[Ref<'e>; 4]> =
            call.arguments.iter().map(|&id| self.delay(id, env)).collect();
        self.call(function, &arguments, call.pos)
    }

    /// Runs one level of a recursion whose depth depends on values.
    pub(crate) fn nested<T>(&mut self, run: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth == MAX_CALL_DEPTH {
            bail!(Pos::NONE, "stack overflow: calls are nested more than {MAX_CALL_DEPTH} deep");
        }
        self.depth += 1;
        let result = with_stack(|| run(self));
        self.depth -= 1;
        result
    }

    /// Calls `function` with at least one argument.
    pub(crate) fn call(
        &mut self,
        function: Value<'e>,
        arguments: &[Ref<'e>],
        pos: Pos,
    ) -> Result<Value<'e>> {
        self.nested(|evaluator| evaluator.call_all(function, arguments, pos))
            .map_err(|error| error.at(pos))
    }

    fn call_all(
        &mut self,
        mut function: Value<'e>,
        mut arguments: &[Ref<'e>],
        pos: Pos,
    ) -> Result<Value<'e>> {
        while let [first, rest @ ..] = arguments {
            function = match function {
                Value::Lambda(id, env) => {
                    let lambda = self.code.lambda(id);
                    arguments = rest;
                    let result =
                        self.bind(lambda, env, first).and_then(|env| self.eval(&lambda.body, env));
                    result.map_err(|error| self.during_call(error, lambda, pos))?
                }
                Value::Builtin(builtin) => {
                    let Some((now, rest)) = arguments.split_at_checked(builtin.arity) else {
                        return Ok(Value::Partial(Thin::new(self.arena, builtin, arguments)));
                    };
                    arguments = rest;
                    (builtin.run)(self, now, pos).map_err(|error| {
                        error
                            .at(pos)
                            .during(pos, format!("while calling the builtin '{}'", builtin.name))
                    })?
                }
                Value::Partial(partial) => {
                    let all: SmallVec<[Ref<'e>; 4]> =
                        partial.iter().chain(arguments).copied().collect();
                    return self.call_all(Value::Builtin(partial.header()), &all, pos);
                }
                Value::Attrs(attrs) => {
                    let Some(functor) = attrs.get(sym::FUNCTOR) else {
                        bail!(pos, "expected a function, found a set");
                    };
                    let functor = self.force(functor)?;
                    self.call(functor, &[self.slot(function)], pos)?
                }
                other => bail!(pos, "expected a function, found a {}", other.type_name()),
            };
        }
        Ok(function)
    }

    #[cold]
    fn during_call(&self, error: Error, lambda: &Lambda<'e>, pos: Pos) -> Error {
        match lambda.label {
            Some(name) => {
                error.during(pos, format!("while calling '{}'", self.symbols.display(name)))
            }
            None => error.during(pos, "while calling an anonymous function"),
        }
    }

    /// The scope of the body of `lambda`.
    fn bind(&mut self, lambda: &'e Lambda<'e>, env: Env<'e>, argument: Ref<'e>) -> Result<Env<'e>> {
        let Some(Formals { formals, ellipsis }) = &lambda.formals else {
            return Ok(Env(Thin::from_fn(self.arena, Some(env), 1, |_| Cell::new(Some(argument)))));
        };
        let attrs = match self.force(argument)? {
            Value::Attrs(attrs) => attrs,
            other => {
                bail!(lambda.pos, "expected a set as the argument, found a {}", other.type_name())
            }
        };
        let env = self.scope(env, formals.len() + usize::from(lambda.name.is_some()));
        let cells = env.0.as_slice();
        if lambda.name.is_some() {
            cells[formals.len()].set(Some(argument));
        }
        let mut found = 0;
        for (cell, formal) in cells.iter().zip(*formals) {
            if let Some(slot) = attrs.get(formal.name) {
                cell.set(Some(slot));
                found += 1;
            } else if formal.default.is_none() {
                bail!(
                    lambda.pos,
                    "the argument has no attribute '{}'",
                    self.symbols.display(formal.name)
                );
            }
        }
        if !ellipsis && found < attrs.len() {
            let is_formal =
                |name| formals.binary_search_by_key(&name, |formal| formal.name).is_ok();
            let unexpected = attrs.iter().find(|attribute| !is_formal(attribute.name));
            let name = unexpected.map_or(sym::NAME, |attribute| attribute.name);
            bail!(
                lambda.pos,
                "the argument has the unexpected attribute '{}'",
                self.symbols.display(name)
            );
        }
        for (cell, formal) in cells.iter().zip(*formals) {
            if let (None, Some(default)) = (cell.get(), formal.default) {
                cell.set(Some(self.delay(default, env)));
            }
        }
        Ok(env)
    }

    #[inline(never)]
    fn binary(
        &mut self,
        operator: Operator,
        left: Value<'e>,
        right: Value<'e>,
        pos: Pos,
    ) -> Result<Value<'e>> {
        Ok(match operator {
            Operator::Equal => Value::Bool(self.equal(left, right)?),
            Operator::NotEqual => Value::Bool(!self.equal(left, right)?),
            Operator::Less => Value::Bool(self.less(left, right, pos)?),
            Operator::Greater => Value::Bool(self.less(right, left, pos)?),
            Operator::LessOrEqual => Value::Bool(!self.less(right, left, pos)?),
            Operator::GreaterOrEqual => Value::Bool(!self.less(left, right, pos)?),
            Operator::Update => match (left, right) {
                (Value::Attrs(left), Value::Attrs(right)) => {
                    Value::Attrs(left.update(right, self.arena))
                }
                (Value::Attrs(_), other) | (other, _) => {
                    bail!(pos, "expected two sets for `//`, found a {}", other.type_name())
                }
            },
            Operator::Concat => match (left, right) {
                (Value::List(left), Value::List(right)) => Value::List(self.concat(&[left, right])),
                (Value::List(_), other) | (other, _) => {
                    bail!(pos, "expected two lists for `++`, found a {}", other.type_name())
                }
            },
            Operator::Add => return self.add(left, right, pos),
            _ => return builtins::arithmetic(operator, left, right, pos),
        })
    }

    pub(crate) fn concat(&self, lists: &[List<'e>]) -> List<'e> {
        let mut lists_with_elements = lists.iter().filter(|list| !list.is_empty());
        match (lists_with_elements.next(), lists_with_elements.next()) {
            (None, _) => Thin::new(self.arena, (), &[]),
            (Some(list), None) => *list,
            _ => {
                let elements: Vec<_> =
                    lists.iter().flat_map(|list| list.as_slice()).copied().collect();
                Thin::new(self.arena, (), &elements)
            }
        }
    }

    /// `left + right`
    pub(crate) fn add(&mut self, left: Value<'e>, right: Value<'e>, pos: Pos) -> Result<Value<'e>> {
        match left {
            Value::Int(_) | Value::Float(_) => {
                builtins::arithmetic(Operator::Add, left, right, pos)
            }
            Value::Path(path) => {
                let right = self.coerce(right, PATH_TEXT, pos)?;
                if right.header().is_some() {
                    bail!(pos, "a string that refers to a store path cannot be appended to a path");
                }
                Ok(self.path(&normalize(&[&*path, &*right].concat())))
            }
            _ => {
                let coercion = Coercion { any: false, copy: matches!(left, Value::String(_)) };
                let left = self.coerce(left, coercion, pos)?;
                let right = self.coerce(right, coercion, pos)?;
                let context = self.contexts.union(*left.header(), *right.header());
                let text =
                    |index: usize| *left.get(index).unwrap_or_else(|| &right[index - left.len()]);
                Ok(Value::String(Thin::from_fn(
                    self.arena,
                    context,
                    left.len() + right.len(),
                    text,
                )))
            }
        }
    }

    #[inline(never)]
    fn interpolate(&mut self, parts: &'e [(Pos, Expr<'e>)], env: Env<'e>) -> Result<Value<'e>> {
        let mut builder = Builder::default();
        for (pos, part) in parts {
            let value = self.eval(part, env)?;
            self.append(&mut builder, value, INTERPOLATE, *pos)?;
        }
        Ok(self.finish(&builder))
    }

    #[inline(never)]
    fn interpolate_path(
        &mut self,
        parts: &'e [(Pos, Expr<'e>)],
        env: Env<'e>,
    ) -> Result<Value<'e>> {
        let mut builder = Builder::default();
        for (pos, part) in parts {
            let value = self.eval(part, env)?;
            self.append(&mut builder, value, PATH_TEXT, *pos)?;
            if builder.context.is_some() {
                bail!(*pos, "a string that refers to a store path cannot be appended to a path");
            }
        }
        Ok(self.path(&normalize(&builder.text)))
    }

    pub(crate) fn finish(&self, builder: &Builder<'e>) -> Value<'e> {
        self.str_with(&builder.text, builder.context)
    }

    /// Converts `value` to a string.
    pub(crate) fn coerce(
        &mut self,
        value: Value<'e>,
        coercion: Coercion,
        pos: Pos,
    ) -> Result<Str<'e>> {
        if let Value::String(string) = value {
            return Ok(string);
        }
        let mut builder = Builder::default();
        self.append(&mut builder, value, coercion, pos)?;
        Ok(Thin::new(self.arena, builder.context, &builder.text))
    }

    /// Converts `value` to a string at the end of `builder`.
    pub(crate) fn append(
        &mut self,
        builder: &mut Builder<'e>,
        value: Value<'e>,
        coercion: Coercion,
        pos: Pos,
    ) -> Result<()> {
        use std::io::Write;

        match value {
            Value::String(string) => {
                builder.text.extend_from_slice(&string);
                builder.context = self.contexts.union(builder.context, *string.header());
            }
            Value::Path(path) if coercion.copy => {
                let copy = self.copy_to_store(&path).map_err(|error| error.at(pos))?;
                builder.text.extend_from_slice(copy.to_string().as_bytes());
                let context = self.contexts.of([Element::Path(copy)]);
                builder.context = self.contexts.union(builder.context, context);
            }
            Value::Path(path) => builder.text.extend_from_slice(&path),
            Value::Attrs(attrs) => {
                let string = if let Some(function) = attrs.get(sym::TO_STRING) {
                    let function = self.force(function)?;
                    self.call(function, &[self.slot(value)], pos)?
                } else if let Some(path) = attrs.get(sym::OUT_PATH) {
                    self.force(path)?
                } else {
                    bail!(
                        pos,
                        "cannot convert a set without `outPath` or `__toString` to a string"
                    );
                };
                self.nested(|evaluator| evaluator.append(builder, string, coercion, pos))?;
            }
            Value::Bool(true) if coercion.any => builder.text.push(b'1'),
            Value::Bool(false) | Value::Null if coercion.any => {}
            Value::Int(int) if coercion.any => {
                write!(builder.text, "{int}").expect("a vector accepts all writes");
            }
            Value::Float(float) if coercion.any => {
                write!(builder.text, "{float:.6}").expect("a vector accepts all writes");
            }
            Value::List(list) if coercion.any => {
                for (index, element) in list.as_slice().iter().enumerate() {
                    let element = self.force(element)?;
                    self.nested(|evaluator| evaluator.append(builder, element, coercion, pos))?;
                    let is_empty_list = matches!(element, Value::List(list) if list.is_empty());
                    if index + 1 < list.len() && !is_empty_list {
                        builder.text.push(b' ');
                    }
                }
            }
            other => bail!(pos, "cannot convert a {} to a string", other.type_name()),
        }
        Ok(())
    }

    /// Whether two values are equal. Functions are not, unless they share a slot in equal lists or sets.
    pub(crate) fn equal(&mut self, left: Value<'e>, right: Value<'e>) -> Result<bool> {
        #[expect(
            clippy::cast_precision_loss,
            clippy::float_cmp,
            reason = "the language compares numbers so"
        )]
        Ok(match (left, right) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Int(int), Value::Float(float)) | (Value::Float(float), Value::Int(int)) => {
                int as f64 == float
            }
            (Value::String(a), Value::String(b)) => *a == *b,
            (Value::Path(a), Value::Path(b)) => *a == *b,
            (Value::List(a), Value::List(b)) => {
                a.len() == b.len() && self.equal_slots(a.iter().zip(b.iter()))?
            }
            (Value::Attrs(a), Value::Attrs(b)) => {
                if self.is_derivation(a)?
                    && self.is_derivation(b)?
                    && let (Some(a), Some(b)) = (a.get(sym::OUT_PATH), b.get(sym::OUT_PATH))
                {
                    return self.equal_slots(std::iter::once((&a, &b)));
                }
                a.iter()
                    .map(|attribute| attribute.name)
                    .eq(b.iter().map(|attribute| attribute.name))
                    && self
                        .equal_slots(a.iter().zip(b.iter()).map(|(a, b)| (&a.value, &b.value)))?
            }
            _ => false,
        })
    }

    fn equal_slots<'s>(
        &mut self,
        pairs: impl Iterator<Item = (&'s Ref<'e>, &'s Ref<'e>)>,
    ) -> Result<bool>
    where
        'e: 's,
    {
        for (left, right) in pairs {
            if std::ptr::eq(*left, *right) {
                continue;
            }
            let (left, right) = (self.force(left)?, self.force(right)?);
            if !self.nested(|evaluator| evaluator.equal(left, right))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn is_derivation(&mut self, attrs: Attrs<'e>) -> Result<bool> {
        let Some(kind) = attrs.get(sym::TYPE) else { return Ok(false) };
        Ok(matches!(self.force(kind)?, Value::String(kind) if *kind == *b"derivation"))
    }

    /// `left < right`
    pub(crate) fn less(&mut self, left: Value<'e>, right: Value<'e>, pos: Pos) -> Result<bool> {
        #[expect(clippy::cast_precision_loss, reason = "the language compares numbers so")]
        Ok(match (left, right) {
            (Value::Int(a), Value::Int(b)) => a < b,
            (Value::Float(a), Value::Float(b)) => a < b,
            (Value::Int(a), Value::Float(b)) => (a as f64) < b,
            (Value::Float(a), Value::Int(b)) => a < b as f64,
            (Value::String(a), Value::String(b)) => *a < *b,
            (Value::Path(a), Value::Path(b)) => *a < *b,
            (Value::List(a), Value::List(b)) => {
                for (a, b) in a.iter().zip(b.iter()) {
                    if !self.equal_slots(std::iter::once((a, b)))? {
                        let (a, b) = (self.force(a)?, self.force(b)?);
                        return self.nested(|evaluator| evaluator.less(a, b, pos));
                    }
                }
                a.len() < b.len()
            }
            (left, right) => {
                bail!(pos, "cannot compare a {} with a {}", left.type_name(), right.type_name())
            }
        })
    }

    /// The value of the file at `path`, or of `default.nix` in the directory there. It is loaded once if no other names
    /// than the global ones are in scope.
    pub(crate) fn import(&mut self, path: &[u8], scope: Option<Attrs<'e>>) -> Result<Ref<'e>> {
        let path = self.files.resolve_expression(path)?;
        if let (None, Some(slot)) = (scope, self.imports.get(&path)) {
            return Ok(slot);
        }
        let text = self.files.read(&path)?;
        let file = as_path(&path);
        let directory = file.parent().unwrap_or(file);
        let names = scope.unwrap_or_else(|| Attrs::new(self.arena, &[]));
        let slot = with_stack(|| self.load(Some(file), &text, directory, names))?;
        if scope.is_none() {
            self.imports.insert(path, slot);
        }
        Ok(slot)
    }
}
