//! The tree-walking interpreter: runtime context, scopes, and the shared helpers the evaluator and the standard
//! library build on. Port of `packages/codemode/src/interpreter`.

pub mod callback;
pub mod coerce;
pub mod errors;
pub mod eval;
pub mod extensions;
pub mod function;
pub mod generators;
pub mod globals;
pub mod iteration;
pub mod limits;
pub mod modules;
pub mod promises;
pub mod references;
pub mod runner;
pub mod stack;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::ast::Loc;
use crate::object::{define, Obj, ObjKind, HIDDEN};
use crate::tool_runtime::ToolRuntime;
use crate::value::{JsStr, Value};
use errors::{ErrorType, JsResult, Thrown};

/// The program call a built-in is running under: where to locate failures born inside it, and how deep the stack
/// is there.
#[derive(Clone, Copy, Debug, Default)]
pub struct Site {
    pub node: Option<Loc>,
    pub depth: usize,
}

impl Site {
    pub fn at(node: Option<Loc>) -> Site {
        Site { node, depth: 0 }
    }
}

/// The built-in prototype objects of one runtime.
pub struct Builtins {
    pub object: Obj,
    pub function: Obj,
    pub array: Obj,
    pub string: Obj,
    pub number: Obj,
    /// `BigInt.prototype` (2.4.3).
    pub bigint: Obj,
    pub boolean: Obj,
    /// `Symbol.prototype` (2.4.3).
    pub symbol: Obj,
    pub date: Obj,
    pub regexp: Obj,
    pub map: Obj,
    pub set: Obj,
    pub weak_map: Obj,
    pub weak_set: Obj,
    pub url: Obj,
    pub url_search_params: Obj,
    pub headers: Obj,
    /// `ArrayBuffer.prototype` and `DataView.prototype` (2.4.5).
    pub array_buffer: Obj,
    pub data_view: Obj,
    pub uint8_array: Obj,
    /// The prototypes of every typed array kind (2.6.4), in [`crate::object::ElementKind::ALL`]'s order: each inherits
    /// from `Object.prototype` (there is no `%TypedArray%`), and the Uint8Array one is `uint8_array`.
    pub typed_arrays: Vec<Obj>,
    /// `Buffer.prototype`, whose prototype is `Uint8Array.prototype` (2.3.1).
    pub buffer: Obj,
    pub text_encoder: Obj,
    pub text_decoder: Obj,
    pub promise: Obj,
    pub iterator: Obj,
    pub iterator_helper: Obj,
    pub async_iterator: Obj,
    pub generator: Obj,
    pub async_generator: Obj,
    /// The prototypes of generator, async generator and async functions (2.4.5): plain objects inheriting from
    /// `Function.prototype`, the first two with the generator prototypes as their `prototype`.
    pub generator_function: Obj,
    pub async_generator_function: Obj,
    pub async_function: Obj,
    pub errors: Vec<(ErrorType, Obj)>,
}

impl Builtins {
    pub fn new() -> Builtins {
        let object = Obj::new(None, ObjKind::Ordinary);
        // Function.prototype is itself callable and returns undefined.
        let function = Obj::new(
            Some(object.clone()),
            ObjKind::Function(function::FuncKind::native(function::NativeFn {
                call: Rc::new(|_, _, _, _| function::NResult::Ready(Ok(Value::Undefined))),
                construct: None,
                callback: true,
            }, 0)),
        );
        define(&function, "length", Value::Number(0.0), crate::object::READONLY);
        define(&function, "name", Value::str(""), crate::object::READONLY);
        let plain = || Obj::ordinary(&object);
        let error = plain();
        define(&error, "name", Value::str("Error"), HIDDEN);
        define(&error, "message", Value::str(""), HIDDEN);
        let mut errors = vec![(ErrorType::Error, error.clone())];
        for t in &errors::ERROR_TYPES[1..] {
            let proto = Obj::ordinary(&error);
            define(&proto, "name", Value::str(t.name()), HIDDEN);
            define(&proto, "message", Value::str(""), HIDDEN);
            errors.push((*t, proto));
        }
        let iterator = plain();
        let async_iterator = plain();
        let uint8_array = plain();
        let typed_arrays = crate::object::ElementKind::ALL
            .iter()
            .map(|k| if *k == crate::object::ElementKind::Uint8 { uint8_array.clone() } else { plain() })
            .collect();
        Builtins {
            array: Obj::array(&object, Vec::new()),
            string: plain(),
            number: plain(),
            bigint: plain(),
            boolean: plain(),
            symbol: plain(),
            date: plain(),
            regexp: plain(),
            map: plain(),
            set: plain(),
            weak_map: plain(),
            weak_set: plain(),
            url: plain(),
            url_search_params: plain(),
            headers: plain(),
            array_buffer: plain(),
            data_view: plain(),
            buffer: Obj::ordinary(&uint8_array),
            uint8_array,
            typed_arrays,
            text_encoder: plain(),
            text_decoder: plain(),
            promise: plain(),
            iterator_helper: Obj::ordinary(&iterator),
            generator: Obj::ordinary(&iterator),
            async_generator: Obj::ordinary(&async_iterator),
            generator_function: Obj::ordinary(&function),
            async_generator_function: Obj::ordinary(&function),
            async_function: Obj::ordinary(&function),
            iterator,
            async_iterator,
            errors,
            function,
            object,
        }
    }

