//! The AST evaluator. Port of `interpreter/interpreter.ts`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures::future::LocalBoxFuture;

use super::coerce::{coerce_to_number, coerce_to_string, to_primitive, Hint};
use super::errors::*;
use super::function::{make_function, Closure, FuncImpl, NResult};
use super::iteration::{self, builtin_cursor};
use super::limits::{check_string_length, MAX_CALL_DEPTH};
use super::generators::{suspend_body, GeneratorHandle, ReqKind};
use super::references::reject_circular_insertion;
use super::{new_env, Binding, Env, Rt, Site};
use crate::ast::*;
use crate::object::{
    self, define, get_with_receiver, has, has_prototype, record, remove, set, Obj, ObjKind, Slot, FROZEN, HIDDEN,
};
use crate::value::{JsStr, PropKey, Sym, ToolRef, Value};

/// A statement's completion.
#[derive(Clone)]
pub enum Completion {
    Normal,
    Return(Value),
    Break(Option<Rc<str>>),
    Continue(Option<Rc<str>>),
}

type Labels = Option<Rc<Vec<Rc<str>>>>;

fn has_label(labels: &Labels, label: &Rc<str>) -> bool {
    labels.as_ref().map(|l| l.iter().any(|x| x == label)).unwrap_or(false)
}

/// What a loop does with its body's result: exit with a completion, or None to keep iterating.
fn loop_exit(result: Completion, labels: &Labels) -> Option<Completion> {
    match result {
        Completion::Return(_) => Some(result),
        Completion::Break(Some(ref l)) if !has_label(labels, l) => Some(result),
        Completion::Break(_) => Some(Completion::Normal),
        Completion::Continue(Some(ref l)) if !has_label(labels, l) => Some(result),
        _ => None,
    }
}

/// A property key as evaluated: numbers stay numbers so tool paths can reject them.
#[derive(Clone)]
enum EvKey {
    Str(JsStr),
    Num(f64),
    Sym(Sym),
}

impl EvKey {
    fn prop(&self) -> PropKey {
        match self {
            EvKey::Str(s) => PropKey::Str(s.clone()),
            EvKey::Num(n) => PropKey::Str(JsStr::from(crate::number::to_string(*n))),
            EvKey::Sym(s) => PropKey::Sym(*s),
        }
    }
}

/// ToPropertyKey on a primitive (or an opaque value, which keeps its built-in string form).
fn primitive_key(value: &Value) -> EvKey {
    match value {
        Value::String(s) => EvKey::Str(s.clone()),
        Value::Number(n) => EvKey::Num(*n),
        Value::Symbol(s) => EvKey::Sym(*s),
        other => EvKey::Str(coerce_to_string(other)),
    }
}

#[derive(Clone, Copy)]
enum BindMode {
    Declare { mutable: bool, initialize: bool },
    Assign,
}

/// A resolved member: the object to read through and the receiver inherited accessors see.
enum MemberRef {
    Prop { target: Obj, key: PropKey, receiver: Value },
    /// `super.x`: read from `base` (the home object's prototype) with `this` as the receiver.
    Super { base: Obj, key: PropKey, this: Value },
    Tool(ToolRef),
    Value(Value),
    /// `null.x = v`: the failure to raise once `v` is evaluated (2.4.5).
    Nullish(Thrown),
}

/// A class constructor (a program function made by a class).
fn is_class(o: &Obj) -> bool {
    o.closure().is_some_and(|c| c.class.borrow().is_some())
}

/// How a method, accessor or field key names its function: `[Symbol.iterator]` for a symbol.
fn key_label(key: &PropKey) -> String {
    match key {
        PropKey::Sym(sym) => format!("[{}]", sym.label()),
        other => other.display(),
    }
}

/// Native engines name the callee (`search(...).catch is not a function`), including call chains.
fn callee_description(node: Option<&Expr>) -> Option<String> {
    match node? {
        Expr::Ident(i) => Some(i.name.to_string()),
        Expr::Call { callee, .. } => callee_description(Some(callee)).map(|t| format!("{t}(...)")),
        Expr::Member(m) => {
            let key = match &m.property {
                MemberProp::Ident(i) => i.name.to_string(),
                MemberProp::Computed(e) => match &**e {
                    Expr::Lit(Lit { value: LitValue::String(s), .. }) => String::from_utf16_lossy(s),
                    _ => return None,
                },
                MemberProp::Private(_) => return None,
            };
            let object = callee_description(Some(&m.object))?;
            Some(format!("{object}.{key}"))
        }
        _ => None,
    }
}

/// A string literal's value as a Rust string (module specifiers).
fn lit_string(node: &Lit) -> String {
    match &node.value {
        LitValue::String(units) => String::from_utf16_lossy(units),
        _ => String::new(),
    }
}

fn literal(node: &Lit) -> JsResult<Value> {
    Ok(match &node.value {
        LitValue::Null => Value::Null,
        LitValue::Bool(b) => Value::Bool(*b),
        LitValue::Number(n) => Value::Number(*n),
        LitValue::String(s) => Value::String(JsStr::from_rc(s.clone())),
        LitValue::BigInt(digits) => {
            let Some(n) = crate::bigint::literal_within_limit(digits) else {
                return Err(range_error_at("Maximum BigInt size exceeded", node.loc));
            };
            Value::bigint(n)
        }
        LitValue::Regex { .. } => return Err(unsupported_syntax("RegExpLiteral", node.loc)),
    })
}

fn literal_key(node: &Lit) -> JsResult<EvKey> {
    Ok(primitive_key(&literal(node)?))
}

fn instanceof_value(lhs: &Value, rhs: &Value, node: Loc) -> JsResult<bool> {
    let Value::Object(r) = rhs else {
        return Err(type_error_at("The right-hand side of 'instanceof' is not callable.", node));
    };
    if !r.is_callable() {
        return Err(type_error_at("The right-hand side of 'instanceof' is not callable.", node));
    }
    let prototype = object::get(r, &PropKey::str("prototype")).map_err(|e| locate(e, Some(node)))?;
    let Value::Object(p) = prototype else {
        return Err(type_error_at("The right-hand side of 'instanceof' has no 'prototype' object.", node));
    };
    Ok(has_prototype(lhs, &p))
}

pub fn collect_pattern_names(pattern: &Pat, out: &mut Vec<Rc<str>>) {
    match pattern {
        Pat::Ident(i) => out.push(i.name.clone()),
        Pat::Assign { left, .. } => collect_pattern_names(left, out),
        Pat::Rest { argument, .. } => collect_pattern_names(argument, out),
        Pat::Array { elements, .. } => {
            for e in elements.iter().flatten() {
                collect_pattern_names(e, out);
            }
        }
        Pat::Object { properties, .. } => {
            for p in properties {
                match p {
                    ObjectPatMember::Rest { argument, .. } => collect_pattern_names(argument, out),
                    ObjectPatMember::Prop(p) => collect_pattern_names(&p.value, out),
                }
            }
        }
        Pat::Member(_) => {}
    }
}

pub(crate) fn pattern_names(pattern: &Pat) -> Vec<Rc<str>> {
    let mut out = Vec::new();
    collect_pattern_names(pattern, &mut out);
    out
}

// `var` names declared anywhere in a function body except inside nested functions.
pub(crate) fn collect_var_names(node: &Stmt, out: &mut Vec<Rc<str>>) {
    match node {
        Stmt::VarDecl(d) => {
            if d.kind == VarKind::Var {
                for decl in &d.declarations {
                    collect_pattern_names(&decl.id, out);
                }
            }
        }
        Stmt::Block(b) => b.body.iter().for_each(|s| collect_var_names(s, out)),
        Stmt::If { consequent, alternate, .. } => {
            collect_var_names(consequent, out);
            if let Some(a) = alternate {
                collect_var_names(a, out);
            }
        }
        Stmt::For { init, body, .. } => {
            if let Some(ForInit::Var(d)) = init
                && d.kind == VarKind::Var
            {
                for decl in &d.declarations {
                    collect_pattern_names(&decl.id, out);
                }
            }
            collect_var_names(body, out);
        }
        Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
            if let ForHead::Var(d) = left
                && d.kind == VarKind::Var
            {
                for decl in &d.declarations {
                    collect_pattern_names(&decl.id, out);
                }
            }
            collect_var_names(body, out);
        }
        Stmt::While { body, .. } | Stmt::DoWhile { body, .. } | Stmt::Labeled { body, .. } => {
            collect_var_names(body, out)
        }
        Stmt::Switch { cases, .. } => {
            for c in cases {
                c.consequent.iter().for_each(|s| collect_var_names(s, out));
            }
        }
        Stmt::Try { block, handler, finalizer, .. } => {
            block.body.iter().for_each(|s| collect_var_names(s, out));
            if let Some(h) = handler {
                h.body.body.iter().for_each(|s| collect_var_names(s, out));
            }
            if let Some(f) = finalizer {
                f.body.iter().for_each(|s| collect_var_names(s, out));
            }
        }
        _ => {}
    }
}

// Whether a function body (or a parameter default) reads `arguments`, looking through arrows but not nested
// functions, which own theirs.
fn uses_arguments(f: &Function) -> bool {
    fn expr(e: &Expr) -> bool {
        match e {
            Expr::Ident(i) => &*i.name == "arguments",
            Expr::Lit(_) | Expr::This(_) | Expr::Super(_) | Expr::PrivateName(_) | Expr::Unsupported { .. } => false,
            // The heritage and computed keys run in the enclosing function; methods and fields have their own.
            Expr::Class(c) => class(c),
            Expr::Array { elements, .. } => elements.iter().flatten().any(eos),
            Expr::Object { properties, .. } => properties.iter().any(|p| match p {
                ObjectMember::Prop(p) => key(&p.key) || expr(&p.value),
                ObjectMember::Spread { argument, .. } => expr(argument),
            }),
            Expr::Function(f) => f.kind == FunctionKind::Arrow && func(f),
            Expr::Template(t) => t.expressions.iter().any(expr),
            Expr::TaggedTemplate { tag, quasi, .. } => expr(tag) || quasi.expressions.iter().any(expr),
            Expr::Member(m) => member(m),
            Expr::New { callee, arguments, .. } => expr(callee) || arguments.iter().any(eos),
            Expr::Call { callee, arguments, .. } => expr(callee) || arguments.iter().any(eos),
            Expr::Update { argument, .. } | Expr::Await { argument, .. } | Expr::Unary { argument, .. } => {
                expr(argument)
            }
            Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => expr(left) || expr(right),
            Expr::Conditional { test, consequent, alternate, .. } => {
                expr(test) || expr(consequent) || expr(alternate)
            }
            Expr::Yield { argument, .. } => argument.as_ref().map(|a| expr(a)).unwrap_or(false),
            Expr::Assign { left, right, .. } => pat(left) || expr(right),
            Expr::Sequence { expressions, .. } => expressions.iter().any(expr),
            Expr::Chain { expression, .. } => expr(expression),
            Expr::Import { source, options, .. } => expr(source) || options.as_ref().is_some_and(|o| expr(o)),
        }
    }
    fn class(c: &Class) -> bool {
        c.super_class.as_deref().map(expr).unwrap_or(false)
            || c.members.iter().any(|m| match m {
                ClassMember::Method { key: k, .. } | ClassMember::Field { key: k, .. } => key(k),
                ClassMember::StaticBlock { .. } => false,
            })
    }
    fn member(m: &Member) -> bool {
        expr(&m.object)
            || match &m.property {
                MemberProp::Ident(i) => &*i.name == "arguments",
                MemberProp::Private(_) => false,
                MemberProp::Computed(e) => expr(e),
            }
    }
    fn key(k: &PropKey2) -> bool {
        match k {
            crate::ast::PropKey::Ident(i) => &*i.name == "arguments",
            crate::ast::PropKey::Computed(e) => expr(e),
            _ => false,
        }
    }
    type PropKey2 = crate::ast::PropKey;
    fn eos(e: &ExprOrSpread) -> bool {
        match e {
            ExprOrSpread::Expr(e) => expr(e),
            ExprOrSpread::Spread { argument, .. } => expr(argument),
        }
    }
    fn pat(p: &Pat) -> bool {
        match p {
            Pat::Ident(i) => &*i.name == "arguments",
            Pat::Member(m) => member(m),
            Pat::Object { properties, .. } => properties.iter().any(|p| match p {
                ObjectPatMember::Prop(p) => key(&p.key) || pat(&p.value),
                ObjectPatMember::Rest { argument, .. } => pat(argument),
            }),
            Pat::Array { elements, .. } => elements.iter().flatten().any(pat),
            Pat::Rest { argument, .. } => pat(argument),
            Pat::Assign { left, right, .. } => pat(left) || expr(right),
        }
    }
    fn stmt(s: &Stmt) -> bool {
        match s {
            Stmt::Expr { expr: e, .. } => expr(e),
            Stmt::Block(b) => b.body.iter().any(stmt),
            Stmt::Empty(_) | Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Unsupported { .. } => false,
            Stmt::Class(c) => class(c),
            Stmt::Return { argument, .. } => argument.as_ref().map(expr).unwrap_or(false),
            Stmt::Labeled { body, .. } => stmt(body),
            Stmt::If { test, consequent, alternate, .. } => {
                expr(test) || stmt(consequent) || alternate.as_ref().map(|a| stmt(a)).unwrap_or(false)
            }
            Stmt::Switch { discriminant, cases, .. } => {
                expr(discriminant)
                    || cases.iter().any(|c| c.test.as_ref().map(expr).unwrap_or(false) || c.consequent.iter().any(stmt))
            }
            Stmt::Throw { argument, .. } => expr(argument),
            Stmt::Try { block, handler, finalizer, .. } => {
                block.body.iter().any(stmt)
                    || handler
                        .as_ref()
                        .map(|h| h.param.as_ref().map(pat).unwrap_or(false) || h.body.body.iter().any(stmt))
                        .unwrap_or(false)
                    || finalizer.as_ref().map(|f| f.body.iter().any(stmt)).unwrap_or(false)
            }
            Stmt::While { test, body, .. } | Stmt::DoWhile { test, body, .. } => expr(test) || stmt(body),
            Stmt::For { init, test, update, body, .. } => {
                init.as_ref()
                    .map(|i| match i {
                        ForInit::Var(d) => decl(d),
                        ForInit::Expr(e) => expr(e),
                    })
                    .unwrap_or(false)
                    || test.as_ref().map(expr).unwrap_or(false)
                    || update.as_ref().map(expr).unwrap_or(false)
                    || stmt(body)
            }
            Stmt::ForIn { left, right, body, .. } | Stmt::ForOf { left, right, body, .. } => {
                (match left {
                    ForHead::Var(d) => decl(d),
                    ForHead::Pat(p) => pat(p),
                }) || expr(right)
                    || stmt(body)
            }
            Stmt::FunctionDecl(_) | Stmt::Import(_) | Stmt::Export(_) => false,
            Stmt::VarDecl(d) => decl(d),
        }
    }
    fn decl(d: &VarDecl) -> bool {
        d.declarations.iter().any(|x| pat(&x.id) || x.init.as_ref().map(expr).unwrap_or(false))
    }
    fn func(f: &Function) -> bool {
        f.params.iter().any(pat)
            || match &f.body {
                FunctionBody::Block(b) => b.body.iter().any(stmt),
                FunctionBody::Expr(e) => expr(e),
            }
    }
    func(f)
}

/// One activation: the top-level program or a single function call.
pub struct Frame {
    pub rt: Rt,
    /// Nested call depth; resets when an await resumes, since the continuation runs from the job queue.
    pub depth: Cell<usize>,
    /// The call site this frame runs under (Effect's `CallSite` context).
    pub ambient: Site,
    /// The generator whose body this frame runs, where `yield` suspends.
    pub generator: RefCell<Option<Rc<GeneratorHandle>>>,
    pub gen_async: Cell<bool>,
    /// Whether this frame runs the program itself (set by `run`), not a function it calls.
    pub program: Cell<bool>,
    /// Whether this frame runs an arrow function (`super()` is refused there).
    pub arrow: Cell<bool>,
    /// Whether this frame runs a derived class constructor (a `return` of a primitive is refused).
    pub derived: Cell<bool>,
}

/// A derived constructor's `this` before `super()` binds it (V8's text).
const THIS_BEFORE_SUPER: &str =
    "Must call super constructor in derived class before accessing 'this' or returning from derived constructor";

/// The single dispatch for calls made by built-ins (upstream `ctx.call`): a root frame at depth 0.
pub async fn call_value(rt: &Rt, callable: &Value, this: Value, args: Vec<Value>, site: Site) -> JsResult<Value> {
    let frame = Frame::new(rt.clone(), 0, site);
    frame.call(callable.clone(), this, args, None, None).await
}

/// Calls a program getter or setter where a built-in or the object model reads or writes a property (2.4.1, #64908).
/// A getter's or setter's body never suspends (it can't `await`; an async function it calls runs as its own task,
/// and host work it blocks on blocks here), so it runs to completion in one poll, nested in the current job.
pub fn call_sync(f: &Obj, this: Value, args: Vec<Value>) -> JsResult<Value> {
    let rt = super::rt();
    let site = Site { node: None, depth: super::stack::depth() };
    let callable = Value::Object(f.clone());
    let mut call = std::pin::pin!(call_value(&rt, &callable, this, args, site));
    match call.as_mut().poll(&mut std::task::Context::from_waker(futures::task::noop_waker_ref())) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => Err(type_error(
            "A built-in cannot call the getter or setter here; read the property into a variable first.",
        )),
    }
}

