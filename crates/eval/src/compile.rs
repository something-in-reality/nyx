//! Compiles a syntax tree to [`Code`].

use crate::{
    attrs::Attrs,
    code::{
        Call, Code, Definition, Expr, ExprId, Formal, Formals, Lambda, LambdaId, Name, NameKind,
        Select, Set, WithVariable,
    },
    error::{Error, ErrorKind, Result},
    source::Pos,
    stack::with_stack,
    symbol::{Symbol, Symbols, sym},
    syntax::{self, Binding, Kind, Node, Operator, Parameter},
    thin::Thin,
    value::{Ref, State, Value},
};
use bumpalo::Bump;
use rustc_hash::FxHashMap;
use std::cell::Cell;

/// Compiles `node`, in which the names of `globals` and `scope` are defined.
///
/// The environment of the result has the values of `scope`, which is sorted.
pub(crate) fn compile<'e>(
    arena: &'e Bump,
    code: &mut Code<'e>,
    symbols: &Symbols<'e>,
    globals: &FxHashMap<Symbol, Ref<'e>>,
    scope: impl Iterator<Item = Symbol>,
    node: &Node<'_>,
) -> Result<ExprId> {
    let scopes = vec![Scope::names(scope)];
    Compiler { arena, code, symbols, globals, scopes }.lazy(node)
}

struct Compiler<'e, 'c> {
    arena: &'e Bump,
    code: &'c mut Code<'e>,
    symbols: &'c Symbols<'e>,
    globals: &'c FxHashMap<Symbol, Ref<'e>>,
    /// From the outside in.
    scopes: Vec<Scope>,
}

enum Scope {
    /// Names and their indices, sorted.
    Names(Vec<(Symbol, u32)>),
    With,
}

impl Scope {
    fn names(sorted: impl Iterator<Item = Symbol>) -> Self {
        Self::Names(sorted.zip(0..).collect())
    }
}

/// A definition whose name is one element of an attribute path.
#[derive(Clone, Copy)]
struct Entry<'a> {
    /// Where the path starts.
    pos: Pos,
    name: syntax::Name<'a>,
    /// The rest of the path.
    rest: &'a [syntax::Name<'a>],
    value: EntryValue<'a>,
}

#[derive(Clone, Copy)]
enum EntryValue<'a> {
    Node(Node<'a>),
    /// The variable of the same name in the enclosing scope.
    Inherited,
    /// The attribute of the same name of a source.
    InheritedFrom(usize),
}

/// The definitions of a set before they are combined.
#[derive(Default)]
struct Entries<'a> {
    entries: Vec<Entry<'a>>,
    sources: Vec<&'a Node<'a>>,
}

impl<'a> Entries<'a> {
    fn extend(&mut self, bindings: &'a [Binding<'a>]) {
        for binding in bindings {
            match *binding {
                Binding::Define { path, value } => {
                    self.entries.push(Entry {
                        pos: path[0].pos,
                        name: path[0],
                        rest: &path[1..],
                        value: EntryValue::Node(value),
                    });
                }
                Binding::Inherit { source, names } => {
                    let value = source.map_or(EntryValue::Inherited, |source| {
                        self.sources.push(source);
                        EntryValue::InheritedFrom(self.sources.len() - 1)
                    });
                    self.entries.extend(names.iter().map(|&(pos, name)| {
                        let name = syntax::Name { pos, kind: syntax::NameKind::Static(name) };
                        Entry { pos, name, rest: &[], value }
                    }));
                }
            }
        }
    }
}