    /// The prototype of a typed array kind.
    pub fn typed_array(&self, kind: crate::object::ElementKind) -> &Obj {
        &self.typed_arrays[kind.index()]
    }

    pub fn error(&self, t: ErrorType) -> &Obj {
        &self.errors.iter().find(|(e, _)| *e == t).unwrap().1
    }

    /// The prototype a primitive reads its methods from without being boxed.
    pub fn primitive_prototype(&self, value: &Value) -> Option<&Obj> {
        match value {
            Value::String(_) => Some(&self.string),
            Value::Number(_) => Some(&self.number),
            Value::BigInt(_) => Some(&self.bigint),
            Value::Bool(_) => Some(&self.boolean),
            Value::Symbol(_) => Some(&self.symbol),
            _ => None,
        }
    }
}

impl Default for Builtins {
    fn default() -> Self {
        Builtins::new()
    }
}

/// FNV-1a hashing for identifier-keyed scope maps (small keys, no DoS concern inside one program run).
#[derive(Default, Clone, Copy)]
pub struct FnvHasher(u64);

impl std::hash::Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 { 0xcbf29ce484222325 } else { self.0 };
        for b in bytes {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
}

pub type FnvBuild = std::hash::BuildHasherDefault<FnvHasher>;

/// A variable binding.
#[derive(Clone)]
pub struct Binding {
    pub mutable: bool,
    pub value: Value,
    pub initialized: bool,
    /// A session's top-level binding (`codemode_repl`): the value lives in a cell that every cell's scope and every
    /// closure over it share, and `value`/`initialized` are unused.
    pub cell: Option<Rc<SessionCell>>,
}

/// What a session cell holds.
#[derive(Clone)]
pub enum CellValue {
    /// Declared and not set yet (TDZ).
    Hole,
    Value(Value),
    /// Written to the session's store; reading it loads its island back.
    Unloaded(Rc<crate::session::Island>),
}

/// The storage of one top-level binding of a session.
pub struct SessionCell {
    pub value: RefCell<CellValue>,
    /// The cell run that declared it and has not set it yet (0 once set).
    pub owner: Cell<u32>,
    /// The latest cell that read or wrote it as it ran (psychoscript 0.16.0's `Cell.used`); 0 again after a restore.
    pub used: Cell<u32>,
}

impl SessionCell {
    pub fn new(value: CellValue, owner: u32) -> Rc<SessionCell> {
        Rc::new(SessionCell { value: RefCell::new(value), owner: Cell::new(owner), used: Cell::new(0) })
    }
    pub fn loaded(&self) -> Option<Value> {
        match &*self.value.borrow() {
            CellValue::Value(v) => Some(v.clone()),
            _ => None,
        }
    }
    pub fn is_hole(&self) -> bool {
        matches!(&*self.value.borrow(), CellValue::Hole)
    }
}

/// A session cell's source: functions defined by it cut their text from it, and snapshots name them by it.
pub struct CellSource {
    pub id: u32,
    pub code: String,
    pub text: crate::ast::Utf16,
    pub program: Rc<crate::ast::Program>,
}