/// Await: suspends the innermost async body until `value` settles; a stall while it waits is reported at `node`.
pub async fn await_value(rt: &Rt, value: Value, node: Option<Loc>) -> JsResult<Value> {
    super::runner::await_value(rt, value, node).await
}

/// A native promise, or an object with a callable `then`.
fn is_thenable(value: &Value) -> bool {
    match value {
        Value::Object(o) => o.is_promise() || object::get(o, &PropKey::str("then")).map(|t| t.js_typeof() == "function").unwrap_or(false),
        _ => false,
    }
}

impl Frame {
    pub fn new(rt: Rt, depth: usize, ambient: Site) -> Frame {
        Frame {
            rt,
            depth: Cell::new(depth),
            ambient,
            generator: RefCell::new(None),
            gen_async: Cell::new(false),
            program: Cell::new(false),
            arrow: Cell::new(false),
            derived: Cell::new(false),
        }
    }

    fn site(&self, node: Option<Loc>) -> Site {
        Site { node, depth: self.depth.get() }
    }

    // ---- scopes ----

    fn reserve(&self, env: &Env, name: &Rc<str>, mutable: bool, node: Loc) -> JsResult<()> {
        if env.has_own(name) {
            return Err(type_error_at(format!("Identifier '{name}' has already been declared."), node));
        }
        env.set_binding(name.clone(), Binding { mutable, value: Value::Undefined, initialized: false, cell: None });
        Ok(())
    }

    fn initialize(&self, env: &Env, name: &Rc<str>, value: Value, node: Loc) -> JsResult<()> {
        let mut vars = env.vars.borrow_mut();
        if let Some(cell) = vars.get(name).and_then(|b| b.cell.clone()) {
            drop(vars);
            return crate::session::initialize(&self.rt, name, &cell, value, node);
        }
        match vars.get_mut(name) {
            Some(b) if !b.initialized => {
                b.value = value;
                b.initialized = true;
                Ok(())
            }
            _ => Err(type_error_at(format!("Identifier '{name}' has not been reserved for initialization."), node)),
        }
    }

    fn declare(&self, env: &Env, name: &Rc<str>, value: Value, mutable: bool, node: Loc) -> JsResult<()> {
        if env.has_own(name) {
            return Err(type_error_at(format!("Identifier '{name}' has already been declared."), node));
        }
        env.set_binding(name.clone(), Binding { mutable, value, initialized: true, cell: None });
        Ok(())
    }

    fn lookup(&self, env: &Env, name: &str, node: Loc) -> JsResult<Value> {
        let Some(scope) = env.lookup(name) else {
            if self.rt.session.is_some() {
                if let Some(value) = crate::session::late_read(&self.rt, name, node)? {
                    return Ok(value);
                }
                // A name nothing declares: an own property of the session's global object (2.6.4).
                if let Some(value) = crate::session::global_read(&self.rt, name, node)? {
                    return Ok(value);
                }
            }
            return Err(reference_error_at(format!("Unknown identifier '{name}'."), node));
        };
        let vars = scope.vars.borrow();
        let b = vars.get(name).unwrap();
        if let Some(cell) = b.cell.clone() {
            drop(vars);
            return crate::session::read(&self.rt, name, &cell, node);
        }
        if !b.initialized {
            if name == "this" {
                return Err(reference_error_at(THIS_BEFORE_SUPER, node));
            }
            return Err(reference_error_at(format!("Cannot access '{name}' before initialization."), node));
        }
        Ok(b.value.clone())
    }

    fn assign_var(&self, env: &Env, name: &str, value: Value, node: Loc) -> JsResult<Value> {
        let Some(scope) = env.lookup(name) else {
            // Only an own data property of the session's global object takes it; nothing creates one (2.6.4).
            if self.rt.session.is_some()
                && let Some(target) = crate::session::global_write_target(&self.rt, name, node)?
            {
                self.assign_to_reference(&target, &PropKey::str(name), value.clone(), node)?;
                return Ok(value);
            }
            return Err(reference_error_at(format!("Unknown identifier '{name}'."), node));
        };
        let mut vars = scope.vars.borrow_mut();
        let b = vars.get_mut(name).unwrap();
        if let Some(cell) = b.cell.clone() {
            let mutable = b.mutable;
            drop(vars);
            return crate::session::write(&self.rt, name, &cell, mutable, value, node);
        }
        if !b.initialized {
            return Err(reference_error_at(format!("Cannot access '{name}' before initialization."), node));
        }
        if !b.mutable {
            return Err(type_error_at(format!("Cannot assign to constant '{name}'."), node));
        }
        b.value = value.clone();
        Ok(value)
    }