impl<'e> Compiler<'e, '_> {
    fn constant(&self, value: Value<'e>) -> Expr<'e> {
        Expr::Constant(self.arena.alloc(Cell::new(State::Value(value))))
    }

    fn string(&self, text: &[u8]) -> Expr<'e> {
        self.constant(Value::String(Thin::new(self.arena, None, text)))
    }

    fn slice<T: Copy, U>(
        &mut self,
        items: &[U],
        mut each: impl FnMut(&mut Self, &U) -> Result<T>,
    ) -> Result<&'e [T]> {
        let items = items.iter().map(|item| each(self, item)).collect::<Result<Vec<_>>>()?;
        Ok(self.arena.alloc_slice_copy(&items))
    }

    /// Compiles an expression that is evaluated when its value is needed.
    fn lazy(&mut self, node: &Node<'_>) -> Result<ExprId> {
        let expr = self.expression(node)?;
        Ok(self.add(expr))
    }

    fn add(&mut self, expr: Expr<'e>) -> ExprId {
        let id = ExprId(
            u32::try_from(self.code.expressions.len()).expect("fewer than 2^32 expressions"),
        );
        self.code.expressions.push(self.arena.alloc(expr));
        id
    }

    fn scoped<T>(
        &mut self,
        scope: Scope,
        compile: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.scopes.push(scope);
        let result = compile(self);
        self.scopes.pop();
        result
    }

    fn expression(&mut self, node: &Node<'_>) -> Result<Expr<'e>> {
        with_stack(|| self.expression_inner(node))
    }

    fn expression_inner(&mut self, node: &Node<'_>) -> Result<Expr<'e>> {
        let pos = node.pos;
        Ok(match &node.kind {
            Kind::Int(int) => self.constant(Value::Int(*int)),
            Kind::Float(float) => self.constant(Value::Float(*float)),
            Kind::String(text) => self.string(text),
            Kind::Path(path) => self.constant(Value::Path(Thin::new(self.arena, (), path))),
            Kind::Interpolation(parts) => Expr::Interpolation(self.parts(parts)?),
            Kind::PathInterpolation(parts) => Expr::PathInterpolation(self.parts(parts)?),
            Kind::SearchPath(name) => {
                let function = self.variable(sym::FIND_FILE, pos, 0)?;
                let path = self.variable(sym::NIX_PATH, pos, 0)?;
                let arguments = [path, self.string(name)].map(|argument| self.add(argument));
                self.call(function, arguments, pos)
            }
            Kind::Variable(sym::CURRENT_POSITION) => Expr::Position(pos),
            Kind::Variable(name) => self.variable(*name, pos, 0)?,
            Kind::Select(subject, path, default) => {
                let subject = self.expression(subject)?;
                let path = self.path(path)?;
                let default = default.map(|default| self.expression(default)).transpose()?;
                Expr::Select(self.arena.alloc(Select { subject, path, default }))
            }
            Kind::Has(subject, path) => {
                Expr::Has(self.arena.alloc((self.expression(subject)?, self.path(path)?)))
            }
            Kind::Lambda(parameter, body) => Expr::Lambda(self.lambda(pos, parameter, body, None)?),
            Kind::Call(function, arguments) => {
                let function = self.expression(function)?;
                let arguments = self.slice(arguments, Self::lazy)?;
                Expr::Call(self.arena.alloc(Call { function, arguments, pos }))
            }
            Kind::List([]) => self.constant(Value::List(Thin::new(self.arena, (), &[]))),
            Kind::List(elements) => Expr::List(self.slice(elements, Self::lazy)?),
            Kind::Set(syntax::Set { bindings: [], .. }) => {
                self.constant(Value::Attrs(Attrs::new(self.arena, &[])))
            }
            Kind::Set(set) => {
                let mut entries = Entries::default();
                entries.extend(set.bindings);
                Expr::Set(self.set(set.recursive, entries, |_| Ok(()))?.0)
            }
            Kind::Let(bindings, body) => {
                let mut entries = Entries::default();
                entries.extend(bindings);
                let (set, body) = self.set(true, entries, |compiler| compiler.boxed(body))?;
                if let Some((pos, ..)) = set.dynamic.first() {
                    return Err(Error::new(
                        ErrorKind::Syntax,
                        *pos,
                        "`let` takes no dynamic names",
                    ));
                }
                Expr::Let(set, body)
            }
            Kind::With(scope, body) => {
                let scope = self.lazy(scope)?;
                Expr::With(scope, self.scoped(Scope::With, |compiler| compiler.boxed(body))?)
            }
            Kind::Assert(condition, body) => {
                Expr::Assert(self.boxed(condition)?, self.boxed(body)?, condition.pos)
            }
            Kind::If([condition, then, otherwise]) => {
                let branches = [
                    self.expression(condition)?,
                    self.expression(then)?,
                    self.expression(otherwise)?,
                ];
                Expr::If(self.arena.alloc(branches), condition.pos)
            }
            Kind::Not(operand) => Expr::Not(self.boxed(operand)?, pos),
            Kind::Negate(operand) => match self.redefined(Operator::Subtract, pos)? {
                Some(function) => {
                    let zero = self.constant(Value::Int(0));
                    let arguments = [self.add(zero), self.lazy(operand)?];
                    self.call(function, arguments, pos)
                }
                None => Expr::Negate(self.boxed(operand)?, pos),
            },
            Kind::Binary(operator, [left, right]) => {
                if let Some(function) = self.redefined(*operator, pos)? {
                    return self.redefined_operator(*operator, function, [left, right], pos);
                }
                let operands = [self.expression(left)?, self.expression(right)?];
                Expr::Binary(*operator, self.arena.alloc(operands), pos)
            }
        })
    }

    fn call(&self, function: Expr<'e>, arguments: [ExprId; 2], pos: Pos) -> Expr<'e> {
        let arguments = self.arena.alloc_slice_copy(&arguments);
        Expr::Call(self.arena.alloc(Call { function, arguments, pos }))
    }

    /// The variable that an expression has defined in place of the builtin function of `operator`.
    fn redefined(&self, operator: Operator, pos: Pos) -> Result<Option<Expr<'e>>> {
        let name = match operator {
            Operator::Subtract => sym::SUB,
            Operator::Multiply => sym::MUL,
            Operator::Divide => sym::DIV,
            Operator::Less
            | Operator::LessOrEqual
            | Operator::Greater
            | Operator::GreaterOrEqual => sym::LESS_THAN,
            _ => return Ok(None),
        };
        let function = self.variable(name, pos, 0)?;
        Ok((!matches!(function, Expr::Constant(_))).then_some(function))
    }

    /// An operator as a call of the function that an expression has defined for it.
    fn redefined_operator(
        &mut self,
        operator: Operator,
        function: Expr<'e>,
        [left, right]: [&Node<'_>; 2],
        pos: Pos,
    ) -> Result<Expr<'e>> {
        let mut arguments = [self.lazy(left)?, self.lazy(right)?];
        if matches!(operator, Operator::Greater | Operator::LessOrEqual) {
            arguments.reverse();
        }
        let call = self.call(function, arguments, pos);
        Ok(match operator {
            Operator::LessOrEqual | Operator::GreaterOrEqual => {
                Expr::Not(self.arena.alloc(call), pos)
            }
            _ => call,
        })
    }

    fn boxed(&mut self, node: &Node<'_>) -> Result<&'e Expr<'e>> {
        Ok(self.arena.alloc(self.expression(node)?))
    }

    fn parts(&mut self, parts: &[Node<'_>]) -> Result<&'e [(Pos, Expr<'e>)]> {
        self.slice(parts, |compiler, part| Ok((part.pos, compiler.expression(part)?)))
    }

    fn path(&mut self, path: &[syntax::Name<'_>]) -> Result<&'e [Name<'e>]> {
        self.slice(path, |compiler, name| {
            let kind = match name.kind {
                syntax::NameKind::Static(symbol) => NameKind::Static(symbol),
                syntax::NameKind::Dynamic(node) => NameKind::Dynamic(compiler.boxed(node)?),
            };
            Ok(Name { pos: name.pos, kind })
        })
    }

    /// The variable `name`, without a look at the innermost `skip` scopes.
    ///
    /// A `with` defines only what no other scope and no global does.
    fn variable(&self, name: Symbol, pos: Pos, skip: usize) -> Result<Expr<'e>> {
        let mut withs = Vec::new();
        for (depth, scope) in (0..).zip(self.scopes.iter().rev()).skip(skip) {
            match scope {
                Scope::Names(names) => {
                    if let Ok(found) = names.binary_search_by_key(&name, |&(name, _)| name) {
                        return Ok(Expr::Variable { depth, index: names[found].1 });
                    }
                }
                Scope::With => withs.push(depth),
            }
        }
        if let Some(value) = self.globals.get(&name) {
            Ok(Expr::Constant(value))
        } else if withs.is_empty() {
            let message = format!("undefined variable '{}'", self.symbols.display(name));
            Err(Error::new(ErrorKind::Syntax, pos, message))
        } else {
            let scopes = self.arena.alloc_slice_copy(&withs);
            Ok(Expr::WithVariable(self.arena.alloc(WithVariable { name, pos, scopes })))
        }
    }

    fn lambda(
        &mut self,
        pos: Pos,
        parameter: &Parameter<'_>,
        body: &Node<'_>,
        label: Option<Symbol>,
    ) -> Result<LambdaId> {
        let lambda = match *parameter {
            Parameter::Name(name) => {
                let body = self.scoped(Scope::names([name].into_iter()), |compiler| {
                    compiler.expression(body)
                })?;
                Lambda { pos, label, formals: None, name: Some(name), body }
            }
            Parameter::Set { formals, ellipsis, name } => {
                let mut formals = formals.to_vec();
                formals.sort_by_key(|formal| formal.name);
                let mut names: Vec<_> = formals.iter().map(|formal| formal.name).zip(0..).collect();
                names.extend(name.zip(u32::try_from(formals.len()).ok()));
                names.sort_unstable();
                if let Some([duplicate, _]) = names.array_windows().find(|[a, b]| a.0 == b.0) {
                    let message =
                        format!("duplicate parameter '{}'", self.symbols.display(duplicate.0));
                    return Err(Error::new(ErrorKind::Syntax, pos, message));
                }
                self.scoped(Scope::Names(names), |compiler| {
                    let formals = compiler.slice(&formals, |compiler, formal| {
                        let default = formal
                            .default
                            .as_ref()
                            .map(|default| compiler.lazy(default))
                            .transpose()?;
                        Ok(Formal { name: formal.name, pos: formal.pos, default })
                    })?;
                    let body = compiler.expression(body)?;
                    Ok(Lambda {
                        pos,
                        label,
                        formals: Some(Formals { formals, ellipsis }),
                        name,
                        body,
                    })
                })?
            }
        };
        let id =
            LambdaId(u32::try_from(self.code.lambdas.len()).expect("fewer than 2^32 functions"));
        self.code.lambdas.push(self.arena.alloc(lambda));
        Ok(id)
    }

    /// Compiles the definitions of a set, and with `body` something else in its scope.
    fn set<T>(
        &mut self,
        recursive: bool,
        entries: Entries<'_>,
        body: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<(&'e Set<'e>, T)> {
        let Entries { entries, sources } = entries;
        let mut dynamic = Vec::new();
        let mut fixed = Vec::new();
        for entry in entries {
            match entry.name.kind {
                syntax::NameKind::Static(symbol) => fixed.push((symbol, entry)),
                syntax::NameKind::Dynamic(name) => dynamic.push((name, entry)),
            }
        }
        fixed.sort_by_key(|&(symbol, _)| symbol);
        let groups: Vec<_> = fixed.chunk_by(|a, b| a.0 == b.0).collect();

        let has_scope = recursive || !sources.is_empty();
        if has_scope {
            let names = groups.iter().map(|group| group[0].0);
            self.scopes.push(Scope::names(names.filter(|_| recursive)));
        }
        let first_source = if recursive { groups.len() } else { 0 };
        let scope = EntryScope { enclosing: usize::from(has_scope), first_source };
        let sources = self.slice(&sources, |compiler, source| compiler.lazy(source))?;
        let attributes = self.slice(&groups, |compiler, group| {
            let (name, first) = group[0];
            Ok(Definition { name, pos: first.pos, value: compiler.definition(name, group, scope)? })
        })?;
        let dynamic = self.slice(&dynamic, |compiler, &(name, entry)| {
            let value = compiler.entry(None, &entry, scope)?;
            Ok((entry.pos, compiler.expression(name)?, value))
        })?;
        let body = body(self)?;
        if has_scope {
            self.scopes.pop();
        }
        Ok((self.arena.alloc(Set { recursive, attributes, sources, dynamic }), body))
    }

    /// Compiles all definitions of one attribute. More than one must be sets, which are combined.
    fn definition(
        &mut self,
        name: Symbol,
        group: &[(Symbol, Entry<'_>)],
        scope: EntryScope,
    ) -> Result<ExprId> {
        if let [(_, entry)] = group {
            return self.entry(Some(name), entry, scope);
        }
        let mut entries = Entries::default();
        let mut recursive = None;
        for (_, entry) in group {
            match (entry.rest, entry.value) {
                ([], EntryValue::Node(Node { kind: Kind::Set(set), .. })) => {
                    entries.extend(set.bindings);
                    recursive.get_or_insert(set.recursive);
                }
                ([next, rest @ ..], value) => {
                    entries.entries.push(Entry { pos: entry.pos, name: *next, rest, value });
                    recursive.get_or_insert(false);
                }
                _ => {
                    let message =
                        format!("attribute '{}' is already defined", self.symbols.display(name));
                    let pos = group.last().map_or(Pos::NONE, |(_, last)| last.pos);
                    return Err(Error::new(ErrorKind::Syntax, pos, message));
                }
            }
        }
        let set = self.set(recursive == Some(true), entries, |_| Ok(()))?.0;
        Ok(self.add(Expr::Set(set)))
    }

    /// Compiles the only definition of an attribute.
    fn entry(
        &mut self,
        name: Option<Symbol>,
        entry: &Entry<'_>,
        scope: EntryScope,
    ) -> Result<ExprId> {
        let value = match (entry.rest, entry.value, name) {
            ([next, rest @ ..], value, _) => {
                let entries = vec![Entry { pos: entry.pos, name: *next, rest, value }];
                Expr::Set(self.set(false, Entries { entries, sources: Vec::new() }, |_| Ok(()))?.0)
            }
            ([], EntryValue::Node(Node { pos, kind: Kind::Lambda(parameter, body) }), label) => {
                Expr::Lambda(self.lambda(pos, parameter, body, label)?)
            }
            ([], EntryValue::Node(node), _) => self.expression(&node)?,
            ([], EntryValue::Inherited, Some(name)) => {
                self.variable(name, entry.pos, scope.enclosing)?
            }
            ([], EntryValue::InheritedFrom(source), Some(name)) => {
                let index =
                    u32::try_from(scope.first_source + source).expect("fewer than 2^32 sources");
                let path = [Name { pos: entry.pos, kind: NameKind::Static(name) }];
                Expr::Select(self.arena.alloc(Select {
                    subject: Expr::Variable { depth: 0, index },
                    path: self.arena.alloc_slice_copy(&path),
                    default: None,
                }))
            }
            ([], _, None) => unreachable!("the parser gives `inherit` static names"),
        };
        Ok(self.add(value))
    }
}

/// Where the definitions of a set find what they inherit.
#[derive(Clone, Copy)]
struct EntryScope {
    /// The number of scopes between a definition and the enclosing scope.
    enclosing: usize,
    /// The index of the first source in the scope of the set.
    first_source: usize,
}