/// One lexical scope and its parent chain.
pub struct Scope {
    pub vars: RefCell<HashMap<Rc<str>, Binding, FnvBuild>>,
    pub parent: Option<Env>,
    /// Set on a session cell's top-level scope.
    pub source: Option<Rc<CellSource>>,
}

pub type Env = Rc<Scope>;

thread_local! {
    static ENVS: RefCell<Vec<std::rc::Weak<Scope>>> = const { RefCell::new(Vec::new()) };
    static CURRENT: RefCell<Option<Rt>> = const { RefCell::new(None) };
}

pub fn new_env(parent: Option<&Env>) -> Env {
    new_scope(parent, None)
}

/// A session cell's top-level scope, which knows the cell's source.
pub fn new_cell_env(parent: Option<&Env>, source: Rc<CellSource>) -> Env {
    new_scope(parent, Some(source))
}

fn new_scope(parent: Option<&Env>, source: Option<Rc<CellSource>>) -> Env {
    let env = Rc::new(Scope { vars: RefCell::new(HashMap::default()), parent: parent.cloned(), source });
    ENVS.with(|e| {
        let mut e = e.borrow_mut();
        e.push(Rc::downgrade(&env));
        if e.len() % 4096 == 0 {
            e.retain(|w| w.strong_count() > 0);
        }
    });
    env
}

/// Clears every scope created on this thread so closure cycles are released.
pub fn teardown_envs() {
    let envs = ENVS.with(|e| std::mem::take(&mut *e.borrow_mut()));
    for weak in envs {
        if let Some(env) = weak.upgrade() {
            let vars = std::mem::take(&mut *env.vars.borrow_mut());
            drop(vars);
        }
    }
}

/// The text functions created in `env` were cut from: their session cell's, or the program's.
pub fn source_text(rt: &Interp, env: Option<&Env>) -> crate::ast::Utf16 {
    match env.and_then(|e| e.cell_source()) {
        Some(source) => source.text.clone(),
        None => rt.source.clone(),
    }
}

impl Scope {
    /// The session cell whose top-level scope this is or encloses.
    pub fn cell_source(self: &Rc<Self>) -> Option<Rc<CellSource>> {
        let mut current = Some(self.clone());
        while let Some(scope) = current {
            if let Some(source) = &scope.source {
                return Some(source.clone());
            }
            current = scope.parent.clone();
        }
        None
    }
    pub fn lookup(self: &Rc<Self>, name: &str) -> Option<Env> {
        let mut current = Some(self.clone());
        while let Some(scope) = current {
            if scope.vars.borrow().contains_key(name) {
                return Some(scope);
            }
            current = scope.parent.clone();
        }
        None
    }
    pub fn has_own(&self, name: &str) -> bool {
        self.vars.borrow().contains_key(name)
    }
    pub fn set_binding(&self, name: Rc<str>, binding: Binding) {
        self.vars.borrow_mut().insert(name, binding);
    }
}

/// Interrupt state shared with the host thread: a deadline and a cancellation flag.
pub struct Interrupt {
    /// A session switches these to the running cell's.
    pub deadline: Cell<Option<Instant>>,
    pub cancelled: RefCell<Arc<AtomicBool>>,
    pub counter: Cell<u32>,
    pub fired: Cell<bool>,
}

impl Interrupt {
    pub fn check(&self) -> JsResult<()> {
        if self.fired.get() {
            return Err(Thrown::Interrupt);
        }
        let n = self.counter.get().wrapping_add(1);
        self.counter.set(n);
        if n % 256 == 0 {
            let expired = self.deadline.get().map(|d| Instant::now() >= d).unwrap_or(false);
            if expired || self.cancelled.borrow().load(Ordering::Relaxed) {
                self.fired.set(true);
                return Err(Thrown::Interrupt);
            }
        }
        Ok(())
    }
}