    fn hoist_functions(&self, env: &Env, statements: &[Stmt]) {
        for s in statements {
            if let Stmt::FunctionDecl(f) = s {
                let name = f.id.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| Rc::from(""));
                let value = self.create_function(env, f, None);
                let cell = env.vars.borrow().get(&name).and_then(|b| b.cell.clone());
                match cell {
                    Some(cell) => crate::session::set_function(&self.rt, &cell, value),
                    None => env.set_binding(name, Binding { mutable: true, value, initialized: true, cell: None }),
                }
            }
        }
    }

    fn hoist_vars(&self, env: &Env, statements: &[Stmt], parameters: Option<&Env>) {
        let key = statements.as_ptr() as usize;
        let cached = self.rt.var_names.borrow().get(&key).cloned();
        let names = match cached {
            Some(n) => n,
            None => {
                let mut out = Vec::new();
                for s in statements {
                    collect_var_names(s, &mut out);
                }
                let names = Rc::new(out);
                self.rt.var_names.borrow_mut().insert(key, names.clone());
                names
            }
        };
        for name in names.iter() {
            if env.has_own(name) {
                continue;
            }
            let value = parameters
                .and_then(|p| p.vars.borrow().get(name).map(|b| b.value.clone()))
                .unwrap_or(Value::Undefined);
            env.set_binding(name.clone(), Binding { mutable: true, value, initialized: true, cell: None });
        }
    }

    fn predeclare_lexical(&self, env: &Env, statements: &[Stmt]) -> JsResult<()> {
        for s in statements {
            if let Stmt::Class(c) = s
                && let Some(id) = &c.id
            {
                self.reserve(env, &id.name, true, c.loc)?;
                continue;
            }
            let Stmt::VarDecl(d) = s else { continue };
            if d.kind == VarKind::Var {
                continue;
            }
            for decl in &d.declarations {
                for name in pattern_names(&decl.id) {
                    self.reserve(env, &name, d.kind != VarKind::Const, decl.loc)?;
                }
            }
        }
        Ok(())
    }

    fn predeclare_pattern(&self, env: &Env, pattern: &Pat, mutable: bool, node: Loc) -> JsResult<()> {
        for name in pattern_names(pattern) {
            self.reserve(env, &name, mutable, node)?;
        }
        Ok(())
    }

    // ---- program ----

    pub async fn run(&self, global: &Env, program: &Program) -> JsResult<Value> {
        self.program.set(true);
        let _frame = super::stack::enter(None);
        self.run_body(global, program).await.map_err(super::stack::seen_thrown)
    }

    /// Runs a session cell in its prepared top-level scope (`codemode_repl`): its declarations are already linked to
    /// their session cells, so only function declarations are hoisted (into theirs).
    pub async fn run_cell(&self, env: &Env, program: &Program) -> JsResult<Value> {
        self.program.set(true);
        let _frame = super::stack::enter(None);
        self.run_statements(env, program, true).await.map_err(super::stack::seen_thrown)
    }

    async fn run_body(&self, global: &Env, program: &Program) -> JsResult<Value> {
        // Keep top-level declarations separate so they can shadow builtins.
        let env = new_env(Some(global));
        self.run_statements(&env, program, false).await
    }

    async fn run_statements(&self, env: &Env, program: &Program, cell: bool) -> JsResult<Value> {
        let env = env.clone();
        // Imports load before any code runs, as in a module.
        for statement in &program.body {
            if let Stmt::Import(node) = statement {
                self.bind_import(&env, node)?;
            }
        }
        if !cell {
            self.predeclare_lexical(&env, &program.body)?;
        }
        self.hoist_functions(&env, &program.body);
        if !cell {
            self.hoist_vars(&env, &program.body, None);
        }
        let mut value = Value::Undefined;
        let count = program.body.len();
        for (index, statement) in program.body.iter().enumerate() {
            if let Stmt::Import(_) = statement {
                continue;
            }
            if index == count - 1
                && let Stmt::Expr { expr, .. } = statement
            {
                value = self.eval(&env, expr).await?;
                break;
            }
            match self.exec(&env, statement).await? {
                Completion::Return(v) => {
                    value = v;
                    break;
                }
                Completion::Break(_) => {
                    return Err(type_error_at("Unexpected 'break' outside of a loop.", statement.loc()));
                }
                Completion::Continue(_) => {
                    return Err(type_error_at("Unexpected 'continue' outside of a loop.", statement.loc()));
                }
                Completion::Normal => {}
            }
        }
        // The implicit async body adopts returned promises before copy-out.
        if is_thenable(&value) { self.await_value(value, None).await } else { Ok(value) }
    }

    fn bind_import(&self, env: &Env, node: &ImportDecl) -> JsResult<()> {
        let specifier = lit_string(&node.source);
        if node.specifiers.is_empty() {
            super::modules::module(&self.rt, &specifier, Some(node.loc))?;
        }
        for binding in &node.specifiers {
            let value = self.imported(binding, &specifier)?;
            let local = binding.local();
            self.declare(env, &local.name, value, false, binding.loc())?;
        }
        Ok(())
    }

    // A default import binds the module itself and a named import one of its properties, as Node imports CommonJS.
    fn imported(&self, binding: &ImportSpec, specifier: &str) -> JsResult<Value> {
        let site = Some(binding.loc());
        let (imported, loc) = match binding {
            ImportSpec::Default { loc, .. } => return super::modules::module(&self.rt, specifier, Some(*loc)),
            ImportSpec::Namespace { .. } => {
                return Ok(Value::Object(super::modules::namespace(&self.rt, specifier, site)?));
            }
            ImportSpec::Named { imported, loc, .. } => (imported, *loc),
        };
        let namespace = super::modules::namespace(&self.rt, specifier, site)?;
        let name = imported.name();
        let key = PropKey::from(name.as_str());
        if !crate::object::has_own(&namespace, &key) {
            return Err(locate(
                syntax_error(format!("\"{specifier}\" has no export named \"{name}\".")),
                Some(loc),
            ));
        }
        crate::object::get_own(&namespace, &key)
    }

    // A module that fails to load rejects the promise, as a failed dynamic import does.
    async fn import_expr(&self, env: &Env, source: &Expr, options: &Option<Box<Expr>>, loc: Loc) -> JsResult<Value> {
        let value = self.eval(env, source).await?;
        let specifier = coerce_to_string(&value).to_rust();
        if let Some(options) = options {
            self.eval(env, options).await?;
        }
        let promise = super::promises::capability(&self.rt, Some(loc))?;
        match super::modules::namespace(&self.rt, &specifier, Some(loc)) {
            Ok(namespace) => promise.resolve(&self.rt, Value::Object(namespace)),
            Err(error @ Thrown::Pending(_)) => promise.reject(&self.rt, error),
            Err(other) => return Err(other),
        }
        Ok(Value::Object(promise.promise.clone()))
    }

    // ---- awaiting ----

    /// The continuation runs from the job queue, so the stack below it is gone when it resumes.
    pub async fn await_value(&self, value: Value, node: Option<Loc>) -> JsResult<Value> {
        self.await_expression(value, node, None).await
    }

    /// `await` of the operand at `argument`: a rejection is rethrown here, at `node` (see `stack::seen_awaited`).
    pub async fn await_expression(&self, value: Value, node: Option<Loc>, argument: Option<Loc>) -> JsResult<Value> {
        if let Some(node) = node {
            super::stack::mark(node);
        }
        let result = super::runner::await_expression(&self.rt, value, node, argument).await;
        self.depth.set(0);
        match (result, node) {
            (Err(e), Some(node)) => Err(super::stack::seen_awaited(e, node)),
            (result, _) => result,
        }
    }

    // ---- statements ----

    pub fn exec<'a>(&'a self, env: &'a Env, node: &'a Stmt) -> LocalBoxFuture<'a, JsResult<Completion>> {
        // Each arm is boxed on its own so a statement only allocates the state its kind needs.
        if let Err(e) = self.rt.interrupt.check() {
            return Box::pin(std::future::ready(Err(e)));
        }
        let ready = |r: JsResult<Completion>| -> LocalBoxFuture<'a, JsResult<Completion>> { Box::pin(std::future::ready(r)) };
        match node {
            Stmt::Expr { expr, .. } => Box::pin(async move {
                self.eval(env, expr).await?;
                Ok(Completion::Normal)
            }),
            Stmt::VarDecl(d) => Box::pin(async move {
                self.var_decl(env, d).await?;
                Ok(Completion::Normal)
            }),
            Stmt::Class(c) => Box::pin(async move {
                        let ctor = self.class_def(env, c, None).await?;
                        if let Some(id) = &c.id {
                            self.initialize(env, &id.name, ctor, c.loc)?;
                        }
                        Ok(Completion::Normal)
                    }),
            Stmt::Return { argument, loc } => match argument {
                None => ready(Ok(Completion::Return(Value::Undefined))),
                Some(a) => Box::pin(async move {
                    let value = self.eval(env, a).await?;
                    if self.derived.get() && !matches!(value, Value::Object(_) | Value::Undefined) {
                        return Err(raised_by_caller(type_error_at(
                            "Derived constructors may only return object or undefined",
                            *loc,
                        )));
                    }
                    // An async generator awaits what it returns, as it awaits what it yields.
                    if self.gen_async.get() && self.generator.borrow().is_some() {
                        return Ok(Completion::Return(self.await_value(value, Some(*loc)).await?));
                    }
                    Ok(Completion::Return(value))
                }),
            },
            Stmt::Block(b) => Box::pin(self.block(env, b)),
            Stmt::If { test, consequent, alternate, .. } => Box::pin(async move {
                if self.eval(env, test).await?.truthy() {
                    self.exec(env, consequent).await
                } else if let Some(a) = alternate {
                    self.exec(env, a).await
                } else {
                    Ok(Completion::Normal)
                }
            }),
            Stmt::Switch { discriminant, cases, .. } => Box::pin(self.switch(env, discriminant, cases)),
            Stmt::Labeled { .. } => Box::pin(self.labeled(env, node)),
            Stmt::While { .. } | Stmt::DoWhile { .. } | Stmt::For { .. } | Stmt::ForOf { .. } | Stmt::ForIn { .. } => {
                self.looping(env, node, None)
            }
            Stmt::Break { label, .. } => ready(Ok(Completion::Break(label.as_ref().map(|l| l.name.clone())))),
            Stmt::Continue { label, .. } => ready(Ok(Completion::Continue(label.as_ref().map(|l| l.name.clone())))),
            Stmt::Throw { argument, loc } => Box::pin(async move {
                let value = self.eval(env, argument).await?;
                Err(Thrown::value_at(value, Some(*loc)))
            }),
            Stmt::Try { block, handler, finalizer, loc } => Box::pin(self.try_stmt(env, block, handler, finalizer, *loc)),
            Stmt::Empty(_) | Stmt::FunctionDecl(_) => ready(Ok(Completion::Normal)),
            // Upstream 2.3.0's VM compiles an import nested in the program's own blocks (outside any function) to
            // nothing: it binds and loads nothing. Inside a function it is still an error.
            Stmt::Import(_) if self.program.get() => ready(Ok(Completion::Normal)),
            Stmt::Import(i) => ready(Err(locate(
                syntax_error("An import declaration may only appear at the top level of the program."),
                Some(i.loc),
            ))),
            Stmt::Export(e) => ready(Err(unsupported_syntax(e.type_name(), e.loc()))),
            Stmt::Unsupported { kind, loc } => ready(Err(unsupported_syntax(kind, *loc))),
        }
    }

    async fn block(&self, env: &Env, node: &Block) -> JsResult<Completion> {
        let env = new_env(Some(env));
        self.predeclare_lexical(&env, &node.body)?;
        self.hoist_functions(&env, &node.body);
        for s in &node.body {
            let result = self.exec(&env, s).await?;
            if !matches!(result, Completion::Normal) {
                return Ok(result);
            }
        }
        Ok(Completion::Normal)
    }

    async fn switch(&self, env: &Env, discriminant: &Expr, cases: &[SwitchCase]) -> JsResult<Completion> {
        let value = self.eval(env, discriminant).await?;
        let env = new_env(Some(env));
        let statements: Vec<&Stmt> = cases.iter().flat_map(|c| c.consequent.iter()).collect();
        // Predeclare/hoist over the flattened case bodies.
        for s in &statements {
            self.predeclare_lexical(&env, std::slice::from_ref(*s))?;
        }
        for s in &statements {
            self.hoist_functions(&env, std::slice::from_ref(*s));
        }
        let mut default_index = None;
        let mut selected = None;
        for (index, case) in cases.iter().enumerate() {
            let Some(test) = &case.test else {
                default_index = Some(index);
                continue;
            };
            if self.eval(&env, test).await?.strict_equals(&value) {
                selected = Some(index);
                break;
            }
        }
        let Some(start) = selected.or(default_index) else { return Ok(Completion::Normal) };
        for case in &cases[start..] {
            for s in &case.consequent {
                match self.exec(&env, s).await? {
                    Completion::Break(None) => return Ok(Completion::Normal),
                    Completion::Normal => {}
                    other => return Ok(other),
                }
            }
        }
        Ok(Completion::Normal)
    }

    async fn labeled(&self, env: &Env, node: &Stmt) -> JsResult<Completion> {
        let mut labels: Vec<Rc<str>> = Vec::new();
        let mut body = node;
        while let Stmt::Labeled { label, body: inner, .. } = body {
            labels.push(label.name.clone());
            body = inner;
        }
        let labels = Some(Rc::new(labels));
        let result = match body {
            Stmt::While { .. } | Stmt::DoWhile { .. } | Stmt::For { .. } | Stmt::ForOf { .. } | Stmt::ForIn { .. } => {
                self.looping(env, body, labels.clone()).await?
            }
            other => self.exec(env, other).await?,
        };
        Ok(match result {
            Completion::Break(Some(ref l)) if has_label(&labels, l) => Completion::Normal,
            other => other,
        })
    }

    fn looping<'a>(&'a self, env: &'a Env, node: &'a Stmt, labels: Labels) -> LocalBoxFuture<'a, JsResult<Completion>> {
        match node {
            Stmt::While { test, body, .. } => Box::pin(async move {
                while self.eval(env, test).await?.truthy() {
                    self.rt.interrupt.check()?;
                    if let Some(exit) = loop_exit(self.exec(env, body).await?, &labels) {
                        return Ok(exit);
                    }
                }
                Ok(Completion::Normal)
            }),
            Stmt::DoWhile { body, test, .. } => Box::pin(async move {
                loop {
                    self.rt.interrupt.check()?;
                    if let Some(exit) = loop_exit(self.exec(env, body).await?, &labels) {
                        return Ok(exit);
                    }
                    if !self.eval(env, test).await?.truthy() {
                        break;
                    }
                }
                Ok(Completion::Normal)
            }),
            Stmt::For { init, test, update, body, .. } => Box::pin(self.for_stmt(env, init, test, update, body, labels)),
            Stmt::ForOf { left, right, body, is_await, loc } => {
                Box::pin(self.for_of(env, left, right, body, *is_await, *loc, labels))
            }
            Stmt::ForIn { left, right, body, loc } => Box::pin(self.for_in(env, left, right, body, *loc, labels)),
            _ => unreachable!(),
        }
    }

    async fn for_stmt(
        &self,
        env: &Env,
        init: &Option<ForInit>,
        test: &Option<Expr>,
        update: &Option<Expr>,
        body: &Stmt,
        labels: Labels,
    ) -> JsResult<Completion> {
        let parent = env;
        let mut env = new_env(Some(parent));
        let lexical = matches!(init, Some(ForInit::Var(d)) if d.kind != VarKind::Var);
        if let Some(ForInit::Var(d)) = init
            && lexical
        {
            for decl in &d.declarations {
                for name in pattern_names(&decl.id) {
                    self.reserve(&env, &name, d.kind != VarKind::Const, decl.loc)?;
                }
            }
        }
        match init {
            Some(ForInit::Var(d)) => self.var_decl(&env, d).await?,
            Some(ForInit::Expr(e)) => {
                self.eval(&env, e).await?;
            }
            None => {}
        }
        let per_iteration: Vec<Rc<str>> = if lexical { env.vars.borrow().keys().cloned().collect() } else { Vec::new() };
        let next_iteration = |current: &Env| -> Env {
            if per_iteration.is_empty() {
                return current.clone();
            }
            let fresh = new_env(Some(parent));
            {
                let vars = current.vars.borrow();
                let mut out = fresh.vars.borrow_mut();
                for name in &per_iteration {
                    if let Some(b) = vars.get(name) {
                        out.insert(name.clone(), b.clone());
                    }
                }
            }
            fresh
        };
        env = next_iteration(&env);
        loop {
            self.rt.interrupt.check()?;
            if let Some(t) = test
                && !self.eval(&env, t).await?.truthy()
            {
                break;
            }
            if let Some(exit) = loop_exit(self.exec(&env, body).await?, &labels) {
                return Ok(exit);
            }
            env = next_iteration(&env);
            if let Some(u) = update {
                self.eval(&env, u).await?;
            }
        }
        Ok(Completion::Normal)
    }

    fn loop_declaration<'a>(
        &self,
        left: &'a ForHead,
        statement: &str,
    ) -> JsResult<Option<(&'a Pat, bool, bool, Loc)>> {
        let ForHead::Var(d) = left else { return Ok(None) };
        if d.declarations.len() != 1 {
            return Err(type_error_at(format!("{statement} supports one declared binding."), d.loc));
        }
        Ok(Some((&d.declarations[0].id, d.kind != VarKind::Const, d.kind != VarKind::Var, d.loc)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn for_of(
        &self,
        env: &Env,
        left: &ForHead,
        right: &Expr,
        body: &Stmt,
        awaiting: bool,
        node: Loc,
        labels: Labels,
    ) -> JsResult<Completion> {
        let declared = self.loop_declaration(left, "for...of")?;
        let outer = if declared.map(|d| d.2).unwrap_or(false) { new_env(Some(env)) } else { env.clone() };
        if let Some((pattern, mutable, true, loc)) = declared {
            self.predeclare_pattern(&outer, pattern, mutable, loc)?;
        }
        let right_value = self.eval(&outer, right).await?;
        let builtin = builtin_cursor(&self.rt, &right_value);
        let custom = if builtin.is_none() {
            iteration::custom_iterator(&self.rt, &right_value, Some(node), awaiting, self.site(Some(node))).await?
        } else {
            None
        };
        if custom.is_none() && builtin.is_none() {
            return Err(invalid_data_at(
                format!(
                    "{} requires an iterable value, received {}.",
                    if awaiting { "for await...of" } else { "for...of" },
                    super::describe_value(&right_value)
                ),
                node,
            ));
        }
        // `for await` over a synchronous iterator drives it through CreateAsyncFromSyncIterator, as JS does.
        let iterator = if awaiting && !custom.as_ref().is_some_and(|c| c.asynchronous) {
            Some(iteration::async_from_sync(&self.rt, builtin.clone(), custom.clone(), Some(node)))
        } else {
            custom
        };
        let cursor = if iterator.is_none() { builtin } else { None };
        let assignment = match left {
            ForHead::Pat(p) => {
                if matches!(p, Pat::Rest { .. } | Pat::Assign { .. }) {
                    return Err(type_error_at("Unsupported for...of binding.", p.loc()));
                }
                Some(p)
            }
            ForHead::Var(_) => None,
        };
        let left_loc = match left {
            ForHead::Var(d) => d.loc,
            ForHead::Pat(p) => p.loc(),
        };
        let close = || async {
            match (&iterator, &cursor) {
                (Some(it), _) => iteration::close_iterator(&self.rt, it, Some(node), self.site(Some(node))).await,
                (None, Some(c)) => c.close().await,
                _ => Ok(()),
            }
        };
        loop {
            // A generator that throws shows the loop as its caller's line.
            super::stack::mark(node);
            let step = match (&iterator, &cursor) {
                (Some(it), _) => iteration::next_iterator_result(&self.rt, it, Some(node), self.site(Some(node))).await?,
                (None, Some(c)) => c.next().await?,
                _ => unreachable!(),
            };
            if step.done {
                return Ok(Completion::Normal);
            }
            self.rt.interrupt.check()?;
            let result: JsResult<Completion> = async {
                let body_env;
                if let Some((pattern, mutable, lexical, _)) = declared {
                    if lexical {
                        body_env = new_env(Some(&outer));
                        self.predeclare_pattern(&body_env, pattern, mutable, left_loc)?;
                        self.declare_pattern(&body_env, pattern, step.value.clone(), mutable, left_loc, true).await?;
                    } else {
                        body_env = outer.clone();
                        self.assign_pattern(&body_env, pattern, step.value.clone(), left_loc).await?;
                    }
                } else {
                    body_env = outer.clone();
                    if let Some(p) = assignment {
                        self.assign_pattern(&body_env, p, step.value.clone(), left_loc).await?;
                    }
                }
                self.exec(&body_env, body).await
            }
            .await;
            match result {
                Err(Thrown::Interrupt) => return Err(Thrown::Interrupt),
                Err(e) => {
                    let closed = close().await;
                    if let (Err(ce), Thrown::GeneratorReturn(_)) = (&closed, &e) {
                        return Err(ce.clone());
                    }
                    return Err(self.rethrown(e, node));
                }
                Ok(c) => {
                    if let Some(exit) = loop_exit(c, &labels) {
                        close().await?;
                        return Ok(exit);
                    }
                }
            }
        }
    }

    // for...in over null/undefined iterates nothing, like JS. After the own keys come each prototype's enumerable
    // string keys, skipping any key a nearer level has, even as a non-enumerable property.
    fn enumerable_keys(&self, value: &Value, node: Loc) -> JsResult<Vec<JsStr>> {
        match value {
            Value::Tool(t) => Ok(self.rt.tools.keys(t.path())?.into_iter().map(JsStr::from).collect()),
            Value::Undefined | Value::Null => Ok(Vec::new()),
            _ => {
                let source = crate::stdlib::object::enumerable_source(&self.rt, "for...in", value, Some(node))?;
                let mut chain = vec![source.clone()];
                // A string's characters stand in an array, but its prototype is String.prototype.
                let mut proto = self.rt.builtins.primitive_prototype(value).cloned().or_else(|| source.proto());
                while let Some(p) = proto {
                    proto = p.proto();
                    chain.push(p);
                }
                let mut out = Vec::new();
                for (depth, target) in chain.iter().enumerate() {
                    for key in object::keys(target) {
                        let prop = PropKey::Str(key.clone());
                        if !chain[..depth].iter().any(|level| object::has_own(level, &prop)) {
                            out.push(key);
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    async fn for_in(
        &self,
        env: &Env,
        left: &ForHead,
        right: &Expr,
        body: &Stmt,
        _node: Loc,
        labels: Labels,
    ) -> JsResult<Completion> {
        let declared = self.loop_declaration(left, "for...in")?;
        let outer = if declared.map(|d| d.2).unwrap_or(false) { new_env(Some(env)) } else { env.clone() };
        if let Some((pattern, mutable, true, loc)) = declared {
            self.predeclare_pattern(&outer, pattern, mutable, loc)?;
        }
        let right_value = self.eval(&outer, right).await?;
        let keys = self.enumerable_keys(&right_value, right.loc())?;
        let assignment = match left {
            ForHead::Pat(p) => {
                if matches!(p, Pat::Rest { .. } | Pat::Assign { .. }) {
                    return Err(type_error_at("Unsupported for...in binding.", p.loc()));
                }
                Some(p)
            }
            ForHead::Var(_) => None,
        };
        let left_loc = match left {
            ForHead::Var(d) => d.loc,
            ForHead::Pat(p) => p.loc(),
        };
        for key in keys {
            self.rt.interrupt.check()?;
            let value = Value::String(key);
            let body_env;
            if let Some((pattern, mutable, lexical, _)) = declared {
                if lexical {
                    body_env = new_env(Some(&outer));
                    self.predeclare_pattern(&body_env, pattern, mutable, left_loc)?;
                    self.declare_pattern(&body_env, pattern, value, mutable, left_loc, true).await?;
                } else {
                    body_env = outer.clone();
                    self.assign_pattern(&body_env, pattern, value, left_loc).await?;
                }
            } else {
                body_env = outer.clone();
                if let Some(p) = assignment {
                    self.assign_pattern(&body_env, p, value, left_loc).await?;
                }
            }
            let result = self.exec(&body_env, body).await?;
            if let Some(exit) = loop_exit(result, &labels) {
                return Ok(exit);
            }
        }
        Ok(Completion::Normal)
    }

    /// A failure a `finally` (or a `for...of` loop's iterator-closing handler) catches and rethrows from `node`, the
    /// statement, as psychoscript's VM does: a thrown value starts over there, without the stack it had (`Uncaught 1`
    /// at the `try`), and a host failure becomes the program Error it materialized into (its kind ExecutionFailure).
    fn rethrown(&self, e: Thrown, node: Loc) -> Thrown {
        match e {
            Thrown::Value(_) => {
                // An Error a host function threw gets its stack where it was raised first.
                let e = super::stack::seen_thrown(e);
                let Thrown::Value(t) = e else { return e };
                Thrown::value_at(t.value.clone(), Some(node))
            }
            Thrown::ToolRuntime(_) => {
                let site = super::stack::current_site();
                let e = super::stack::seen_thrown(e);
                Thrown::value_at(materialize_at(&self.rt, &e, site), site)
            }
            other => other,
        }
    }

    async fn try_stmt(
        &self,
        env: &Env,
        block: &Block,
        handler: &Option<CatchClause>,
        finalizer: &Option<Block>,
        node: Loc,
    ) -> JsResult<Completion> {
        let attempted = match self.block(env, block).await {
            Ok(c) => Ok(c),
            Err(e @ (Thrown::Interrupt | Thrown::GeneratorReturn(_))) => Err(e),
            Err(e) => match handler {
                None => Err(e),
                Some(h) => {
                    let site = super::stack::current_site();
                    let e = super::stack::seen_thrown(e);
                    let caught = materialize_at(&self.rt, &e, site);
                    let catch_env = new_env(Some(env));
                    let result: JsResult<Completion> = async {
                        if let Some(p) = &h.param {
                            self.declare_pattern(&catch_env, p, caught, true, h.loc, false).await?;
                        }
                        self.block(&catch_env, &h.body).await
                    }
                    .await;
                    result
                }
            },
        };
        let Some(f) = finalizer else { return attempted };
        let abrupt = |c: &Completion| !matches!(c, Completion::Normal);
        match attempted {
            Err(Thrown::Interrupt) => Err(Thrown::Interrupt),
            Err(e) => {
                let e = self.rethrown(e, node);
                let fin = self.block(env, f).await?;
                if abrupt(&fin) { Ok(fin) } else { Err(e) }
            }
            Ok(result) => {
                let fin = self.block(env, f).await?;
                if abrupt(&fin) { Ok(fin) } else { Ok(result) }
            }
        }
    }

    async fn var_decl(&self, env: &Env, node: &VarDecl) -> JsResult<()> {
        for decl in &node.declarations {
            let id = &decl.id;
            if node.kind == VarKind::Var {
                if let Some(init) = &decl.init {
                    let value = match id {
                        Pat::Ident(i) => self.eval_named(env, init, &i.name).await?,
                        _ => self.eval(env, init).await?,
                    };
                    self.assign_pattern(env, id, value, decl.loc).await?;
                }
                continue;
            }
            let value = match &decl.init {
                Some(init) => match id {
                    Pat::Ident(i) => self.eval_named(env, init, &i.name).await?,
                    _ => self.eval(env, init).await?,
                },
                None => Value::Undefined,
            };
            self.declare_pattern(env, id, value, node.kind != VarKind::Const, decl.loc, true).await?;
        }
        Ok(())
    }

    // ---- patterns ----

    fn declare_pattern<'a>(
        &'a self,
        env: &'a Env,
        pattern: &'a Pat,
        value: Value,
        mutable: bool,
        node: Loc,
        initialize: bool,
    ) -> LocalBoxFuture<'a, JsResult<()>> {
        Box::pin(async move {
            match pattern {
                Pat::Ident(i) => {
                    if initialize {
                        self.initialize(env, &i.name, value, node)
                    } else {
                        self.declare(env, &i.name, value, mutable, node)
                    }
                }
                Pat::Assign { left, right, .. } => {
                    let resolved =
                        if value.is_undefined() { self.eval_default(env, left, right).await? } else { value };
                    self.declare_pattern(env, left, resolved, mutable, node, initialize).await
                }
                Pat::Object { properties, loc } => {
                    if value.is_nullish() {
                        return Err(type_error_at(
                            format!("Cannot destructure {} as it is {}.", super::describe_value(&value), coerce_to_string(&value)),
                            *loc,
                        ));
                    }
                    let mut consumed: Vec<PropKey> = Vec::new();
                    for property in properties {
                        match property {
                            ObjectPatMember::Rest { argument, loc: ploc } => {
                                let rest = Obj::ordinary(&self.rt.builtins.object);
                                let source = crate::stdlib::object::enumerable_source(
                                    &self.rt,
                                    "Object destructuring",
                                    &value,
                                    Some(*loc),
                                )?;
                                object::assign(&rest, &source, Some(&consumed))?;
                                self.declare_pattern(env, argument, Value::Object(rest), mutable, *ploc, initialize)
                                    .await?;
                            }
                            ObjectPatMember::Prop(p) => {
                                let key = self.destructuring_key(env, &p.key).await?;
                                consumed.push(key.clone());
                                let item = self.destructured_property(&value, &key, p.loc)?;
                                self.declare_pattern(env, &p.value, item, mutable, p.loc, initialize).await?;
                            }
                        }
                    }
                    Ok(())
                }
                Pat::Array { .. } => {
                    self.destructure_array(env, pattern, value, BindMode::Declare { mutable, initialize }).await
                }
                other => Err(type_error_at(format!("Unsupported binding pattern '{}'.", other.type_name()), other.loc())),
            }
        })
    }

    fn assign_pattern<'a>(
        &'a self,
        env: &'a Env,
        pattern: &'a Pat,
        value: Value,
        node: Loc,
    ) -> LocalBoxFuture<'a, JsResult<()>> {
        Box::pin(async move {
            match pattern {
                Pat::Ident(i) => {
                    self.assign_var(env, &i.name, value, i.loc)?;
                    Ok(())
                }
                Pat::Member(m) => {
                    if let Expr::Super(loc) = &*m.object {
                        return Err(unsupported_message("Destructuring into super.x is not supported.".into(), *loc));
                    }
                    self.modify_member(env, m, false, move |_| Box::pin(async move { Ok((true, value.clone(), value)) }))
                        .await?;
                    Ok(())
                }
                Pat::Assign { left, right, .. } => {
                    let resolved =
                        if value.is_undefined() { self.eval_default(env, left, right).await? } else { value };
                    self.assign_pattern(env, left, resolved, node).await
                }
                Pat::Object { properties, loc } => {
                    if value.is_nullish() {
                        return Err(type_error_at(
                            format!("Cannot destructure {} as it is {}.", super::describe_value(&value), coerce_to_string(&value)),
                            *loc,
                        ));
                    }
                    let mut consumed: Vec<PropKey> = Vec::new();
                    for property in properties {
                        match property {
                            ObjectPatMember::Rest { argument, loc: ploc } => {
                                let rest = Obj::ordinary(&self.rt.builtins.object);
                                let source = crate::stdlib::object::enumerable_source(
                                    &self.rt,
                                    "Object destructuring",
                                    &value,
                                    Some(*loc),
                                )?;
                                object::assign(&rest, &source, Some(&consumed))?;
                                self.assign_pattern(env, argument, Value::Object(rest), *ploc).await?;
                            }
                            ObjectPatMember::Prop(p) => {
                                let key = self.destructuring_key(env, &p.key).await?;
                                consumed.push(key.clone());
                                let item = self.destructured_property(&value, &key, p.loc)?;
                                self.assign_pattern(env, &p.value, item, p.loc).await?;
                            }
                        }
                    }
                    Ok(())
                }
                Pat::Array { .. } => self.destructure_array(env, pattern, value, BindMode::Assign).await,
                Pat::Rest { .. } => Err(type_error_at(
                    format!("Unsupported assignment pattern '{}'.", pattern.type_name()),
                    node,
                )),
            }
        })
    }

    async fn eval_default(&self, env: &Env, left: &Pat, right: &Expr) -> JsResult<Value> {
        match left {
            Pat::Ident(i) => self.eval_named(env, right, &i.name).await,
            _ => self.eval(env, right).await,
        }
    }

    fn consume<'a>(&'a self, env: &'a Env, mode: BindMode, target: &'a Pat, item: Value, ctx: Loc) -> LocalBoxFuture<'a, JsResult<()>> {
        match mode {
            BindMode::Declare { mutable, initialize } => self.declare_pattern(env, target, item, mutable, ctx, initialize),
            BindMode::Assign => self.assign_pattern(env, target, item, ctx),
        }
    }

    async fn destructure_array(&self, env: &Env, pattern: &Pat, value: Value, mode: BindMode) -> JsResult<()> {
        let Pat::Array { elements, loc } = pattern else { unreachable!() };
        let cursor = iteration::iterate(&self.rt, &value, Some(*loc), self.site(Some(*loc))).await?;
        let Some(cursor) = cursor else {
            return Err(type_error_at("Array destructuring requires a supported iterable value.", *loc));
        };
        let mut done = false;
        for element in elements {
            if done {
                let Some(element) = element else { continue };
                match element {
                    Pat::Rest { argument, loc: rloc } => {
                        let empty = Value::Object(Obj::array(&self.rt.builtins.array, Vec::new()));
                        self.consume(env, mode, argument, empty, *rloc).await?;
                        return Ok(());
                    }
                    other => {
                        self.consume(env, mode, other, Value::Undefined, other.loc()).await?;
                        continue;
                    }
                }
            }
            // A generator that throws shows the element it was stepped for as its caller's line.
            super::stack::mark(element.as_ref().map_or(*loc, |e| e.loc()));
            let step = cursor.next().await?;
            done = step.done;
            let Some(element) = element else { continue };
            if let Pat::Rest { argument, loc: rloc } = element {
                let mut rest = Vec::new();
                if !step.done {
                    rest.push(step.value);
                }
                while !done {
                    let next = cursor.next().await?;
                    done = next.done;
                    if !done {
                        rest.push(next.value);
                    }
                }
                self.consume(env, mode, argument, Value::Object(Obj::array(&self.rt.builtins.array, rest)), *rloc).await?;
                return Ok(());
            }
            let item = if step.done { Value::Undefined } else { step.value };
            let result = self.consume(env, mode, element, item, *loc).await;
            if step.done {
                result?;
            } else {
                iteration::preserve_consumer_error(&cursor, result).await?;
            }
        }
        if !done {
            cursor.close().await?;
        }
        Ok(())
    }

    async fn destructuring_key(&self, env: &Env, key: &crate::ast::PropKey) -> JsResult<PropKey> {
        match key {
            crate::ast::PropKey::Computed(e) => {
                let v = self.eval(env, e).await?;
                Ok(self.to_property_key(v, e.loc()).await?.prop())
            }
            crate::ast::PropKey::Ident(i) => Ok(PropKey::Str(JsStr::from(&*i.name))),
            crate::ast::PropKey::Lit(l) => Ok(PropKey::Str(match &l.value {
                LitValue::String(s) => JsStr::from_rc(s.clone()),
                LitValue::Number(n) => JsStr::from(crate::number::to_string(*n)),
                LitValue::BigInt(b) => JsStr::from(crate::bigint::literal(b).to_string()),
                LitValue::Bool(b) => JsStr::from(if *b { "true" } else { "false" }),
                LitValue::Null => JsStr::from("null"),
                LitValue::Regex { pattern, flags } => JsStr::from(format!("/{pattern}/{flags}")),
            })),
            crate::ast::PropKey::Private(i) => Err(unsupported_syntax("PrivateIdentifier", i.loc)),
        }
    }

    // One destructured property, read the way a member expression would read it.
    fn destructured_property(&self, source: &Value, key: &PropKey, node: Loc) -> JsResult<Value> {
        let ekey = match key {
            PropKey::Str(s) => EvKey::Str(s.clone()),
            PropKey::Sym(s) => EvKey::Sym(*s),
        };
        match self.resolve_property(source, &ekey, node, node)? {
            MemberRef::Tool(t) => Ok(Value::Tool(t)),
            MemberRef::Value(v) => Ok(v),
            MemberRef::Super { base, key, this } => self.read_property(&base, &key, node, &this),
            MemberRef::Prop { target, key, receiver } => self.read_property(&target, &key, node, &receiver),
            MemberRef::Nullish(error) => Err(error),
        }
    }

    // ---- functions ----

    fn create_function(&self, env: &Env, node: &Rc<Function>, name: Option<&str>) -> Value {
        let b = &self.rt.builtins;
        let name = match name {
            Some(n) => n.to_string(),
            None => match node.kind {
                FunctionKind::Arrow => String::new(),
                _ => node.id.as_ref().map(|i| i.name.to_string()).unwrap_or_default(),
            },
        };
        let length = node
            .params
            .iter()
            .position(|p| matches!(p, Pat::Assign { .. } | Pat::Rest { .. }))
            .unwrap_or(node.params.len());
        let closure = Rc::new(Closure::new(node.clone(), Some(env.clone())));
        // 2.4.5: generator, async generator and async functions inherit from their own intrinsic prototypes.
        let proto = match (node.is_async, node.is_generator) {
            (true, true) => &b.async_generator_function,
            (false, true) => &b.generator_function,
            (true, false) => &b.async_function,
            (false, false) => &b.function,
        };
        let f = make_function(proto, &name, length, FuncImpl::Closure(closure.clone()));
        // Each generator function gets its own prototype, so `g() instanceof g` holds as in JS.
        if node.is_generator {
            let proto = Obj::ordinary(if node.is_async { &b.async_generator } else { &b.generator });
            define(&f, "prototype", Value::Object(proto), HIDDEN);
        }
        // The body of a named function expression sees its own name, read-only.
        if node.kind == FunctionKind::Expression
            && let Some(id) = &node.id
        {
            let own = new_env(Some(env));
            own.set_binding(id.name.clone(), Binding { mutable: false, value: Value::Object(f.clone()), initialized: true, cell: None });
            *closure.env.borrow_mut() = Some(own);
        }
        Value::Object(f)
    }

    /// A method's source (`skipMethodModifiers`): a static method's starts after `static`, and in TypeScript after the
    /// other member modifiers too (`public`, `override`, ...), and the comments between them.
    fn method_text(&self, env: &Env, loc: Loc, key_start: u32, is_static: bool) -> Loc {
        let typescript = match env.cell_source() {
            Some(cell) => cell.program.typescript,
            None => self.rt.typescript,
        };
        if !is_static && !typescript {
            return loc;
        }
        let source = super::source_text(&self.rt, Some(env));
        let start = skip_method_modifiers(&source, loc.start as usize, (key_start as usize).min(source.len()), typescript);
        Loc { start: start as u32, ..loc }
    }

    // NamedEvaluation: an anonymous function definition takes the name of what it is assigned to.
    async fn eval_named(&self, env: &Env, node: &Expr, name: &str) -> JsResult<Value> {
        if let Expr::Function(f) = node
            && (f.kind == FunctionKind::Arrow || f.id.is_none())
        {
            return Ok(self.create_function(env, f, Some(name)));
        }
        if let Expr::Class(c) = node
            && c.id.is_none()
        {
            return self.class_def(env, c, Some(name)).await;
        }
        self.eval(env, node).await
    }

    // ---- classes (2.4.1, #64965) ----

    /// Evaluates a class: its heritage, prototype, constructor, methods and accessors (keys in order), then the
    /// static fields with the class as `this`. The class body sees its own name, read-only.
    fn class_def<'a>(&'a self, env: &'a Env, node: &'a Rc<Class>, name: Option<&'a str>) -> LocalBoxFuture<'a, JsResult<Value>> {
        Box::pin(async move {
            for member in &node.members {
                match member {
                    ClassMember::StaticBlock { loc } => return Err(unsupported_syntax("StaticBlock", *loc)),
                    ClassMember::Method { key: crate::ast::PropKey::Private(_), loc, .. }
                    | ClassMember::Field { key: crate::ast::PropKey::Private(_), loc, .. } => {
                        return Err(unsupported_syntax("PrivateIdentifier", *loc));
                    }
                    _ => {}
                }
            }
            let class_env = new_env(Some(env));
            let own_name = node.id.as_ref().map(|i| i.name.clone());
            if let Some(n) = &own_name {
                self.reserve(&class_env, n, false, node.loc)?;
            }
            let parent = match &node.super_class {
                None => None,
                Some(heritage) => {
                    let value = self.eval(&class_env, heritage).await?;
                    Some(self.class_parent(value, heritage.loc())?)
                }
            };
            let b = &self.rt.builtins;
            let proto_parent = match &parent {
                Some(p) => match object::get(p, &PropKey::str("prototype"))? {
                    Value::Object(o) => o,
                    _ => b.object.clone(),
                },
                None => b.object.clone(),
            };
            let proto = Obj::ordinary(&proto_parent);
            let shown = own_name.as_deref().or(name).unwrap_or("").to_string();
            let Value::Object(ctor) = self.create_function(&class_env, &node.constructor, Some(&shown)) else {
                unreachable!()
            };
            if let Some(p) = &parent {
                ctor.set_proto(Some(p.clone()));
            }
            define(&ctor, "prototype", Value::Object(proto.clone()), FROZEN);
            define(&proto, "constructor", Value::Object(ctor.clone()), HIDDEN);
            let closure = ctor.closure().expect("a class constructor").clone();
            *closure.home.borrow_mut() = Some(proto.clone());
            let (mut fields, mut statics) = (Vec::new(), Vec::new());
            for (index, member) in node.members.iter().enumerate() {
                match member {
                    ClassMember::Method { key, kind, is_static, value, loc } => {
                        let key_loc_start = key.loc().start;
                        let key = self.class_key(&class_env, key).await?;
                        let home = if *is_static { &ctor } else { &proto };
                        if *is_static && matches!(&key, PropKey::Str(s) if s.eq_str("prototype")) {
                            return Err(type_error_at("Classes may not have a static property named 'prototype'.", *loc));
                        }
                        let label = key_label(&key);
                        let shown = match kind {
                            MethodKind::Method => label,
                            MethodKind::Get => format!("get {label}"),
                            MethodKind::Set => format!("set {label}"),
                        };
                        let Value::Object(f) = self.create_function(&class_env, value, Some(&shown)) else { unreachable!() };
                        if let Some(c) = f.closure() {
                            *c.home.borrow_mut() = Some(home.clone());
                            c.text.set(Some(self.method_text(env, *loc, key_loc_start, *is_static)));
                        }
                        match kind {
                            MethodKind::Method => define(home, key, Value::Object(f), HIDDEN),
                            MethodKind::Get => object::define_accessor_half(home, key, true, f, false),
                            MethodKind::Set => object::define_accessor_half(home, key, false, f, false),
                        }
                    }
                    ClassMember::Field { key, is_static, .. } => {
                        let key = self.class_key(&class_env, key).await?;
                        if *is_static { statics.push((key, index)) } else { fields.push((key, index)) }
                    }
                    ClassMember::StaticBlock { .. } => unreachable!(),
                }
            }
            *closure.class.borrow_mut() = Some(Rc::new(super::function::ClassInfo {
                derived: parent.is_some(),
                node: node.clone(),
                env: class_env.clone(),
                proto,
                fields,
            }));
            if let Some(n) = &own_name {
                self.initialize(&class_env, n, Value::Object(ctor.clone()), node.loc)?;
            }
            // Static fields run with the class as `this` and its home, once the class has its name.
            if !statics.is_empty() {
                super::stack::mark(node.loc);
            }
            for (key, index) in statics {
                self.init_field(&class_env, &ctor, &ctor, &node.members[index], key, "<static_initializer>").await?;
            }
            Ok(Value::Object(ctor))
        })
    }

    /// A class member's key: computed ones are evaluated (through `toString`) when the class is.
    async fn class_key(&self, env: &Env, key: &crate::ast::PropKey) -> JsResult<PropKey> {
        Ok(match key {
            crate::ast::PropKey::Ident(i) => PropKey::Str(JsStr::from(&*i.name)),
            crate::ast::PropKey::Lit(l) => literal_key(l)?.prop(),
            crate::ast::PropKey::Computed(e) => {
                let v = self.eval(env, e).await?;
                self.to_property_key(v, e.loc()).await?.prop()
            }
            crate::ast::PropKey::Private(i) => return Err(unsupported_syntax("PrivateIdentifier", i.loc)),
        })
    }

    /// What a class may extend: another class or an error constructor. Other built-ins and `null` are refused.
    fn class_parent(&self, parent: Value, at: Loc) -> JsResult<Obj> {
        match &parent {
            Value::Null => Err(type_error_at("Classes extending null are not supported.", at)),
            Value::Object(o) if is_class(o) || self.is_error_constructor(o) => Ok(o.clone()),
            Value::Object(o) if o.native_fn().is_some_and(|n| n.construct.is_some()) => {
                let name = coerce_to_string(&object::peek(o, &PropKey::str("name"))).to_rust();
                Err(type_error_at(
                    format!("Extending the built-in {name} is not supported. Only classes and Error types can be extended."),
                    at,
                ))
            }
            other => Err(type_error_at(
                format!("Class extends value {} is not a constructor or null.", super::describe_value(other)),
                at,
            )),
        }
    }

    fn is_error_constructor(&self, o: &Obj) -> bool {
        if o.native_fn().is_none() {
            return false;
        }
        let Value::String(name) = object::peek(o, &PropKey::str("name")) else { return false };
        let Some(t) = ErrorType::from_name(&name.to_rust()) else { return false };
        matches!(object::peek(self.rt.builtins.error(t), &PropKey::str("constructor")), Value::Object(c) if Obj::ptr_eq(&c, o))
    }

    /// Defines one field on `target` (an instance, or the class for a static field): its initializer runs as a
    /// method of `home`, with `target` as `this`; CreateDataPropertyOrThrow.
    async fn init_field(
        &self,
        class_env: &Env,
        target: &Obj,
        home: &Obj,
        member: &ClassMember,
        key: PropKey,
        label: &'static str,
    ) -> JsResult<()> {
        let ClassMember::Field { value, loc, .. } = member else { return Ok(()) };
        let _entry = super::stack::enter_named(label);
        self.define_field(class_env, target, home, value, *loc, key).await.map_err(super::stack::seen_thrown)
    }

    async fn define_field(
        &self,
        class_env: &Env,
        target: &Obj,
        home: &Obj,
        value: &Option<Expr>,
        loc: Loc,
        key: PropKey,
    ) -> JsResult<()> {
        let loc = &loc;
        let value = match value {
            None => Value::Undefined,
            Some(expr) => {
                let field_env = new_env(Some(class_env));
                field_env.set_binding(Rc::from("this"), Binding { mutable: false, value: Value::Object(target.clone()), initialized: true, cell: None });
                field_env.set_binding(Rc::from("%home"), Binding { mutable: false, value: Value::Object(home.clone()), initialized: true, cell: None });
                let frame = Frame::new(self.rt.clone(), self.depth.get().max(self.ambient.depth) + 1, self.ambient);
                frame.eval_named(&field_env, expr, &key_label(&key)).await?
            }
        };
        let desc = object::Descriptor {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        if !object::define_own_property(target, &key, &desc).map_err(|e| locate(e, Some(*loc)))? {
            return Err(type_error_at(format!("Cannot define property {}.", key.display()), *loc));
        }
        Ok(())
    }

    /// A class's instance fields, in order, on a new instance.
    async fn init_instance_fields(&self, info: &super::function::ClassInfo, instance: &Obj) -> JsResult<()> {
        for (key, index) in &info.fields {
            let member = &info.node.members[*index];
            self.init_field(&info.env, instance, &info.proto, member, key.clone(), "<instance_members_initializer>").await?;
        }
        Ok(())
    }

    /// `new C(...)`, or `super(...)` for `new_target`: a base class runs its constructor on a new instance of
    /// `new_target.prototype` (fields first); a derived one runs with `this` unbound until `super()` binds it.
    fn construct_class<'a>(&'a self, ctor: &'a Obj, args: Vec<Value>, new_target: &'a Obj, site: Loc) -> LocalBoxFuture<'a, JsResult<Value>> {
        Box::pin(async move {
            let closure = ctor.closure().expect("a class constructor").clone();
            let info = closure.class.borrow().clone().expect("a class constructor");
            if !info.derived {
                let proto = match object::get(new_target, &PropKey::str("prototype"))? {
                    Value::Object(o) => o,
                    _ => self.rt.builtins.object.clone(),
                };
                let instance = Obj::ordinary(&proto);
                self.init_instance_fields(&info, &instance).await?;
                return self
                    .invoke_function(ctor.clone(), closure, Value::Object(instance), args, Some(site), Some(new_target.clone()))
                    .await;
            }
            if info.node.default_constructor {
                // `constructor(...args) { super(...args) }`, passing the arguments without iterating them.
                let depth = self.depth.get().max(self.ambient.depth) + 1;
                if depth > MAX_CALL_DEPTH {
                    return Err(located(range_error("Maximum call stack size exceeded"), Some(site)));
                }
                let frame = Frame::new(self.rt.clone(), depth, self.ambient);
                let instance = frame.super_construct(ctor, args, new_target, site).await?;
                frame.init_instance_fields(&info, &instance).await?;
                return Ok(Value::Object(instance));
            }
            self.invoke_function(ctor.clone(), closure, Value::Undefined, args, Some(site), Some(new_target.clone())).await
        })
    }

    /// The parent constructor of the running class constructed for `new_target`.
    async fn super_construct(&self, ctor: &Obj, args: Vec<Value>, new_target: &Obj, site: Loc) -> JsResult<Obj> {
        let parent = ctor.proto();
        let made = match &parent {
            Some(p) if is_class(p) => self.construct_class(p, args, new_target, site).await?,
            Some(p) if self.is_error_constructor(p) => {
                let construct = p.native_fn().and_then(|n| n.construct.clone()).expect("an error constructor");
                super::stack::mark(site);
                construct(&self.rt, self.site(Some(site)), args, new_target.clone()).resolve().await.map_err(|e| locate(e, Some(site)))?
            }
            other => {
                let shown = other.clone().map(Value::Object).unwrap_or(Value::Null);
                return Err(type_error_at(
                    format!("Super constructor {} of anonymous class is not a constructor", super::describe_value(&shown)),
                    site,
                ));
            }
        };
        match made {
            Value::Object(o) => Ok(o),
            _ => Err(type_error_at("Super constructor returned a non-object.", site)),
        }
    }

    /// `super(...)` in a derived constructor: constructs the parent for the new target, binds `this` (once), then
    /// defines this class's fields.
    async fn super_call(&self, env: &Env, arguments: &[ExprOrSpread], callee: Loc, node: Loc) -> JsResult<Value> {
        if self.arrow.get() {
            return Err(unsupported_message(
                "super() inside an arrow function is not supported. Call super() directly in the constructor.".into(),
                callee,
            ));
        }
        let (Value::Object(ctor), Value::Object(new_target)) =
            (self.lookup(env, "%fn", callee)?, self.lookup(env, "%newTarget", callee)?)
        else {
            return Err(unsupported_syntax("Super", callee));
        };
        let args = self.call_arguments(env, arguments).await?;
        super::stack::mark(node);
        let instance = self.super_construct(&ctor, args, &new_target, node).await?;
        let Some(scope) = env.lookup("this") else { return Err(unsupported_syntax("Super", callee)) };
        {
            let mut vars = scope.vars.borrow_mut();
            let binding = vars.get_mut("this").expect("a this binding");
            if binding.initialized {
                return Err(reference_error_at("Super constructor may only be called once", node));
            }
            binding.value = Value::Object(instance.clone());
            binding.initialized = true;
        }
        if let Some(info) = ctor.closure().and_then(|c| c.class.borrow().clone()) {
            self.init_instance_fields(&info, &instance).await?;
        }
        Ok(Value::Object(instance))
    }

    /// The object `super.x` reads from (the home object's prototype) and `this`.
    fn super_base(&self, env: &Env, at: Loc) -> JsResult<(Obj, Value)> {
        let Some(Value::Object(home)) = env.lookup("%home").and_then(|s| s.vars.borrow().get("%home").map(|b| b.value.clone()))
        else {
            return Err(unsupported_syntax("Super", at));
        };
        let this = self.lookup(env, "this", at)?;
        match home.proto() {
            Some(base) => Ok((base, this)),
            None => Err(type_error_at("Cannot use 'super' here: the home object has no prototype.", at)),
        }
    }

    // ---- calls ----

    /// The single dispatch for every invocation: call expressions and callbacks share it.
    pub fn call<'a>(
        &'a self,
        callable: Value,
        this: Value,
        args: Vec<Value>,
        node: Option<Loc>,
        callee: Option<&'a Expr>,
    ) -> LocalBoxFuture<'a, JsResult<Value>> {
        Box::pin(async move {
            if let Some(node) = node {
                super::stack::mark(node);
            }
            match &callable {
                Value::Tool(t) => {
                    if t.path().is_empty() {
                        return Err(located(type_error("tools is not a function."), callee.map(|c| c.loc()).or(node)));
                    }
                    let promise = self.create_tool_call_promise(t.path().to_vec(), args, node)?;
                    return Ok(Value::Object(promise));
                }
                Value::Object(o) if o.is_callable() => {
                    if let Some(c) = o.closure() {
                        let c = c.clone();
                        if c.class.borrow().is_some() {
                            let name = coerce_to_string(&object::get(o, &PropKey::str("name"))?).to_rust();
                            return Err(located(
                                type_error(format!("Class constructor {name} cannot be invoked without 'new'")),
                                node,
                            ));
                        }
                        return self.invoke_function(o.clone(), c, this, args, node, None).await;
                    }
                    if let Some(n) = o.native_fn() {
                        // A loop made only of built-in calls has no program call or loop back-edge to count.
                        self.rt.interrupt.check()?;
                        let n = n.clone();
                        let site = self.site(node);
                        let result = (n.call)(&self.rt, site, this, args).resolve().await;
                        return result.map_err(|e| locate(e, node));
                    }
                }
                _ => {}
            }
            let name = callee_description(callee).unwrap_or_else(|| "The called value".into());
            Err(located(type_error(format!("{name} is not a function.")), callee.map(|c| c.loc()).or(node)))
        })
    }

    // The call returns its promise at once (2.3.1, tools are async host functions under a host namespace). The
    // arguments cross now, as host copies (`extensions::cross_arguments`): one that can't cross rejects the promise,
    // and promises in them are awaited first, after which the call is made again and the promise follows that call's.
    // The host call starts once they have crossed, and runs concurrently with the program.
    fn create_tool_call_promise(&self, path: Vec<Rc<str>>, args: Vec<Value>, node: Option<Loc>) -> JsResult<Obj> {
        tool_call(&self.rt, path, args, node)
    }

    async fn call_arguments(&self, env: &Env, nodes: &[ExprOrSpread]) -> JsResult<Vec<Value>> {
        let mut args = Vec::with_capacity(nodes.len());
        for n in nodes {
            match n {
                ExprOrSpread::Spread { argument, loc } => {
                    let spread = self.eval(env, argument).await?;
                    let cursor = iteration::iterate(&self.rt, &spread, Some(*loc), self.site(Some(*loc))).await?;
                    let Some(cursor) = cursor else {
                        return Err(type_error_at("Spread requires a synchronous iterable.", *loc));
                    };
                    loop {
                        super::stack::mark(*loc);
                        let step = cursor.next().await?;
                        if step.done {
                            break;
                        }
                        args.push(step.value);
                    }
                }
                ExprOrSpread::Expr(e) => args.push(self.eval(env, e).await?),
            }
        }
        Ok(args)
    }

    // A callback invoked by a built-in runs below the call that invoked the built-in, so the deeper counts.
    /// Runs a program function; with `new_target`, as a class constructor (`this` is the new instance, or unbound
    /// until `super()` for a derived class) whose result is the constructed object.
    async fn invoke_function(
        &self,
        fn_obj: Obj,
        closure: Rc<Closure>,
        this: Value,
        args: Vec<Value>,
        node: Option<Loc>,
        new_target: Option<Obj>,
    ) -> JsResult<Value> {
        self.rt.interrupt.check()?;
        let depth = self.depth.get().max(self.ambient.depth) + 1;
        if depth > MAX_CALL_DEPTH {
            // Async functions included: since jobs run to completion (2.1), they no longer overflow the host stack
            // before reaching the limit.
            return Err(located(range_error("Maximum call stack size exceeded"), node));
        }
        let func = closure.func.clone();
        let captured = closure.env.borrow().clone().unwrap_or_else(|| new_env(None));
        let invocation = Rc::new(Frame::new(self.rt.clone(), depth, self.ambient));
        let param_env = new_env(Some(&captured));
        let arrow = func.kind == FunctionKind::Arrow;
        invocation.arrow.set(arrow);
        let derived = new_target.is_some() && closure.class.borrow().as_ref().is_some_and(|c| c.derived);
        let constructed = this.clone();
        if !arrow {
            param_env.set_binding(Rc::from("this"), Binding { mutable: false, value: this, initialized: !derived, cell: None });
            // A method's home object, for `super.x` (arrows inside see it too).
            if let Some(home) = closure.home.borrow().clone() {
                param_env.set_binding(Rc::from("%home"), Binding { mutable: false, value: Value::Object(home), initialized: true, cell: None });
            }
            if let Some(target) = &new_target
                && derived
            {
                invocation.derived.set(true);
                let bind = |name: &str, value: Value| {
                    param_env.set_binding(Rc::from(name), Binding { mutable: false, value, initialized: true, cell: None })
                };
                bind("%fn", Value::Object(fn_obj.clone()));
                bind("%newTarget", Value::Object(target.clone()));
            }
        }
        if !arrow && self.uses_arguments(&func) {
            let arguments = Obj::new(Some(self.rt.builtins.object.clone()), ObjKind::Arguments);
            for (i, a) in args.iter().enumerate() {
                define(&arguments, i.to_string().as_str(), a.clone(), object::DATA);
            }
            define(&arguments, "length", Value::Number(args.len() as f64), HIDDEN);
            param_env
                .set_binding(Rc::from("arguments"), Binding { mutable: true, value: Value::Object(arguments), initialized: true, cell: None });
        }
        // Seed all parameters first so defaults cannot fall through to same-named outer bindings.
        for p in &func.params {
            for name in pattern_names(p) {
                param_env.set_binding(name, Binding { mutable: true, value: Value::Undefined, initialized: false, cell: None });
            }
        }
        // Bind parameters (inside the promise for async functions, at the call otherwise).
        let bind = {
            let (invocation, param_env, func, rt) = (invocation.clone(), param_env.clone(), func.clone(), self.rt.clone());
            async move {
                let simple: Vec<Option<Rc<str>>> =
                    func.params.iter().map(|p| if let Pat::Ident(i) = p { Some(i.name.clone()) } else { None }).collect();
                for (index, p) in func.params.iter().enumerate() {
                    if let Pat::Rest { argument, loc } = p {
                        let rest = Obj::array(&rt.builtins.array, args.get(index..).map(|s| s.to_vec()).unwrap_or_default());
                        invocation.declare_pattern(&param_env, argument, Value::Object(rest), true, *loc, true).await?;
                        break;
                    }
                    // A sloppy simple parameter list may repeat a name; the last occurrence wins, as in JS.
                    if let Pat::Ident(i) = p {
                        let last = simple.iter().rposition(|n| n.as_ref().map(|n| n == &i.name).unwrap_or(false));
                        if last != Some(index) {
                            continue;
                        }
                    }
                    let value = args.get(index).cloned().unwrap_or(Value::Undefined);
                    invocation.declare_pattern(&param_env, p, value, true, p.loc(), true).await?;
                }
                Ok::<(), Thrown>(())
            }
        };
        let body_frame = invocation.clone();
        let body_env = param_env.clone();
        let body_func = func.clone();
        let body = async move {
            match &body_func.body {
                FunctionBody::Block(b) => {
                    let var_env = new_env(Some(&body_env));
                    body_frame.hoist_vars(&var_env, &b.body, Some(&body_env));
                    match body_frame.block(&var_env, b).await? {
                        Completion::Return(v) => Ok(v),
                        _ => Ok(Value::Undefined),
                    }
                }
                FunctionBody::Expr(e) => body_frame.eval(&body_env, e).await,
            }
        };
        // Generators bind parameters at the call and defer only the body to the first `next()`.
        if func.is_generator {
            let _frame = super::stack::enter(Some(fn_obj.clone()));
            bind.await.map_err(super::stack::seen_thrown)?;
            let entry = fn_obj.clone();
            let body = async move {
                let _frame = super::stack::enter(Some(entry));
                body.await.map_err(super::stack::seen_thrown)
            };
            return Ok(self.create_generator(invocation, Box::pin(body), &fn_obj, func.is_async));
        }
        if !func.is_async {
            let _frame = super::stack::enter(Some(fn_obj.clone()));
            let completion = async {
                bind.await?;
                let result = body.await?;
                if new_target.is_none() || matches!(result, Value::Object(_)) {
                    return Ok(result);
                }
                if !derived {
                    return Ok(constructed);
                }
                // `this` as `super()` left it; unbound, the constructor returned before calling it.
                let bound = param_env.vars.borrow().get("this").cloned();
                match bound {
                    Some(b) if b.initialized => Ok(b.value),
                    _ => {
                        let at = match &func.body {
                            FunctionBody::Block(b) => b.loc,
                            FunctionBody::Expr(e) => e.loc(),
                        };
                        Err(raised_by_caller(reference_error_at(THIS_BEFORE_SUPER, at)))
                    }
                }
            }
            .await;
            return completion.map_err(super::stack::seen_thrown);
        }
        // The body runs now, nested in the caller's job, until it first suspends; its completion settles the promise.
        let made = super::promises::capability(&self.rt, None)?;
        let promise = made.promise.clone();
        let rt = self.rt.clone();
        let task = async move {
            let completion = async move {
                let _frame = super::stack::enter(Some(fn_obj));
                let completion = async move {
                    bind.await?;
                    body.await
                }
                .await;
                completion.map_err(super::stack::seen_thrown)
            }
            .await;
            made.settle_with(&rt, completion);
        };
        self.rt.runner.spawn_async(Box::pin(task), &promise);
        Ok(Value::Object(promise))
    }

    fn uses_arguments(&self, func: &Rc<Function>) -> bool {
        let key = Rc::as_ptr(func) as usize;
        if let Some(v) = self.rt.arguments_use.borrow().get(&key) {
            return *v;
        }
        let found = uses_arguments(func);
        self.rt.arguments_use.borrow_mut().insert(key, found);
        found
    }

    // ---- generators ----

    fn create_generator(
        &self,
        invocation: Rc<Frame>,
        run: LocalBoxFuture<'static, JsResult<Value>>,
        fn_obj: &Obj,
        asynchronous: bool,
    ) -> Value {
        // The body a generator object resumes: a `return()` request ends it with the returned value.
        let body: LocalBoxFuture<'static, JsResult<Value>> = Box::pin(async move {
            match run.await {
                Err(Thrown::GeneratorReturn(v)) => Ok(v),
                other => other,
            }
        });
        let handle = Rc::new(GeneratorHandle::new(asynchronous, body, invocation.clone()));
        *invocation.generator.borrow_mut() = Some(handle.clone());
        invocation.gen_async.set(asynchronous);
        let proto = match object::get(fn_obj, &PropKey::str("prototype")) {
            Ok(Value::Object(p)) => p,
            _ if asynchronous => self.rt.builtins.async_generator.clone(),
            _ => self.rt.builtins.generator.clone(),
        };
        Value::Object(Obj::new(Some(proto), ObjKind::Generator(handle)))
    }

    // Yield `value` and continue with the request that resumes the body: `next` supplies the value of the `yield`,
    // `throw` throws there, and `return` unwinds through `finally` blocks (an async generator awaits the value first).
    async fn suspend_generator(&self, value: Value) -> JsResult<Value> {
        let generator = self.generator.borrow().clone();
        let Some(generator) = generator else { return Err(type_error("yield is only valid inside a generator.")) };
        let request = suspend_body(&self.rt, &generator, value).await;
        match request.kind {
            ReqKind::Next => Ok(request.value),
            ReqKind::Throw => Err(Thrown::value_at(request.value, super::stack::current_site())),
            ReqKind::Return => {
                if self.gen_async.get() {
                    Err(Thrown::GeneratorReturn(self.await_value(request.value, None).await?))
                } else {
                    Err(Thrown::GeneratorReturn(request.value))
                }
            }
        }
    }

    async fn yield_expr(&self, env: &Env, argument: &Option<Box<Expr>>, delegate: bool, node: Loc) -> JsResult<Value> {
        if self.generator.borrow().is_none() {
            return Err(type_error_at("yield is only valid inside a generator.", node));
        }
        let value = match argument {
            Some(a) => self.eval(env, a).await?,
            None => Value::Undefined,
        };
        if delegate {
            return self.delegate_yield(value, node).await;
        }
        let yielded = if self.gen_async.get() { self.await_value(value, Some(node)).await? } else { value };
        super::stack::mark(node);
        self.suspend_generator(yielded).await
    }

    async fn delegate_yield(&self, value: Value, node: Loc) -> JsResult<Value> {
        let asynchronous = self.gen_async.get();
        let builtin = builtin_cursor(&self.rt, &value);
        if let Some(cursor) = &builtin
            && !asynchronous
        {
            loop {
                super::stack::mark(node);
                let step = cursor.next().await?;
                if step.done {
                    return Ok(Value::Undefined);
                }
                match self.suspend_generator(step.value).await {
                    Ok(_) => continue,
                    Err(e @ Thrown::GeneratorReturn(_)) => {
                        cursor.close().await?;
                        return Err(e);
                    }
                    Err(Thrown::Value(_)) => {
                        cursor.close().await?;
                        return Err(type_error_at("The delegated iterator does not provide a throw() method.", node));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let site = self.site(Some(node));
        let custom = if builtin.is_none() {
            iteration::custom_iterator(&self.rt, &value, Some(node), asynchronous, site).await?
        } else {
            None
        };
        if builtin.is_none() && custom.is_none() {
            return Err(type_error_at("yield* requires a compatible iterable value.", node));
        }
        // An async generator delegates to a synchronous iterator through CreateAsyncFromSyncIterator, as JS does.
        let iterator = if asynchronous && !custom.as_ref().is_some_and(|c| c.asynchronous) {
            iteration::async_from_sync(&self.rt, builtin, custom, Some(node))
        } else {
            custom.unwrap()
        };
        let mut kind = ReqKind::Next;
        let mut input = Value::Undefined;
        loop {
            let method = match kind {
                ReqKind::Next => iterator.next.clone(),
                ReqKind::Return => object::get(&iterator.iterator, &PropKey::str("return"))?,
                ReqKind::Throw => object::get(&iterator.iterator, &PropKey::str("throw"))?,
            };
            if method.is_nullish() {
                if kind == ReqKind::Return {
                    let input = if asynchronous { self.await_value(input, Some(node)).await? } else { input };
                    return Err(Thrown::GeneratorReturn(input));
                }
                iteration::close_iterator(&self.rt, &iterator, Some(node), site).await?;
                return Err(type_error_at("The delegated iterator does not provide a throw() method.", node));
            }
            let label = match kind {
                ReqKind::Next => "next",
                ReqKind::Return => "return",
                ReqKind::Throw => "throw",
            };
            let method = iteration::require_iterator_method(method, &format!("Iterator {label}"), Some(node))?;
            let called = self
                .call(method, Value::Object(iterator.iterator.clone()), vec![input.clone()], Some(node), None)
                .await?;
            let called = if iterator.asynchronous { self.await_value(called, Some(node)).await? } else { called };
            let result = iteration::require_iterator_object(called, &format!("Iterator {label}() result"), Some(node))?;
            let done = object::get(&result, &PropKey::str("done"))?.truthy();
            let result_value = object::get(&result, &PropKey::str("value"))?;
            if done {
                if kind == ReqKind::Return {
                    return Err(Thrown::GeneratorReturn(result_value));
                }
                return Ok(result_value);
            }
            // Delegated values are yielded as they are; an async generator's inner promise already settled them.
            match self.suspend_generator(result_value).await {
                Ok(v) => {
                    kind = ReqKind::Next;
                    input = v;
                }
                Err(Thrown::GeneratorReturn(v)) => {
                    kind = ReqKind::Return;
                    input = v;
                }
                Err(Thrown::Value(t)) => {
                    kind = ReqKind::Throw;
                    input = t.value.clone();
                }
                Err(e) => return Err(e),
            }
        }
    }

    // ---- expressions ----

    pub fn eval<'a>(&'a self, env: &'a Env, node: &'a Expr) -> LocalBoxFuture<'a, JsResult<Value>> {
        // Cheap nodes skip allocation; every other kind boxes only its own state.
        let ready = |r: JsResult<Value>| -> LocalBoxFuture<'a, JsResult<Value>> { Box::pin(std::future::ready(r)) };
        match node {
            Expr::Lit(l) => match &l.value {
                LitValue::Regex { pattern, flags } => {
                    ready(crate::stdlib::regexp::construct_regexp_literal(&self.rt, pattern, flags).map(Value::Object))
                }
                _ => ready(literal(l)),
            },
            Expr::Ident(i) => ready(self.lookup(env, &i.name, i.loc)),
            Expr::This(loc) => ready(self.lookup(env, "this", *loc)),
            Expr::Binary { op, left, right, loc } => Box::pin(self.binary(env, *op, left, right, *loc)),
            Expr::Logical { op, left, right, .. } => Box::pin(async move {
                let l = self.eval(env, left).await?;
                let take_left = match op {
                    LogicalOp::And => !l.truthy(),
                    LogicalOp::Or => l.truthy(),
                    LogicalOp::Nullish => !l.is_nullish(),
                };
                if take_left { Ok(l) } else { self.eval(env, right).await }
            }),
            Expr::Unary { op, argument, loc } => Box::pin(self.unary(env, *op, argument, *loc)),
            Expr::Assign { op, left, right, loc } => Box::pin(self.assign(env, *op, left, right, *loc)),
            Expr::Sequence { expressions, .. } => Box::pin(async move {
                let mut result = Value::Undefined;
                for e in expressions {
                    result = self.eval(env, e).await?;
                }
                Ok(result)
            }),
            Expr::Call { callee, arguments, optional, loc } => {
                Box::pin(self.call_expr(env, callee, arguments, *optional, *loc))
            }
            Expr::Function(f) => ready(Ok(self.create_function(env, f, None))),
            Expr::Member(m) => Box::pin(self.read_member(env, m)),
            Expr::Chain { expression, .. } => Box::pin(async move {
                match self.eval(env, expression).await {
                    Err(Thrown::ShortCircuit) => Ok(Value::Undefined),
                    other => other,
                }
            }),
            Expr::Object { properties, .. } => Box::pin(self.object_expr(env, properties)),
            Expr::Array { elements, .. } => Box::pin(self.array_expr(env, elements)),
            Expr::Template(t) => Box::pin(self.template(env, t)),
            Expr::TaggedTemplate { tag, quasi, loc } => Box::pin(self.tagged_template(env, tag, quasi, *loc)),
            Expr::Conditional { test, consequent, alternate, .. } => Box::pin(async move {
                if self.eval(env, test).await?.truthy() {
                    self.eval(env, consequent).await
                } else {
                    self.eval(env, alternate).await
                }
            }),
            Expr::Update { op, prefix, argument, loc } => Box::pin(self.update(env, *op, *prefix, argument, *loc)),
            // Await always suspends, including for plain values.
            Expr::Await { argument, loc } => Box::pin(async move {
                let value = self.eval(env, argument).await?;
                self.await_expression(value, Some(*loc), Some(argument.loc())).await
            }),
            Expr::Yield { argument, delegate, loc } => Box::pin(self.yield_expr(env, argument, *delegate, *loc)),
            Expr::New { callee, arguments, loc } => Box::pin(self.new_expr(env, callee, arguments, *loc)),
            Expr::Super(loc) => ready(Err(unsupported_syntax("Super", *loc))),
            Expr::PrivateName(i) => ready(Err(unsupported_syntax("PrivateIdentifier", i.loc))),
            Expr::Import { source, options, loc } => Box::pin(self.import_expr(env, source, options, *loc)),
            Expr::Unsupported { kind, loc } => ready(Err(unsupported_syntax(kind, *loc))),
            Expr::Class(c) => Box::pin(self.class_def(env, c, None)),
        }
    }

    async fn new_expr(&self, env: &Env, callee: &Expr, arguments: &[ExprOrSpread], loc: Loc) -> JsResult<Value> {
        let value = self.eval(env, callee).await?;
        // 2.4.5: the arguments are evaluated before the check that the callee is a constructor.
        let args = self.call_arguments(env, arguments).await?;
        if let Value::Object(o) = &value
            && is_class(o)
        {
            super::stack::mark(loc);
            return self.construct_class(o, args, o, loc).await;
        }
        let construct = match &value {
            Value::Object(o) => o.native_fn().and_then(|n| n.construct.clone()),
            _ => None,
        };
        let Some(construct) = construct else {
            let name = callee_description(Some(callee)).unwrap_or_else(|| "The called value".into());
            let message = match &value {
                Value::Object(o) if o.closure().is_some() => format!(
                    "{name} is not a constructor: only classes can be constructed with new. Use a class, or call it as a function that returns an object."
                ),
                Value::Object(o) if o.native_fn().is_some() => {
                    format!("new {name}(...) is not supported; call {name}(...) without new instead.")
                }
                _ => format!("{name} is not a constructor."),
            };
            return Err(type_error_at(message, loc));
        };
        let Value::Object(target) = value else { unreachable!() };
        let site = self.site(Some(loc));
        super::stack::mark(loc);
        construct(&self.rt, site, args, target).resolve().await.map_err(|e| locate(e, Some(loc)))
    }

    async fn binary(&self, env: &Env, op: BinaryOp, left: &Expr, right: &Expr, node: Loc) -> JsResult<Value> {
        if let Expr::PrivateName(i) = left {
            return Err(unsupported_syntax("PrivateIdentifier", i.loc));
        }
        let lhs = self.eval(env, left).await?;
        let rhs = self.eval(env, right).await?;
        if op == BinaryOp::InstanceOf {
            return instanceof_value(&lhs, &rhs, node).map(Value::Bool);
        }
        if matches!(lhs, Value::Object(_)) || matches!(rhs, Value::Object(_)) {
            return Box::pin(self.apply_operator(op, lhs, rhs, node)).await;
        }
        apply_binary_operator(op, &lhs, &rhs, node)
    }

    async fn to_primitive_at(&self, value: &Value, hint: Hint, node: Loc) -> JsResult<Value> {
        self.to_primitive_marked(value, hint, node, node).await
    }

    /// A conversion whose failures are located at `node`, and whose program `toString` or `valueOf` shows `mark` as
    /// its caller's line in a `stack`.
    async fn to_primitive_marked(&self, value: &Value, hint: Hint, mark: Loc, node: Loc) -> JsResult<Value> {
        if matches!(value, Value::Object(_)) {
            super::stack::mark(mark);
        }
        to_primitive(&self.rt, value, hint, self.site(Some(node))).await.map_err(|e| locate(e, Some(node)))
    }

    // Arithmetic, relational, and bitwise operators convert both operands first, left then right.
    async fn apply_operator(&self, op: BinaryOp, lhs: Value, rhs: Value, node: Loc) -> JsResult<Value> {
        let l_obj = matches!(lhs, Value::Object(_));
        let r_obj = matches!(rhs, Value::Object(_));
        if !(l_obj || r_obj) {
            return apply_binary_operator(op, &lhs, &rhs, node);
        }
        let equality = matches!(op, BinaryOp::Eq | BinaryOp::NotEq);
        if op == BinaryOp::In
            && let (Value::Object(l), Value::Object(r)) = (&lhs, &rhs)
            && !l.is_opaque()
        {
            let key = self.to_property_key(lhs.clone(), node).await?;
            return Ok(Value::Bool(has(r, &key.prop())));
        }
        let other = if l_obj { &rhs } else { &lhs };
        let other_primitive = !matches!(other, Value::Undefined | Value::Null | Value::Object(_) | Value::Tool(_));
        let converts = is_primitive_operator(op) || (equality && other_primitive);
        if !converts {
            return apply_binary_operator(op, &lhs, &rhs, node);
        }
        let hint = if op == BinaryOp::Add || equality { Hint::Default } else { Hint::Number };
        let l = self.to_primitive_at(&lhs, hint, node).await?;
        let r = self.to_primitive_at(&rhs, hint, node).await?;
        apply_binary_operator(op, &l, &r, node)
    }

    async fn unary(&self, env: &Env, op: UnaryOp, argument: &Expr, node: Loc) -> JsResult<Value> {
        if op == UnaryOp::Delete {
            return self.delete(env, argument).await;
        }
        // Undeclared names short-circuit, but declared TDZ bindings must still throw.
        if op == UnaryOp::Typeof
            && let Expr::Ident(i) = argument
            && env.lookup(&i.name).is_none()
            && !crate::session::late_declared(&self.rt, &i.name)
        {
            let found = if self.rt.session.is_some() { crate::session::global_read(&self.rt, &i.name, i.loc)? } else { None };
            return Ok(Value::str(found.map_or("undefined", |v| v.js_typeof())));
        }
        let value = self.eval(env, argument).await?;
        match op {
            UnaryOp::Typeof => return Ok(Value::str(value.js_typeof())),
            UnaryOp::Not => return Ok(Value::Bool(!value.truthy())),
            UnaryOp::Void => return Ok(Value::Undefined),
            _ => {}
        }
        let operand = self.to_primitive_at(&value, Hint::Number, node).await?;
        if super::references::is_opaque(&operand) {
            return Err(invalid_data_at("Unary operators require data values.", node));
        }
        // Unary plus is ToNumber, which a BigInt refuses; `-` and `~` keep one.
        if let (Value::BigInt(n), UnaryOp::Minus | UnaryOp::BitNot) = (&operand, op) {
            let result = if op == UnaryOp::Minus { Ok(-&**n) } else { crate::bigint::not(n) };
            return result.map(Value::bigint).map_err(|e| locate(e, Some(node)));
        }
        let n = to_number_at(&operand, node)?;
        Ok(Value::Number(match op {
            UnaryOp::Plus => n,
            UnaryOp::Minus => -n,
            UnaryOp::BitNot => !crate::number::to_int32(n) as f64,
            _ => unreachable!(),
        }))
    }

    async fn assign(&self, env: &Env, op: AssignOp, left: &Pat, right: &Expr, node: Loc) -> JsResult<Value> {
        if let AssignOp::Logical(lop) = op {
            return self.logical_assign(env, lop, left, right).await;
        }
        if op == AssignOp::Assign && matches!(left, Pat::Object { .. } | Pat::Array { .. }) {
            let value = self.eval(env, right).await?;
            self.assign_pattern(env, left, value.clone(), node).await?;
            return Ok(value);
        }
        match left {
            Pat::Ident(i) => {
                if let AssignOp::Compound(bop) = op {
                    let current = self.lookup(env, &i.name, i.loc)?;
                    let r = self.eval(env, right).await?;
                    let next = if matches!(current, Value::Object(_)) || matches!(r, Value::Object(_)) {
                        Box::pin(self.apply_operator(bop, current, r, node)).await?
                    } else {
                        apply_binary_operator(bop, &current, &r, node)?
                    };
                    return self.assign_var(env, &i.name, next, i.loc);
                }
                let value = self.eval_named(env, right, &i.name).await?;
                self.assign_var(env, &i.name, value, i.loc)
            }
            Pat::Member(m) => {
                // A plain `=` never reads the property (a getter there doesn't run).
                let read = matches!(op, AssignOp::Compound(_));
                self.modify_member(env, m, read, move |current| {
                    Box::pin(async move {
                        let r = self.eval(env, right).await?;
                        match op {
                            AssignOp::Compound(bop) => {
                                let next = self.apply_operator(bop, current, r, node).await?;
                                Ok((true, next.clone(), next))
                            }
                            _ => Ok((true, r.clone(), r)),
                        }
                    })
                })
                .await
            }
            other => Err(type_error_at("Assignment target must be an Identifier or MemberExpression.", other.loc())),
        }
    }

    async fn logical_assign(&self, env: &Env, op: LogicalOp, left: &Pat, right: &Expr) -> JsResult<Value> {
        let should = move |current: &Value| match op {
            LogicalOp::Nullish => current.is_nullish(),
            LogicalOp::Or => !current.truthy(),
            LogicalOp::And => current.truthy(),
        };
        match left {
            Pat::Ident(i) => {
                let current = self.lookup(env, &i.name, i.loc)?;
                if !should(&current) {
                    return Ok(current);
                }
                let value = self.eval_named(env, right, &i.name).await?;
                self.assign_var(env, &i.name, value, i.loc)
            }
            Pat::Member(m) => {
                self.modify_member(env, m, true, move |current| {
                    Box::pin(async move {
                        if should(&current) {
                            let r = self.eval(env, right).await?;
                            Ok((true, r.clone(), r))
                        } else {
                            Ok((false, current.clone(), current))
                        }
                    })
                })
                .await
            }
            other => Err(type_error_at("Assignment target must be an Identifier or MemberExpression.", other.loc())),
        }
    }

    async fn update(&self, env: &Env, op: UpdateOp, prefix: bool, argument: &Expr, _node: Loc) -> JsResult<Value> {
        let increment = if op == UpdateOp::Increment { 1 } else { -1 };
        let symbol = if op == UpdateOp::Increment { "++" } else { "--" };
        // ToNumeric, then the step: a BigInt stays one (and may pass the size limit).
        let operand = move |current: &Value, loc: Loc| -> JsResult<(Value, Value)> {
            if super::references::is_opaque(current) {
                return Err(invalid_data_at(format!("'{symbol}' requires a data value."), loc));
            }
            if let Value::BigInt(n) = current {
                let next = crate::bigint::step(n, increment).map_err(|e| locate(e, Some(loc)))?;
                return Ok((current.clone(), Value::bigint(next)));
            }
            let before = to_number_at(current, loc)?;
            Ok((Value::Number(before), Value::Number(before + increment as f64)))
        };
        match argument {
            Expr::Ident(i) => {
                let current = self.lookup(env, &i.name, i.loc)?;
                let current = if matches!(current, Value::Object(_)) {
                    self.to_primitive_at(&current, Hint::Number, i.loc).await?
                } else {
                    current
                };
                let (before, next) = operand(&current, i.loc)?;
                self.assign_var(env, &i.name, next.clone(), i.loc)?;
                Ok(if prefix { next } else { before })
            }
            Expr::Member(m) => {
                let loc = m.loc;
                self.modify_member(env, m, true, move |current| {
                    Box::pin(async move {
                        let primitive = self.to_primitive_at(&current, Hint::Number, loc).await?;
                        let (before, next) = operand(&primitive, loc)?;
                        let result = if prefix { next.clone() } else { before };
                        Ok((true, next, result))
                    })
                })
                .await
            }
            other => Err(type_error_at("Update target must be an Identifier or MemberExpression.", other.loc())),
        }
    }

    // EvaluateCall: a member callee supplies its base object as `this`; anything else calls with undefined.
    async fn call_expr(
        &self,
        env: &Env,
        callee: &Expr,
        arguments: &[ExprOrSpread],
        optional: bool,
        node: Loc,
    ) -> JsResult<Value> {
        if let Expr::Super(loc) = callee {
            return self.super_call(env, arguments, *loc, node).await;
        }
        let (callable, this) = match callee {
            Expr::Member(m) => self.read_method(env, m).await?,
            other => (self.eval(env, other).await?, Value::Undefined),
        };
        if callable.is_nullish() && optional {
            return Err(Thrown::ShortCircuit);
        }
        let args = self.call_arguments(env, arguments).await?;
        self.call(callable, this, args, Some(node), Some(callee)).await
    }

    async fn read_method(&self, env: &Env, node: &Member) -> JsResult<(Value, Value)> {
        Ok(match self.member_reference(env, node, false, false).await? {
            MemberRef::Tool(t) => (Value::Tool(t), Value::Undefined),
            MemberRef::Value(v) => (v, Value::Undefined),
            MemberRef::Super { base, key, this } => (self.read_property(&base, &key, node.loc, &this)?, this),
            MemberRef::Prop { target, key, receiver } => {
                (self.read_reference(&target, &key, node, &receiver)?, receiver)
            }
            MemberRef::Nullish(error) => return Err(error),
        })
    }

    async fn object_expr(&self, env: &Env, properties: &[ObjectMember]) -> JsResult<Value> {
        let object = Obj::ordinary(&self.rt.builtins.object);
        for property in properties {
            match property {
                ObjectMember::Spread { argument, loc } => {
                    let spread = self.eval(env, argument).await?;
                    if spread.is_nullish() {
                        continue;
                    }
                    let source =
                        crate::stdlib::object::enumerable_source(&self.rt, "Object spread", &spread, Some(*loc))?;
                    object::assign(&object, &source, None)?;
                }
                ObjectMember::Prop(p) => {
                    let key = match &p.key {
                        crate::ast::PropKey::Computed(e) => {
                            let v = self.eval(env, e).await?;
                            self.to_property_key(v, e.loc()).await?
                        }
                        crate::ast::PropKey::Ident(i) => EvKey::Str(JsStr::from(&*i.name)),
                        crate::ast::PropKey::Lit(l) => literal_key(l)?,
                        crate::ast::PropKey::Private(i) => {
                            return Err(type_error_at("Unsupported object property key shape.", i.loc));
                        }
                    };
                    let name = match &key {
                        // As psychoscript names them: the iterator symbols in brackets, others as `String(symbol)`.
                        EvKey::Sym(sym @ (Sym::Iterator | Sym::AsyncIterator)) => format!("[{}]", sym.label()),
                        other => other.prop().display(),
                    };
                    if p.kind != PropKind::Init {
                        // `get x() {}` / `set x(v) {}` (2.4.1, #64908), named `get x` / `set x`.
                        let getter = p.kind == PropKind::Get;
                        let label = format!("{} {name}", if getter { "get" } else { "set" });
                        let Value::Object(f) = self.eval_named(env, &p.value, &label).await? else { unreachable!() };
                        if let Some(c) = f.closure() {
                            *c.home.borrow_mut() = Some(object.clone());
                            c.text.set(Some(p.loc));
                        }
                        object::define_accessor_half(&object, key.prop(), getter, f, true);
                        continue;
                    }
                    let value = self.eval_named(env, &p.value, &name).await?;
                    // An object literal method has the object as its home, for `super.x`.
                    if p.method
                        && let Value::Object(f) = &value
                        && let Some(c) = f.closure()
                    {
                        *c.home.borrow_mut() = Some(object.clone());
                        c.text.set(Some(p.loc));
                    }
                    define(&object, key.prop(), value, object::DATA);
                }
            }
        }
        Ok(Value::Object(object))
    }

    async fn array_expr(&self, env: &Env, elements: &[Option<ExprOrSpread>]) -> JsResult<Value> {
        let mut values: Vec<Option<Value>> = Vec::with_capacity(elements.len());
        for e in elements {
            match e {
                None => values.push(None),
                Some(ExprOrSpread::Spread { argument, loc }) => {
                    let spread = self.eval(env, argument).await?;
                    let cursor = iteration::iterate(&self.rt, &spread, Some(*loc), self.site(Some(*loc))).await?;
                    let Some(cursor) = cursor else {
                        return Err(type_error_at("Spread requires a synchronous iterable.", *loc));
                    };
                    loop {
                        super::stack::mark(*loc);
                        let step = cursor.next().await?;
                        if step.done {
                            break;
                        }
                        values.push(Some(step.value));
                    }
                }
                Some(ExprOrSpread::Expr(e)) => values.push(Some(self.eval(env, e).await?)),
            }
        }
        Ok(Value::Object(Obj::array_holes(&self.rt.builtins.array, values)))
    }

    async fn template(&self, env: &Env, t: &Template) -> JsResult<Value> {
        let mut output: Vec<u16> = Vec::new();
        for (index, quasi) in t.quasis.iter().enumerate() {
            let Some(cooked) = &quasi.cooked else {
                return Err(type_error_at("Invalid template literal quasi.", quasi.loc));
            };
            output.extend_from_slice(cooked);
            check_string_length(output.len())?;
            if let Some(e) = t.expressions.get(index) {
                let raw = self.eval(env, e).await?;
                let p = self.to_primitive_at(&raw, Hint::String, e.loc()).await?;
                output.extend_from_slice(coerce_to_string(&p).units());
                check_string_length(output.len())?;
            }
        }
        Ok(Value::String(JsStr::from_units(output)))
    }

    async fn tagged_template(&self, env: &Env, tag: &Expr, quasi: &Template, node: Loc) -> JsResult<Value> {
        let (callable, this) = match tag {
            Expr::Member(m) => self.read_method(env, m).await?,
            other => (self.eval(env, other).await?, Value::Undefined),
        };
        let key = quasi as *const Template as usize;
        let existing = self.rt.templates.borrow().get(&key).cloned();
        let strings = match existing {
            Some(s) => s,
            None => {
                let array = &self.rt.builtins.array;
                let cooked: Vec<Value> = quasi
                    .quasis
                    .iter()
                    .map(|q| q.cooked.as_ref().map(|c| Value::String(JsStr::from_rc(c.clone()))).unwrap_or_default())
                    .collect();
                let strings = Obj::array(array, cooked);
                let raw: Vec<Value> = quasi.quasis.iter().map(|q| Value::String(JsStr::from_rc(q.raw.clone()))).collect();
                define(&strings, "raw", Value::Object(Obj::array(array, raw)), FROZEN);
                self.rt.templates.borrow_mut().insert(key, strings.clone());
                strings
            }
        };
        let mut args = vec![Value::Object(strings)];
        for e in &quasi.expressions {
            args.push(self.eval(env, e).await?);
        }
        self.call(callable, this, args, Some(node), Some(tag)).await
    }

    /// `whole` shows the member expression itself, rather than its key, as the caller's line of a `toString` the
    /// key's conversion runs: psychoscript does that for a plain read and for `delete`.
    ///
    /// `defer` (a plain assignment) answers `null.x` with the failure to raise after the assigned value is evaluated,
    /// as psychoscript does for a dot member; `null[k]` still fails at once.
    async fn member_reference(&self, env: &Env, node: &Member, whole: bool, defer: bool) -> JsResult<MemberRef> {
        if let Expr::Super(loc) = &*node.object {
            let (base, this) = self.super_base(env, *loc)?;
            let key = match &node.property {
                MemberProp::Ident(i) => PropKey::Str(JsStr::from(&*i.name)),
                MemberProp::Computed(e) => {
                    let v = self.eval(env, e).await?;
                    self.to_property_key(v, e.loc()).await?.prop()
                }
                MemberProp::Private(i) => return Err(unsupported_syntax("PrivateIdentifier", i.loc)),
            };
            return Ok(MemberRef::Super { base, key, this });
        }
        if let MemberProp::Private(i) = &node.property {
            return Err(unsupported_syntax("PrivateIdentifier", i.loc));
        }
        let object_value = self.eval(env, &node.object).await?;
        if object_value.is_nullish() && node.optional {
            return Err(Thrown::ShortCircuit);
        }
        let (key_value, property_loc) = match &node.property {
            MemberProp::Ident(i) => (Value::String(JsStr::from(&*i.name)), i.loc),
            MemberProp::Computed(e) => (self.eval(env, e).await?, e.loc()),
            MemberProp::Private(_) => unreachable!(),
        };
        // GetValue applies ToObject to the base before ToPropertyKey.
        if object_value.is_nullish() {
            let error = type_error_at(
                format!(
                    "Cannot read properties of {} (reading '{}').",
                    coerce_to_string(&object_value),
                    coerce_to_string(&key_value)
                ),
                node.object.loc(),
            );
            if defer && matches!(node.property, MemberProp::Ident(_)) {
                return Ok(MemberRef::Nullish(error));
            }
            return Err(error);
        }
        let mark = if whole { node.loc } else { property_loc };
        let key = self.to_property_key_marked(key_value, mark, property_loc).await?;
        self.resolve_property(&object_value, &key, node.object.loc(), property_loc)
    }

    fn resolve_property(&self, object_value: &Value, key: &EvKey, object_node: Loc, property_node: Loc) -> JsResult<MemberRef> {
        match object_value {
            Value::Tool(t) => {
                let EvKey::Str(s) = key else {
                    return Err(type_error_at("tools paths must use string property names.", property_node));
                };
                let mut path = t.path().to_vec();
                path.push(Rc::from(s.to_rust().as_str()));
                Ok(MemberRef::Tool(ToolRef::new(path)))
            }
            Value::Object(o) => Ok(MemberRef::Prop { target: o.clone(), key: key.prop(), receiver: object_value.clone() }),
            Value::Undefined | Value::Null => Err(type_error_at(
                format!("Cannot read properties of {} (reading '{}').", coerce_to_string(object_value), key.prop().display()),
                object_node,
            )),
            _ => {
                // Strings own length and indexes; every other primitive reads through its wrapper prototype.
                if let Value::String(s) = object_value {
                    let pk = key.prop();
                    if let PropKey::Str(k) = &pk {
                        if k.eq_str("length") {
                            return Ok(MemberRef::Value(Value::Number(s.len() as f64)));
                        }
                        // An index past the end reads through String.prototype, like any other key.
                        if let Some(i) = object::parse_array_index(k)
                            && i < s.len()
                        {
                            return Ok(MemberRef::Value(Value::String(s.slice(i, i + 1))));
                        }
                    }
                }
                match self.rt.builtins.primitive_prototype(object_value) {
                    Some(proto) => {
                        Ok(MemberRef::Prop { target: proto.clone(), key: key.prop(), receiver: object_value.clone() })
                    }
                    None => Err(type_error_at("Cannot access a property on a non-object value.", object_node)),
                }
            }
        }
    }

    fn read_reference(&self, target: &Obj, key: &PropKey, node: &Member, receiver: &Value) -> JsResult<Value> {
        // Reject unknown promise properties so a missing await cannot hide.
        if target.is_promise() && !has(target, key) {
            return Err(invalid_data_at(
                "This value is an un-awaited Promise; await it first - e.g. `const result = await load(...)`.",
                node.object.loc(),
            ));
        }
        self.read_property(target, key, node.loc, receiver)
    }

    fn read_property(&self, target: &Obj, key: &PropKey, node: Loc, receiver: &Value) -> JsResult<Value> {
        // A program getter it runs shows this read as its caller's line in a `stack`.
        super::stack::mark(node);
        get_with_receiver(target, key, receiver).map_err(|e| locate(e, Some(node)))
    }

    async fn read_member(&self, env: &Env, node: &Member) -> JsResult<Value> {
        match self.member_reference(env, node, true, false).await? {
            MemberRef::Tool(t) => Ok(Value::Tool(t)),
            MemberRef::Value(v) => Ok(v),
            MemberRef::Super { base, key, this } => self.read_property(&base, &key, node.loc, &this),
            MemberRef::Prop { target, key, receiver } => self.read_reference(&target, &key, node, &receiver),
            MemberRef::Nullish(error) => Err(error),
        }
    }

    async fn delete(&self, env: &Env, argument: &Expr) -> JsResult<Value> {
        let target = match argument {
            Expr::Chain { expression, .. } => &**expression,
            other => other,
        };
        if let Expr::Ident(_) = target {
            return Err(type_error_at("Only data fields may be deleted.", argument.loc()));
        }
        let Expr::Member(m) = target else {
            self.eval(env, target).await?;
            return Ok(Value::Bool(true));
        };
        if let Expr::Super(loc) = &*m.object {
            // `delete super.x` evaluates the reference (`this`, then the key) and always throws.
            self.lookup(env, "this", *loc)?;
            if let MemberProp::Computed(e) = &m.property {
                let v = self.eval(env, e).await?;
                self.to_property_key(v, e.loc()).await?;
            }
            return Err(reference_error_at("Unsupported reference to 'super'.", m.loc));
        }
        let reference = match self.member_reference(env, m, true, false).await {
            Err(Thrown::ShortCircuit) => return Ok(Value::Bool(true)),
            other => other?,
        };
        match reference {
            MemberRef::Prop { target: t, key, receiver } if matches!(&receiver, Value::Object(r) if Obj::ptr_eq(r, &t)) => {
                if remove(&t, &key) {
                    Ok(Value::Bool(true))
                } else {
                    Err(type_error_at(format!("Cannot delete property '{}'.", key.display()), m.loc))
                }
            }
            _ => Err(invalid_data_at("Only data fields may be deleted.", m.loc)),
        }
    }

    // Resolve side-effecting object and key expressions exactly once.
    async fn modify_member<'a>(
        &'a self,
        env: &'a Env,
        node: &'a Member,
        read: bool,
        compute: impl FnOnce(Value) -> LocalBoxFuture<'a, JsResult<(bool, Value, Value)>>,
    ) -> JsResult<Value> {
        let reference = match self.member_reference(env, node, false, !read).await {
            Err(Thrown::ShortCircuit) => return Err(type_error_at("Only data fields may be assigned.", node.loc)),
            other => other?,
        };
        if let MemberRef::Nullish(error) = reference {
            compute(Value::Undefined).await?;
            return Err(error);
        }
        if let MemberRef::Super { base, key, this } = reference {
            let current = if read { self.read_property(&base, &key, node.loc, &this)? } else { Value::Undefined };
            let (write, next, result) = compute(current).await?;
            if write {
                self.put_super(&base, &key, &this, next, node.loc)?;
            }
            return Ok(result);
        }
        let MemberRef::Prop { target, key, receiver } = reference else {
            return Err(type_error_at("Only data fields may be assigned.", node.loc));
        };
        // A write to a primitive's property: only an inherited setter takes it, with the primitive as `this`.
        if !matches!(&receiver, Value::Object(_))
            && let Some(Slot::Accessor { set: setter, .. }) = object::lookup(&target, &key)
        {
            let current = if read { self.read_reference(&target, &key, node, &receiver)? } else { Value::Undefined };
            let (write, next, result) = compute(current).await?;
            if write {
                match setter {
                    None => return Err(locate(object::failed_assignment(&receiver, &key), Some(node.loc))),
                    Some(object::Half::Native(f)) => f(&receiver, next).map_err(|e| locate(e, Some(node.loc)))?,
                    Some(object::Half::Program(f)) => {
                        call_sync(&f, receiver.clone(), vec![next]).map_err(|e| locate(e, Some(node.loc)))?;
                    }
                }
            }
            return Ok(result);
        }
        if !matches!(&receiver, Value::Object(r) if Obj::ptr_eq(r, &target)) {
            let error = type_error_at(
                format!(
                    "Cannot create property '{}' on {} '{}'.",
                    key.display(),
                    receiver.js_typeof(),
                    coerce_to_string(&receiver)
                ),
                node.loc,
            );
            // A plain assignment evaluates its value first (2.4.5).
            if !read {
                compute(Value::Undefined).await?;
            }
            return Err(error);
        }
        let current = if read { self.read_reference(&target, &key, node, &receiver)? } else { Value::Undefined };
        let (write, next, result) = compute(current).await?;
        if write {
            self.assign_to_reference(&target, &key, next, node.loc)?;
        }
        Ok(result)
    }

    /// `super.x = v`: a setter on the home object's prototype chain runs with `this`; otherwise `this` takes the write.
    fn put_super(&self, base: &Obj, key: &PropKey, this: &Value, next: Value, node: Loc) -> JsResult<()> {
        super::stack::mark(node);
        if let Some(Slot::Accessor { set: setter, .. }) = object::lookup(base, key) {
            return match setter {
                None => Err(type_error_at(format!("Cannot set property {}, which has only a getter.", key.display()), node)),
                Some(object::Half::Native(f)) => f(this, next).map_err(|e| locate(e, Some(node))),
                Some(object::Half::Program(f)) => call_sync(&f, this.clone(), vec![next]).map(|_| ()).map_err(|e| locate(e, Some(node))),
            };
        }
        let Value::Object(target) = this else {
            return Err(type_error_at(
                format!("Cannot set property {} of {}.", key.display(), super::describe_value(this)),
                node,
            ));
        };
        self.assign_to_reference(target, key, next, node)
    }

    fn assign_to_reference(&self, target: &Obj, key: &PropKey, next: Value, node: Loc) -> JsResult<()> {
        super::stack::mark(node);
        let label = if target.is_array() { "Array assignment result" } else { "Object assignment result" };
        // An accessor decides what a write stores (or refuses it), so only a data write can make a cycle.
        let written = reject_circular_insertion(target, &next, label)
            .or_else(|e| if matches!(object::lookup(target, key), Some(Slot::Accessor { .. })) { Ok(()) } else { Err(e) })
            .and_then(|_| set(target, key, next))
            .map_err(|e| locate(e, Some(node)))?;
        if written {
            return Ok(());
        }
        Err(locate(object::failed_assignment(&Value::Object(target.clone()), key), Some(node)))
    }

    // ToPropertyKey: a data object converts through its own `toString`/`valueOf` first.
    async fn to_property_key(&self, value: Value, node: Loc) -> JsResult<EvKey> {
        self.to_property_key_marked(value, node, node).await
    }

    async fn to_property_key_marked(&self, value: Value, mark: Loc, node: Loc) -> JsResult<EvKey> {
        if !matches!(value, Value::Object(_)) {
            return Ok(primitive_key(&value));
        }
        let p = self.to_primitive_marked(&value, Hint::String, mark, node).await?;
        Ok(primitive_key(&p))
    }
}

/// A failure upstream's VM raises in the caller once the frame has returned: its stack starts at the caller.
fn raised_by_caller(e: Thrown) -> Thrown {
    super::stack::trace_failure(&e, super::stack::caller_trace);
    e
}

fn located(e: Thrown, node: Option<Loc>) -> Thrown {
    locate(e, node)
}

fn is_primitive_operator(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Add | Sub | Mul | Div | Mod | Exp | Lt | LtEq | Gt | GtEq | BitAnd | BitOr | BitXor | Shl | Shr | UShr)
}

/// IsLooselyEqual on values (objects by identity, nullish never coerces the other side).
fn loosely_equal(lhs: &Value, rhs: &Value, node: Loc) -> JsResult<bool> {
    let l_obj = matches!(lhs, Value::Object(_) | Value::Tool(_));
    let r_obj = matches!(rhs, Value::Object(_) | Value::Tool(_));
    if l_obj == r_obj {
        return Ok(if l_obj { lhs.strict_equals(rhs) } else { primitive_loose_equal(lhs, rhs) });
    }
    let primitive = if l_obj { rhs } else { lhs };
    if primitive.is_nullish() {
        return Ok(false);
    }
    Err(invalid_data_at("Binary operators require data values.", node))
}

fn primitive_loose_equal(a: &Value, b: &Value) -> bool {
    let number = |v: &Value| coerce_to_number(v).unwrap_or(f64::NAN);
    match (a, b) {
        (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
        (Value::Undefined | Value::Null, _) | (_, Value::Undefined | Value::Null) => false,
        (Value::Number(x), Value::String(_)) => *x == number(b),
        (Value::String(_), Value::Number(y)) => number(a) == *y,
        // A BigInt equals the number or string that spells the same integer, exactly.
        (Value::BigInt(x), Value::Number(y)) | (Value::Number(y), Value::BigInt(x)) => {
            crate::bigint::compare_number(x, *y) == Some(std::cmp::Ordering::Equal)
        }
        (Value::BigInt(x), Value::String(t)) | (Value::String(t), Value::BigInt(x)) => {
            matches!(crate::bigint::spelled(t.units()), crate::bigint::Spelled::Int(y) if **x == y)
        }
        (Value::Bool(_), _) => primitive_loose_equal(&Value::Number(number(a)), b),
        (_, Value::Bool(_)) => primitive_loose_equal(a, &Value::Number(number(b))),
        _ => a.strict_equals(b),
    }
}

/// ToNumber on a primitive operand, which a symbol and a BigInt refuse as the host does.
fn to_number_at(value: &Value, node: Loc) -> JsResult<f64> {
    match value {
        Value::Symbol(_) => Err(type_error_at("Cannot convert a symbol to a number.", node)),
        other => coerce_to_number(other).map_err(|e| locate(e, Some(node))),
    }
}

/// The BigInt operator for a numeric binary operator, if it has one.
fn bigint_op(op: BinaryOp) -> Option<crate::bigint::Op> {
    use crate::bigint::Op;
    Some(match op {
        BinaryOp::Add => Op::Add,
        BinaryOp::Sub => Op::Sub,
        BinaryOp::Mul => Op::Mul,
        BinaryOp::Div => Op::Div,
        BinaryOp::Mod => Op::Mod,
        BinaryOp::Exp => Op::Exp,
        BinaryOp::BitAnd => Op::BitAnd,
        BinaryOp::BitOr => Op::BitOr,
        BinaryOp::BitXor => Op::BitXor,
        BinaryOp::Shl => Op::Shl,
        BinaryOp::Shr => Op::Shr,
        _ => return None,
    })
}

// BigInt arithmetic: both operands must be BigInts (2.4.3, psychoscript 0.3.0).
fn apply_bigint_operator(op: BinaryOp, lhs: &Value, rhs: &Value, node: Loc) -> JsResult<Value> {
    let (Value::BigInt(a), Value::BigInt(b)) = (lhs, rhs) else {
        return Err(type_error_at("Cannot mix BigInt and other types, use explicit conversions.", node));
    };
    let Some(op) = bigint_op(op) else {
        return Err(type_error_at("BigInts have no unsigned right shift, use >> instead.", node));
    };
    crate::bigint::apply(op, a, b).map(Value::bigint).map_err(|e| locate(e, Some(node)))
}

/// Binary operators on primitives (or opaque values, which only the identity operators accept).
pub fn apply_binary_operator(op: BinaryOp, lhs: &Value, rhs: &Value, node: Loc) -> JsResult<Value> {
    use BinaryOp::*;
    match op {
        StrictEq => return Ok(Value::Bool(lhs.strict_equals(rhs))),
        StrictNotEq => return Ok(Value::Bool(!lhs.strict_equals(rhs))),
        Eq => return loosely_equal(lhs, rhs, node).map(Value::Bool),
        NotEq => return loosely_equal(lhs, rhs, node).map(|b| Value::Bool(!b)),
        _ => {}
    }
    if op == In
        && let Value::Object(r) = rhs
        && !super::references::is_opaque(lhs)
    {
        return Ok(Value::Bool(has(r, &primitive_key(lhs).prop())));
    }
    if super::references::is_opaque(lhs) || super::references::is_opaque(rhs) {
        return Err(invalid_data_at("Binary operators require data values.", node));
    }
    let text = matches!(lhs, Value::String(_)) || matches!(rhs, Value::String(_));
    if (matches!(lhs, Value::BigInt(_)) || matches!(rhs, Value::BigInt(_)))
        && matches!(op, Add | Sub | Mul | Div | Mod | Exp | BitAnd | BitOr | BitXor | Shl | Shr | UShr)
        && !(op == Add && text)
    {
        return apply_bigint_operator(op, lhs, rhs, node);
    }
    // The host's ToString and ToNumber refuse a symbol.
    if matches!(lhs, Value::Symbol(_)) || matches!(rhs, Value::Symbol(_)) {
        let what = if op == Add && text { "string" } else { "number" };
        return Err(type_error_at(format!("Cannot convert a symbol to a {what}"), node));
    }
    let num = |v: &Value| coerce_to_number(v).unwrap_or(f64::NAN);
    Ok(match op {
        Add => {
            if text {
                let l = coerce_to_string(lhs);
                let r = coerce_to_string(rhs);
                check_string_length(l.len() + r.len())?;
                Value::String(l.concat(&r))
            } else {
                Value::Number(num(lhs) + num(rhs))
            }
        }
        Sub => Value::Number(num(lhs) - num(rhs)),
        Mul => Value::Number(num(lhs) * num(rhs)),
        Div => Value::Number(num(lhs) / num(rhs)),
        Mod => Value::Number(js_mod(num(lhs), num(rhs))),
        Exp => Value::Number(js_pow(num(lhs), num(rhs))),
        Lt | LtEq | Gt | GtEq => Value::Bool(compare(op, lhs, rhs)),
        BitAnd => Value::Number((crate::number::to_int32(num(lhs)) & crate::number::to_int32(num(rhs))) as f64),
        BitOr => Value::Number((crate::number::to_int32(num(lhs)) | crate::number::to_int32(num(rhs))) as f64),
        BitXor => Value::Number((crate::number::to_int32(num(lhs)) ^ crate::number::to_int32(num(rhs))) as f64),
        Shl => Value::Number(
            crate::number::to_int32(num(lhs)).wrapping_shl(crate::number::to_uint32(num(rhs)) & 31) as f64,
        ),
        Shr => Value::Number((crate::number::to_int32(num(lhs)) >> (crate::number::to_uint32(num(rhs)) & 31)) as f64),
        UShr => {
            Value::Number((crate::number::to_uint32(num(lhs)) >> (crate::number::to_uint32(num(rhs)) & 31)) as f64)
        }
        In => return Err(type_error_at("The 'in' operator requires a data object on the right-hand side.", node)),
        _ => return Err(type_error_at(format!("Unsupported binary operator '{}'.", op.as_str()), node)),
    })
}

/// A relational operand as JS compares it with a BigInt: a BigInt, a number, or a string read as a BigInt.
enum Numeric {
    Big(num_bigint::BigInt),
    Number(f64),
}

fn bigint_operand(value: &Value) -> Numeric {
    match value {
        Value::BigInt(n) => Numeric::Big((**n).clone()),
        Value::String(s) => match crate::bigint::spelled(s.units()) {
            crate::bigint::Spelled::Int(n) => Numeric::Big(n),
            crate::bigint::Spelled::Infinite(negative) => {
                Numeric::Number(if negative { f64::NEG_INFINITY } else { f64::INFINITY })
            }
            crate::bigint::Spelled::NaN => Numeric::Number(f64::NAN),
        },
        other => Numeric::Number(coerce_to_number(other).unwrap_or(f64::NAN)),
    }
}

fn compare(op: BinaryOp, lhs: &Value, rhs: &Value) -> bool {
    use std::cmp::Ordering;
    if let (Value::String(a), Value::String(b)) = (lhs, rhs) {
        return match op {
            BinaryOp::Lt => a < b,
            BinaryOp::LtEq => a <= b,
            BinaryOp::Gt => a > b,
            _ => a >= b,
        };
    }
    if matches!(lhs, Value::BigInt(_)) || matches!(rhs, Value::BigInt(_)) {
        let ordering = match (bigint_operand(lhs), bigint_operand(rhs)) {
            (Numeric::Big(a), Numeric::Big(b)) => Some(a.cmp(&b)),
            (Numeric::Big(a), Numeric::Number(b)) => crate::bigint::compare_number(&a, b),
            (Numeric::Number(a), Numeric::Big(b)) => crate::bigint::compare_number(&b, a).map(Ordering::reverse),
            (Numeric::Number(a), Numeric::Number(b)) => a.partial_cmp(&b),
        };
        return match (op, ordering) {
            (_, None) => false,
            (BinaryOp::Lt, Some(o)) => o == Ordering::Less,
            (BinaryOp::LtEq, Some(o)) => o != Ordering::Greater,
            (BinaryOp::Gt, Some(o)) => o == Ordering::Greater,
            (_, Some(o)) => o != Ordering::Less,
        };
    }
    let (a, b) = (coerce_to_number(lhs).unwrap_or(f64::NAN), coerce_to_number(rhs).unwrap_or(f64::NAN));
    match op {
        BinaryOp::Lt => a < b,
        BinaryOp::LtEq => a <= b,
        BinaryOp::Gt => a > b,
        _ => a >= b,
    }
}

pub fn js_mod(a: f64, b: f64) -> f64 {
    if b.is_infinite() && a.is_finite() {
        return a;
    }
    let r = a % b;
    if r == 0.0 && a.is_sign_negative() { -0.0 } else { r }
}

pub fn js_pow(a: f64, b: f64) -> f64 {
    crate::stdlib::math::pow(a, b)
}

/// The program value a handler receives for a failure; one failure always yields the same value.
pub fn materialize(rt: &Rt, thrown: &Thrown) -> Value {
    materialize_at(rt, thrown, None)
}

/// `materialize` by a handler at `site`: a host failure has no site of its own, so its `stack` names where the
/// handler observed it (2.4.1, #64939); an interpreter failure's names where it was raised.
pub fn materialize_at(rt: &Rt, thrown: &Thrown, site: Option<Loc>) -> Value {
    let line = |at: Option<Loc>| at.map(|n| super::stack::frame_line(n, None)).unwrap_or_default();
    match thrown {
        Thrown::Value(t) => t.value.clone(),
        Thrown::Pending(p) => {
            if let Some(v) = p.value.borrow().clone() {
                return Value::Object(v);
            }
            let node = *p.node.borrow();
            let trace = p.trace.borrow().clone().unwrap_or_else(|| line(node));
            let value = super::globals::create_traced_error(rt.builtins.error(p.error_type), Some(&p.message), trace);
            if let ObjKind::Error(host, _) = value.kind() {
                *host.borrow_mut() = Some(p.clone());
            }
            *p.value.borrow_mut() = Some(value.clone());
            Value::Object(value)
        }
        // A host failure the run never located has no stack of its own, so its `stack` names `site`, where the
        // handler observed it.
        Thrown::ToolRuntime(e) => {
            let trace = e.trace.borrow().clone().unwrap_or_else(|| line(site));
            Value::Object(super::globals::create_traced_error(rt.builtins.error(ErrorType::Error), Some(&e.message), trace))
        }
        other => {
            let message = super::globals::normalize_error(other).message;
            Value::Object(super::globals::create_traced_error(
                rt.builtins.error(ErrorType::Error),
                Some(&message),
                line(site),
            ))
        }
    }
}

/// `record` helper re-exported for natives.
pub fn plain_record(rt: &Rt, fields: Vec<(&str, Value)>) -> Value {
    Value::Object(record(&rt.builtins.object, fields))
}

/// Upstream `NResult` adapter: run a native in a fresh frame.
pub fn native_future(f: impl std::future::Future<Output = JsResult<Value>> + 'static) -> NResult {
    NResult::future(f)
}

#[allow(dead_code)]
fn _assert_hashmap(_: HashMap<u8, u8>) {}

/// A call of the tool at `path` (see `Evaluator::create_tool_call_promise`).
pub(crate) fn tool_call(rt: &Rt, path: Vec<Rc<str>>, args: Vec<Value>, node: Option<Loc>) -> JsResult<Obj> {
    let label = path.iter().fold(String::from("tools"), |at, key| crate::tool_runtime::member(&at, key));
    let promise = rt.runner.new_promise(rt)?;
    let made = rt.runner.resolving(&promise, node);
    match super::extensions::cross_arguments(&args, &label, false) {
        Err(error) => made.reject(rt, error),
        Ok(super::extensions::Crossed::Ready(host_args)) => {
            let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
            crate::tool_runtime::start_tool(rt, crate::tool_runtime::ToolTarget::Path(path), host_args, made, node);
        }
        Ok(super::extensions::Crossed::Waiting(waiting)) => {
            let task_rt = rt.clone();
            let task = async move {
                let rt = task_rt;
                for p in waiting {
                    if let Err(e) = super::runner::await_value(&rt, Value::Object(p), None).await {
                        return made.reject(&rt, e);
                    }
                }
                match tool_call(&rt, path, args, node) {
                    Ok(again) => made.resolve(&rt, Value::Object(again)),
                    Err(e) => made.reject(&rt, e),
                }
            };
            rt.runner.spawn_async(Box::pin(task), &promise);
        }
    }
    Ok(promise)
}

const METHOD_MODIFIERS: &[&str] = &["static", "public", "private", "protected", "override", "readonly", "abstract", "declare"];

/// `skipMethodModifiers`: where a method's text starts once the modifiers before its key are left out, comments
/// between them too when `comments` (TypeScript).
fn skip_method_modifiers(code: &[u16], start: usize, key_start: usize, comments: bool) -> usize {
    let is_lower = |u: u16| (b'a' as u16..=b'z' as u16).contains(&u);
    let is_word = |u: u16| u < 128 && ((u as u8).is_ascii_alphanumeric() || u == b'_' as u16 || u == b'$' as u16);
    let mut at = start;
    while at < key_start {
        at = skip_trivia(code, at, key_start, comments);
        let word_start = at;
        while at < key_start && is_lower(code[at]) {
            at += 1;
        }
        if at == word_start || (at < code.len() && is_word(code[at])) {
            return word_start;
        }
        let word = String::from_utf16_lossy(&code[word_start..at]);
        if !METHOD_MODIFIERS.contains(&word.as_str()) {
            return word_start;
        }
        at = skip_trivia(code, at, key_start, comments);
    }
    at
}

/// `skipTrivia`: white space (JS `\s`), and comments when `comments`.
fn skip_trivia(code: &[u16], start: usize, end: usize, comments: bool) -> usize {
    let mut at = start;
    while at < end {
        if crate::number::is_js_whitespace(code[at]) {
            at += 1;
            continue;
        }
        if !comments || code[at] != b'/' as u16 {
            return at;
        }
        if code.get(at + 1) == Some(&(b'*' as u16)) {
            let close = code[at + 2..].windows(2).position(|w| w == [b'*' as u16, b'/' as u16]).map(|i| at + 2 + i);
            at = match close {
                Some(close) if close + 2 <= end => close + 2,
                _ => end,
            };
            continue;
        }
        if code.get(at + 1) != Some(&(b'/' as u16)) {
            return at;
        }
        while at < end && !matches!(code[at], 0x0a | 0x0d | 0x2028 | 0x2029) {
            at += 1;
        }
    }
    at
}