/// One program execution: the tool bridge, promise registry, captured logs, and the global scope built once.
pub struct Interp {
    pub builtins: Builtins,
    pub runner: runner::Runner,
    pub tools: ToolRuntime,
    pub logs: RefCell<Vec<String>>,
    /// Template objects by site: a tag sees the same `strings` array every time its literal is evaluated.
    pub templates: RefCell<HashMap<usize, Obj>>,
    pub global: RefCell<Option<Env>>,
    pub interrupt: Interrupt,
    pub extensions: Vec<Arc<dyn crate::host::Extension>>,
    /// `var` names per function body (memoized by body address).
    pub var_names: RefCell<HashMap<usize, Rc<Vec<Rc<str>>>>>,
    /// Whether a function reads `arguments` (memoized by function address).
    pub arguments_use: RefCell<HashMap<usize, bool>>,
    /// Loaded modules by Node module name (`import`, `require`).
    pub modules: RefCell<HashMap<String, Value>>,
    /// Module namespaces (`import * as`, `import()`) by Node module name.
    pub namespaces: RefCell<HashMap<String, Obj>>,
    /// The host function behind each program function made for a function inside a host result, by the program
    /// function's address (held, so the address stays its own), so passing it back hands the host its own function.
    pub hosted: RefCell<HashMap<usize, (Obj, Arc<dyn crate::host::HostFunction>)>>,
    /// The tags `Object.prototype.toString` reports for intrinsics JS gives a `Symbol.toStringTag` (2.4.3): the
    /// object, its tag, and whether objects inheriting from it report it too.
    pub tags: RefCell<Vec<(Obj, &'static str, bool)>>,
    /// What `console.count`, `group` and `time` remember between calls (2.4.3).
    pub console: RefCell<crate::stdlib::console::ConsoleState>,
    /// The program's text in UTF-16, which `Function.prototype.toString` cuts a function's source from (2.4.5).
    pub source: crate::ast::Utf16,
    /// The program was parsed as TypeScript (2.6.4): a method's source then also leaves out TypeScript modifiers.
    pub typescript: bool,
    /// ArrayBuffers cross to and from extensions as ArrayBuffers (2.6.4), not as Uint8Arrays.
    pub preserve_array_buffers: bool,
    /// The built-in `Array.prototype.toString` and `join` (2.4.5): while an array still reaches both, its text is made
    /// natively, counting toward the string limit as it goes.
    pub array_text: RefCell<Option<(Obj, Obj)>>,
    /// The persistent session this runtime serves (`codemode_repl`), if any.
    pub session: Option<Rc<crate::session::Shared>>,
    /// What each bound function binds (target, `this`, arguments), by its address, so a session snapshot keeps it.
    pub bound: RefCell<HashMap<usize, BoundParts>>,
    /// What each run (tag 0) or session cell (its tag) records for resume by replay, when it records.
    pub recorders: RefCell<HashMap<u32, Arc<crate::replay::Recorder>>>,
}

/// A bound function's target, `this` and leading arguments.
pub type BoundParts = Rc<RefCell<(Value, Value, Vec<Value>)>>;

/// The callable of a bound function over `parts` (registered by `bind` and when a snapshot restores one).
pub fn bound_native(parts: BoundParts) -> function::NativeFn {
    function::NativeFn {
        call: Rc::new(move |rt, site, _, rest| {
            let (target, this_arg, mut all) = parts.borrow().clone();
            let rt = rt.clone();
            all.extend(rest);
            function::NResult::future(async move { eval::call_value(&rt, &target, this_arg, all, site).await })
        }),
        construct: None,
        callback: true,
    }
}

pub type Rt = Rc<Interp>;

/// The runtime of the current interpreter thread.
pub fn rt() -> Rt {
    CURRENT.with(|c| c.borrow().clone().expect("no interpreter runtime on this thread"))
}

/// The runtime of the current interpreter thread, if one is running.
pub fn current_rt() -> Option<Rt> {
    CURRENT.with(|c| c.borrow().clone())
}

pub fn set_rt(rt: Option<Rt>) {
    CURRENT.with(|c| *c.borrow_mut() = rt);
}

/// `typeof` with tool references (`function` when callable).
pub fn typeof_value(value: &Value) -> &'static str {
    value.js_typeof()
}

/// How diagnostics refer to a value.
pub fn describe_value(value: &Value) -> String {
    match value {
        Value::Undefined => "undefined".into(),
        Value::Null => "null".into(),
        Value::Object(o) => o.describe(),
        Value::Tool(_) => "a namespace reference".into(),
        other => format!("a {}", other.js_typeof()),
    }
}

/// ToPropertyKey on a primitive (or an opaque value, which keeps its built-in string form).
pub fn js_str(s: &str) -> JsStr {
    JsStr::from(s)
}
