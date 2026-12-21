//! Persistent sessions (`codemode_repl`, upstream 2.6.4 `runtime.experimental.session`, psychoscript 0.20.0's
//! `CellSession`): programs run as cells of one session, and what a cell declares at its top level persists for the
//! cells after it. Cells are TypeScript, as every 2.6.4 program is. Each session has a global object of its own, the
//! `const` binding `globalThis` made before its first cell: a name nothing declares reads, `typeof`s and assigns that
//! object's own data properties.
//!
//! A session owns one interpreter thread and its heap. Each top-level binding lives in a [`SessionCell`] that every
//! cell's scope links and every closure over it shares: `let`, `const` and `class` redeclared allocate a fresh cell (so
//! earlier closures keep theirs), `var` and `function` share the live one. Cells may run concurrently on the one
//! session: they interleave at `await`, and the jobs, host calls, promises and logs of each are its own (a tag on each).
//!
//! The host calls [`CodeMode::session`] (or [`CodeMode::restore_session`]) and then [`Session::eval`] per cell,
//! [`Session::bindings`], [`Session::save`] (or [`Session::save_snapshot`], which also lists the store keys the
//! snapshot refers to), [`Session::trim`] and [`Session::unload`].

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value as Json;

use crate::ast::{Program, Stmt, VarKind};
use crate::codemode::{CodeMode, ExecResult, ToolCall};
use crate::interp::errors::{
    locate, reference_error_at, type_error_at, unlocated_error, Diagnostic, DiagnosticKind, ErrorType, JsResult, Thrown,
};
use crate::interp::eval::Frame;
use crate::interp::globals::normalize_error;
use crate::interp::runner::{set_tag, tag, Cancel, External, Resolving};
use crate::interp::{new_cell_env, Binding, CellSource, CellValue, Env, Rt, SessionCell, Site};
use crate::object::ObjKind;
use crate::value::Value;

/// How a host call still running when its cell ended settles (upstream's text, a host failure without a location).
pub const CANCELLED_CALL: &str = "Error: Host call was cancelled when the previous cell ended.";

/// Where a session writes the bindings it unloads (upstream `SessionStore`): `put` keeps the bytes and returns a
/// non-empty key, `get` gives them back.
pub trait SessionStore: Send + Sync + 'static {
    fn put(&self, bytes: Vec<u8>) -> BoxFuture<'static, Result<String, String>>;
    fn get(&self, key: &str) -> BoxFuture<'static, Result<Vec<u8>, String>>;
}

/// Options for a new session (`runtime.experimental.session(bindings, { runId, store })`).
#[derive(Clone, Default)]
pub struct SessionOptions {
    /// Read-only JSON values every cell sees as globals (shadowable by declarations).
    pub bindings: Vec<(String, Json)>,
    /// The run id of cells that give none (a random UUID per cell otherwise).
    pub run_id: Option<String>,
    /// Where `unload` writes bindings.
    pub store: Option<Arc<dyn SessionStore>>,
    /// A session without a global object of its own, as 2.5.1's were (psychoscript without `globalObject`): only for
    /// making the snapshots older builds saved, which a restore adopts the `globalThis` of.
    #[doc(hidden)]
    pub plain: bool,
}

/// Options for one cell (`session.eval(code, bindings, { runId })`).
#[derive(Clone, Default)]
pub struct CellOptions {
    /// Read-only JSON values this cell (and closures it calls) sees as globals while it runs.
    pub bindings: Vec<(String, Json)>,
    /// Its host calls' keys are `<runId>:<seq>`.
    pub run_id: Option<String>,
    /// What the cell records (and replays first) for resume by replay.
    pub recorder: Option<Arc<crate::replay::Recorder>>,
}

/// One persistent binding as `session.bindings()` describes it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingInfo {
    pub name: String,
    pub kind: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub size_hint: f64,
    pub preview: String,
    pub cell_id: String,
    pub last_cell: u32,
    /// The latest cell that read or wrote it as it ran: `typeof` and writes through closures of earlier cells count,
    /// code that never ran doesn't (psychoscript 0.16.0's `lastUsedCell`).
    pub last_used_cell: u32,
    pub loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_key: Option<String>,
}

/// What `session.trim(options)` unloads (psychoscript 0.16.0's `TrimOptions`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrimOptions {
    /// Unload a group only when none of its bindings was used in this many of the latest cells (default 1).
    pub idle_cells: Option<i64>,
    /// Keep groups estimated at fewer encoded bytes than this (default 16 KiB).
    pub min_bytes: Option<f64>,
    /// Unload every group that can be, used or not and whatever its size.
    pub all: bool,
}

/// A group of bindings `trim` wrote to the store, with the size of what it wrote (ocd's own encoding).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TrimGroup {
    pub names: Vec<String>,
    pub bytes: usize,
}

/// A group `trim` kept because it shares state with bindings still in use (`sharedWith`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrimSkip {
    pub names: Vec<String>,
    pub shared_with: Vec<String>,
}

/// What `session.trim(options)` did (psychoscript 0.16.0's `TrimResult`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TrimResult {
    pub unloaded: Vec<TrimGroup>,
    pub skipped: Vec<TrimSkip>,
    /// How many unloaded groups were loaded back from the store since the last `trim`.
    pub reloads: u32,
}

/// A saved session: the bytes `CodeMode::restore_session` takes, and every store key they refer to (upstream's
/// `header.session.storeKeys`), islands only an orphaned or redeclared cell still holds included. A host keeping the
/// store's blobs keeps these.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedSession {
    pub bytes: Vec<u8>,
    pub store_keys: Vec<String>,
}

/// What `session.unload(names?)` did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct UnloadResult {
    pub unloaded: Vec<String>,
    pub skipped: Vec<String>,
    pub keys: Vec<String>,
}

/// A failure of `save`, `unload` or `restore`, with upstream's message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SessionError(pub String);

// ---------------------------------------------------------------------------------------------------------------
// The handle

enum Command {
    Eval { code: String, options: CellOptions, cancelled: Arc<AtomicBool>, reply: tokio::sync::oneshot::Sender<ExecResult> },
    Save { max_bytes: Option<usize>, reply: tokio::sync::oneshot::Sender<Result<SavedSession, SessionError>> },
    Unload { names: Option<Vec<String>>, reply: tokio::sync::oneshot::Sender<Result<UnloadResult, SessionError>> },
    Trim { options: TrimOptions, reply: tokio::sync::oneshot::Sender<Result<TrimResult, SessionError>> },
    Shutdown,
}

/// The commands waiting for the session thread, and how to wake it.
pub(crate) struct Commands {
    queue: Mutex<VecDeque<Command>>,
    external: Arc<External>,
}

impl Commands {
    fn send(&self, command: Command) {
        self.queue.lock().unwrap().push_back(command);
        self.external.wake();
    }
}

struct Handle {
    commands: Arc<Commands>,
    published: Arc<Mutex<Vec<BindingInfo>>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.commands.send(Command::Shutdown);
    }
}

/// A persistent session: cells evaluated one after another (or concurrently) share their top-level bindings.
/// Cloning shares the session; it ends when the last clone is dropped.
#[derive(Clone)]
pub struct Session {
    inner: Arc<Handle>,
}

struct CancelOnDrop(Arc<AtomicBool>, Arc<Commands>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        self.1.external.wake();
    }
}

fn empty(code: &str) -> bool {
    code.trim_matches(|c: char| (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16)).is_empty()
}

fn failure(kind: DiagnosticKind, message: impl Into<String>) -> ExecResult {
    ExecResult::Failure { error: Diagnostic::new(kind, message), logs: None, truncated: false, tool_calls: Vec::new() }
}

impl Session {
    /// Runs one cell (`session.eval`). Dropping the future interrupts the cell.
    pub async fn eval(&self, code: &str, options: CellOptions) -> ExecResult {
        if empty(code) {
            return failure(DiagnosticKind::ParseError, "Code cannot be empty.");
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = CancelOnDrop(cancelled.clone(), self.inner.commands.clone());
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.inner.commands.send(Command::Eval { code: code.to_string(), options, cancelled, reply });
        let result = rx
            .await
            .unwrap_or_else(|_| failure(DiagnosticKind::ExecutionFailure, "The interpreter thread stopped unexpectedly."));
        std::mem::forget(guard);
        result
    }

    /// The persistent bindings, in declaration order (`session.bindings()`). Never loads an unloaded binding.
    pub fn bindings(&self) -> Vec<BindingInfo> {
        self.inner.published.lock().unwrap().clone()
    }

    /// The session's state as bytes `CodeMode::restore_session` takes back (`session.save({ maxBytes })`); only
    /// while no cell runs.
    pub async fn save(&self, max_bytes: Option<usize>) -> Result<Vec<u8>, SessionError> {
        self.save_snapshot(max_bytes).await.map(|saved| saved.bytes)
    }

    /// [`Session::save`], with the store keys the snapshot refers to (`header.session.storeKeys`).
    pub async fn save_snapshot(&self, max_bytes: Option<usize>) -> Result<SavedSession, SessionError> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.inner.commands.send(Command::Save { max_bytes, reply });
        rx.await.unwrap_or_else(|_| Err(SessionError("The interpreter thread stopped unexpectedly.".into())))
    }

    /// Writes the idle groups of bindings to the session's store (`session.trim(options)`): those no cell used in the
    /// latest `idle_cells` cells, estimated at `min_bytes` or more. It does nothing when no binding went idle since the
    /// last call, and retries a group kept for sharing state with a used binding once that binding goes idle too.
    pub async fn trim(&self, options: TrimOptions) -> Result<TrimResult, SessionError> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.inner.commands.send(Command::Trim { options, reply });
        rx.await.unwrap_or_else(|_| Err(SessionError("The interpreter thread stopped unexpectedly.".into())))
    }

    /// Writes the named bindings (all when `None`) to the session's store and frees them until a cell reads them
    /// again (`session.unload(names?)`).
    pub async fn unload(&self, names: Option<Vec<String>>) -> Result<UnloadResult, SessionError> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.inner.commands.send(Command::Unload { names, reply });
        rx.await.unwrap_or_else(|_| Err(SessionError("The interpreter thread stopped unexpectedly.".into())))
    }
}

/// The run id of the cell running on this thread, when a session's host function or hook is called from a cell (the
/// host side of a call made in a session runs synchronously on the interpreter thread, so a host serving several cells
/// at once routes it by this). `None` outside a session's interpreter thread.
pub fn current_run_id() -> Option<String> {
    let rt = crate::interp::current_rt()?;
    rt.session.as_ref()?;
    let id = rt.tools.run_id.borrow().as_deref().map(str::to_string);
    id
}

/// Interpreter threads get a large stack: evaluation recursion is deep.
const STACK_SIZE: usize = 1 << 30;

impl CodeMode {
    /// Starts a persistent session over this runtime (upstream `runtime.experimental.session`).
    pub fn session(&self, options: SessionOptions) -> Session {
        self.try_session(options).unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`CodeMode::session`], refusing to start when the session's global object can't be bound: an extension global
    /// or a session binding is named `globalThis` (2.6.4).
    pub fn try_session(&self, options: SessionOptions) -> Result<Session, SessionError> {
        start(self.clone(), options, None)
    }

    /// A session from bytes [`Session::save`] gave (upstream `runtime.experimental.restore`): its bindings, cells
    /// and heap, re-bound to this runtime's host globals. Bytes another build of ocd saved are refused.
    pub fn restore_session(&self, snapshot: &[u8], options: SessionOptions) -> Result<Session, SessionError> {
        let decoded = crate::snapshot::Snapshot::decode(snapshot)?;
        start(self.clone(), options, Some(decoded))
    }
}

fn start(codemode: CodeMode, options: SessionOptions, snapshot: Option<crate::snapshot::Snapshot>) -> Result<Session, SessionError> {
    let external = Arc::new(External::default());
    let commands = Arc::new(Commands { queue: Mutex::new(VecDeque::new()), external: external.clone() });
    let published = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), SessionError>>();
    let handle = tokio::runtime::Handle::try_current().ok();
    let (thread_commands, thread_published) = (commands.clone(), published.clone());
    std::thread::Builder::new()
        .name("codemode-session".into())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let _enter = handle.as_ref().map(|h| h.enter());
            let driver = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Driver::new(codemode, options, external, thread_commands.clone(), thread_published, snapshot)
            }));
            let mut driver = match driver {
                Ok(Ok(driver)) => {
                    let _ = ready_tx.send(Ok(()));
                    driver
                }
                Ok(Err(e)) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
                Err(_) => {
                    let _ = ready_tx.send(Err(SessionError("The interpreter failed unexpectedly.".into())));
                    return;
                }
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.run()));
            driver.teardown();
        })
        .map_err(|_| SessionError("Unable to start the interpreter thread.".into()))?;
    ready_rx.recv().unwrap_or_else(|_| Err(SessionError("The interpreter failed unexpectedly.".into())))?;
    Ok(Session { inner: Arc::new(Handle { commands, published }) })
}

// ---------------------------------------------------------------------------------------------------------------
// Session state the interpreter sees

/// How a top-level binding was declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Let,
    Const,
    Var,
    Function,
    Class,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Let => "let",
            Kind::Const => "const",
            Kind::Var => "var",
            Kind::Function => "function",
            Kind::Class => "class",
        }
    }
    pub fn from_name(name: &str) -> Option<Kind> {
        Some(match name {
            "let" => Kind::Let,
            "const" => Kind::Const,
            "var" => Kind::Var,
            "function" => Kind::Function,
            "class" => Kind::Class,
            _ => return None,
        })
    }
    fn lexical(self) -> bool {
        matches!(self, Kind::Let | Kind::Const | Kind::Class)
    }
}

/// One persistent binding.
#[derive(Clone)]
pub struct Entry {
    pub kind: Kind,
    pub cell: Rc<SessionCell>,
    /// The number of the cell that declared it (`cell-N`).
    pub cell_id: u32,
    /// The last cell that referred to it.
    pub last_cell: u32,
    /// The last use a save recorded (or the declaring cell); its cell's `used` may be later.
    pub last_used: u32,
}

impl Entry {
    /// The latest cell that used it (psychoscript 0.16.0's `lastUsed`).
    pub fn last_used(&self) -> u32 {
        self.last_used.max(self.cell.used.get())
    }
}

/// What `bindings()` shows of a value.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub type_: String,
    pub size_hint: f64,
    pub preview: String,
}

/// Bindings written to the store together: they share objects.
pub struct Island {
    pub key: String,
    pub names: Vec<Rc<str>>,
    /// The cells of `names`, which loading the island fills.
    pub cells: Vec<Rc<SessionCell>>,
    /// Each binding's summary when it was unloaded.
    pub summaries: Vec<Summary>,
    /// What the stored bytes refer to outside the island (session cells, cell scopes, built-ins), by index.
    pub externs: Vec<crate::snapshot::Extern>,
    /// When the island holds the session's global object: its own string keys, so a bare name it doesn't have
    /// resolves without loading it (psychoscript 0.20.0's `globalKeys`, `Vm.mayHaveGlobal`).
    pub global_keys: Option<HashSet<String>>,
}

/// The session state the interpreter reads: the persistent bindings and which cells run.
pub struct Shared {
    pub bindings: RefCell<IndexMap<Rc<str>, Entry>>,
    /// Cells of declarations rolled back, reused by the next declaration of their name (earlier closures hold them).
    pub orphans: RefCell<Vec<(Rc<str>, Kind, Rc<SessionCell>)>>,
    /// The cells running, by tag (their number).
    pub live: RefCell<std::collections::BTreeSet<u32>>,
    pub store: Option<Arc<dyn SessionStore>>,
    /// Set when a binding was loaded back, so `bindings()` is published again.
    pub changed: Cell<bool>,
    /// Cell numbers given so far.
    pub counter: Cell<u32>,
    /// Every cell's source, by number (functions refer to theirs).
    pub sources: RefCell<BTreeMap<u32, Rc<CellSource>>>,
    /// The function and class nodes of each source, parsed again when a snapshot or an island refers to them.
    pub nodes: RefCell<std::collections::HashMap<u32, Rc<crate::snapshot::Nodes>>>,
    /// Islands loaded back since the last `trim`.
    pub reloads: Cell<u32>,
    /// The cell of the binding that holds the session's global object (`globalThis`, psychoscript 0.20.0's
    /// `globalCell`): bare names nothing declares reach its own data properties. `None` in a plain session.
    pub global: RefCell<Option<Rc<SessionCell>>>,
}

/// The rejection of a host call whose cell ended.
pub fn cancel_call(rt: &Rt, resolving: &Resolving) -> Option<Cancel> {
    rt.session.as_ref()?;
    let resolving = resolving.clone();
    Some(Box::new(move || {
        let rt = crate::interp::rt();
        resolving.reject(&rt, unlocated_error(ErrorType::Error, CANCELLED_CALL));
    }))
}

fn tdz(rt: &Rt, name: &str, cell: &SessionCell, node: crate::ast::Loc) -> Thrown {
    let owner = cell.owner.get();
    let other = owner != 0
        && owner != tag()
        && rt.session.as_ref().is_some_and(|s| s.live.borrow().contains(&owner));
    let message = if other {
        format!("Cannot access '{name}' before initialization: another running cell declared it and has not set it yet.")
    } else {
        format!("Cannot access '{name}' before initialization.")
    };
    reference_error_at(message, node)
}

/// Marks a session binding used by the cell running now (psychoscript 0.16.0 stamps `Cell.used` on every read and
/// write of a binding as it runs). A new stamp shows in `bindings()` once the session next publishes them.
fn stamp(rt: &Rt, cell: &SessionCell) {
    let current = tag();
    if cell.used.get() < current {
        cell.used.set(current);
        if let Some(shared) = &rt.session {
            shared.changed.set(true);
        }
    }
}

/// Reads a session binding: a hole is in its TDZ, an unloaded one is loaded back first.
pub fn read(rt: &Rt, name: &str, cell: &Rc<SessionCell>, node: crate::ast::Loc) -> JsResult<Value> {
    loop {
        let current = cell.value.borrow().clone();
        match current {
            CellValue::Value(v) => {
                stamp(rt, cell);
                return Ok(v);
            }
            CellValue::Hole => return Err(tdz(rt, name, cell, node)),
            CellValue::Unloaded(island) => crate::snapshot::fault(rt, &island).map_err(|e| locate(e, Some(node)))?,
        }
    }
}

/// Assigns a session binding. A binding unloaded alone is replaced without loading it; one unloaded with others is
/// loaded first, so they stay consistent.
pub fn write(rt: &Rt, name: &str, cell: &Rc<SessionCell>, mutable: bool, value: Value, node: crate::ast::Loc) -> JsResult<Value> {
    loop {
        let current = cell.value.borrow().clone();
        match current {
            CellValue::Hole => return Err(tdz(rt, name, cell, node)),
            _ if !mutable => return Err(type_error_at(format!("Cannot assign to constant '{name}'."), node)),
            CellValue::Unloaded(island) if island.names.len() > 1 => {
                crate::snapshot::fault(rt, &island).map_err(|e| locate(e, Some(node)))?
            }
            _ => {
                stamp(rt, cell);
                *cell.value.borrow_mut() = CellValue::Value(value.clone());
                if let Some(shared) = &rt.session {
                    shared.changed.set(true);
                }
                return Ok(value);
            }
        }
    }
}

/// A `let`, `const` or `class` declaration setting its cell.
pub fn initialize(rt: &Rt, name: &str, cell: &Rc<SessionCell>, value: Value, node: crate::ast::Loc) -> JsResult<()> {
    if !cell.is_hole() {
        return Err(type_error_at(format!("Identifier '{name}' has not been reserved for initialization."), node));
    }
    stamp(rt, cell);
    *cell.value.borrow_mut() = CellValue::Value(value);
    cell.owner.set(0);
    Ok(())
}

/// A hoisted function declaration setting its cell.
pub fn set_function(rt: &Rt, cell: &Rc<SessionCell>, value: Value) {
    stamp(rt, cell);
    *cell.value.borrow_mut() = CellValue::Value(value);
    cell.owner.set(0);
}

/// A name a closure reads that its cell's scope did not have: one a later cell declared (reads and `typeof` only).
pub fn late_read(rt: &Rt, name: &str, node: crate::ast::Loc) -> JsResult<Option<Value>> {
    let Some(shared) = &rt.session else { return Ok(None) };
    let cell = shared.bindings.borrow().get(name).map(|e| e.cell.clone());
    match cell {
        Some(cell) => read(rt, name, &cell, node).map(Some),
        None => Ok(None),
    }
}

/// Whether `name` is a persistent binding (for `typeof` of a name the scope lacks).
pub fn late_declared(rt: &Rt, name: &str) -> bool {
    rt.session.as_ref().is_some_and(|s| s.bindings.borrow().contains_key(name))
}

// ---------------------------------------------------------------------------------------------------------------
// The global object

/// The name of a session's global object (2.6.4's `globalObject: { name: "globalThis" }`).
pub const GLOBAL_OBJECT: &str = "globalThis";

/// Whether `value` can be a global object: an ordinary object (psychoscript's `isPlainObject`).
pub fn plain_object(value: &Value) -> bool {
    matches!(value, Value::Object(o) if matches!(o.kind(), ObjKind::Ordinary))
}

/// The refusal of a binding that can't hold the global object.
pub fn not_plain_global() -> String {
    format!("The session's '{GLOBAL_OBJECT}' binding can't be the global object: it isn't a plain object.")
}

fn global_accessor(name: &str, node: crate::ast::Loc) -> Thrown {
    type_error_at(
        format!("'{name}' is an accessor property of {GLOBAL_OBJECT}; use {GLOBAL_OBJECT}.{name} to reach it."),
        node,
    )
}

/// Whether the global object may have own property `name`, so a miss never loads it: an unloaded one answers from the
/// keys recorded when it was unloaded (`Vm.mayHaveGlobal`).
fn may_have_global(cell: &SessionCell, name: &str) -> bool {
    match &*cell.value.borrow() {
        CellValue::Unloaded(island) => island.global_keys.as_ref().is_none_or(|keys| keys.contains(name)),
        _ => true,
    }
}

/// The global object, loaded back first when unloaded (`Vm.globalTarget`). Looking in it isn't a use of its binding.
fn global_target(rt: &Rt, cell: &SessionCell, node: crate::ast::Loc) -> JsResult<crate::object::Obj> {
    loop {
        let current = cell.value.borrow().clone();
        match current {
            CellValue::Value(Value::Object(o)) if matches!(o.kind(), ObjKind::Ordinary) => return Ok(o),
            CellValue::Unloaded(island) => crate::snapshot::fault(rt, &island).map_err(|e| locate(e, Some(node)))?,
            _ => return Err(type_error_at(format!("The global object '{GLOBAL_OBJECT}' isn't a plain object."), node)),
        }
    }
}

/// The session's global object's cell, when a bare `name` may be one of its properties.
fn global_cell(rt: &Rt, name: &str) -> Option<Rc<SessionCell>> {
    let shared = rt.session.as_ref()?;
    let cell = shared.global.borrow().clone()?;
    may_have_global(&cell, name).then_some(cell)
}

/// A read (or `typeof`) of a name no scope declares: an own data property of the session's global object (`None` when
/// it has none). Finding it is a use of the global object's binding; an accessor is refused, as running it would run
/// program code in the middle of a name lookup.
pub fn global_read(rt: &Rt, name: &str, node: crate::ast::Loc) -> JsResult<Option<Value>> {
    let Some(cell) = global_cell(rt, name) else { return Ok(None) };
    let target = global_target(rt, &cell, node)?;
    let Some(slot) = crate::object::own(&target, &crate::value::PropKey::str(name)) else { return Ok(None) };
    stamp(rt, &cell);
    match slot {
        crate::object::Slot::Data { value, .. } => Ok(Some(value)),
        crate::object::Slot::Accessor { .. } => Err(global_accessor(name, node)),
    }
}

/// An assignment to a name no scope declares: the session's global object, when it has that own property (`None`
/// otherwise; nothing creates one). An accessor is refused; `Some(target)` is the object to assign the data property on.
pub fn global_write_target(rt: &Rt, name: &str, node: crate::ast::Loc) -> JsResult<Option<crate::object::Obj>> {
    if late_declared(rt, name) {
        return Ok(None);
    }
    let Some(cell) = global_cell(rt, name) else { return Ok(None) };
    let target = global_target(rt, &cell, node)?;
    let Some(slot) = crate::object::own(&target, &crate::value::PropKey::str(name)) else { return Ok(None) };
    stamp(rt, &cell);
    match slot {
        crate::object::Slot::Data { .. } => Ok(Some(target)),
        crate::object::Slot::Accessor { .. } => Err(global_accessor(name, node)),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Summaries

fn object_tag(o: &crate::object::Obj) -> &'static str {
    match o.kind() {
        ObjKind::Ordinary => "Object",
        ObjKind::Array(_) => "Array",
        ObjKind::Error(..) => "Error",
        ObjKind::Function(_) => "Function",
        ObjKind::Arguments => "Arguments",
        ObjKind::Promise(_) => "Promise",
        ObjKind::Generator(_) => "Generator",
        ObjKind::Iterator(_) => "Iterator",
        ObjKind::Date(_) => "Date",
        ObjKind::RegExp(_) => "RegExp",
        ObjKind::Map(_) => "Map",
        ObjKind::Set(_) => "Set",
        ObjKind::WeakMap(_) => "WeakMap",
        ObjKind::WeakSet(_) => "WeakSet",
        ObjKind::URLSearchParams(_) => "URLSearchParams",
        ObjKind::Headers(_) => "Headers",
        ObjKind::URL(_) => "URL",
        ObjKind::Bytes(b) => b.kind.name(),
        ObjKind::ArrayBuffer(_) => "ArrayBuffer",
        ObjKind::DataView(_) => "DataView",
    }
}

/// `type`, `sizeHint` and `preview` of a value (psychoscript's `summarize`).
pub fn summarize(value: &Value) -> Summary {
    let type_ = match value {
        Value::Null => "null".to_string(),
        other => other.js_typeof().to_string(),
    };
    let preview = match value {
        Value::String(s) => {
            let units = s.units();
            let shown = crate::value::JsStr::from_units(units[..units.len().min(80)].to_vec());
            let mut preview = String::new();
            crate::data::quote_units(shown.units(), &mut preview);
            if units.len() > 80 {
                preview.push('…');
            }
            preview
        }
        Value::BigInt(b) => {
            let limit = num_bigint::BigInt::from(1u8) << 64;
            if b.as_ref() < &limit && b.as_ref() > &-limit { format!("{b}n") } else { "[bigint]".into() }
        }
        Value::Object(o) => format!("[{}]", object_tag(o)),
        Value::Tool(_) => "[Function]".into(),
        other => crate::interp::coerce::coerce_to_string(other).to_rust(),
    };
    Summary { type_, size_hint: measure(value, Cost::Size), preview }
}

/// About how many bytes `value` takes in an unloaded group's encoding (psychoscript 0.16.0's `bytesOf`, which `trim`
/// compares with its `minBytes`).
pub fn bytes_of(value: &Value) -> f64 {
    measure(value, Cost::Bytes)
}

/// How many values `measure` counts, and how many entries of each object stand for all of them, so a huge graph costs
/// no more than a small one.
const SIZE_BUDGET: usize = 4096;
const SIZE_SAMPLE: usize = 64;

#[derive(Clone, Copy)]
enum Cost {
    /// `sizeHint`: a string's length and an object's own size.
    Size,
    /// `bytesOf`: what one value adds to its encoded record, not counting the values it refers to.
    Bytes,
}

/// An object's own size: elements, entries, bytes or properties.
fn own_size(o: &crate::object::Obj) -> usize {
    match o.kind() {
        ObjKind::Array(a) => a.borrow().items.len(),
        ObjKind::Map(m) | ObjKind::Set(m) => m.borrow().live,
        ObjKind::ArrayBuffer(m) => m.borrow().len(),
        ObjKind::DataView(d) => d.length,
        ObjKind::Bytes(b) => b.byte_length(),
        _ => o.0.props.borrow().len(),
    }
}

fn cost(item: &Value, size: usize, cost: Cost) -> f64 {
    let size = size as f64;
    match cost {
        Cost::Size => match item {
            Value::String(s) => s.units().len() as f64,
            Value::Object(_) => size,
            _ => 0.0,
        },
        Cost::Bytes => match item {
            Value::String(s) => s.units().len() as f64 + 3.0,
            Value::Number(n) => crate::number::to_string(*n).len() as f64 + 1.0,
            Value::Object(o) => match o.kind() {
                ObjKind::Array(_) => 120.0 + size,
                ObjKind::Map(_) => 200.0 + 2.0 * size,
                ObjKind::Set(_) => 200.0 + size,
                ObjKind::ArrayBuffer(_) | ObjKind::DataView(_) | ObjKind::Bytes(_) => 100.0 + (size * 4.0) / 3.0,
                _ => 70.0 + 4.0 * size,
            },
            _ => 5.0,
        },
    }
}

/// The first `limit` entries of an object, each as the values it holds: an element, a Map's key and value, a Set's
/// key, a data property's value (accessors are not run; an error's `stack` reads as the data property it is).
fn sample(o: &crate::object::Obj, limit: usize) -> Vec<Vec<Value>> {
    if matches!(o.kind(), ObjKind::Error(..)) {
        let _ = crate::object::own(o, &crate::value::PropKey::str("stack"));
    }
    match o.kind() {
        ObjKind::Array(a) => a.borrow().items.iter().take(limit).map(|v| vec![v.clone().unwrap_or_default()]).collect(),
        ObjKind::Map(m) => m.borrow().entries.iter().flatten().take(limit).map(|(k, v)| vec![k.clone(), v.clone()]).collect(),
        ObjKind::Set(m) => m.borrow().entries.iter().flatten().take(limit).map(|(k, _)| vec![k.clone()]).collect(),
        _ => o
            .0
            .props
            .borrow()
            .values()
            .filter_map(|slot| match slot {
                crate::object::Slot::Data { value, .. } => Some(vec![value.clone()]),
                _ => None,
            })
            .take(limit)
            .collect(),
    }
}

/// Sums `cost` over the value and what its elements, entries and data properties reach, breadth first, without
/// following prototypes or running getters (psychoscript 0.16.0's `measure`). An object's first 64 entries stand for
/// all of them, and counting stops after 4,096 values, so for a big graph the result is an estimate.
fn measure(value: &Value, kind: Cost) -> f64 {
    let mut seen: HashSet<usize> = HashSet::new();
    let mut queue: Vec<(Value, f64)> = vec![(value.clone(), 1.0)];
    let mut total = 0.0;
    let mut at = 0;
    while at < queue.len() && at < SIZE_BUDGET {
        let (item, weight) = queue[at].clone();
        at += 1;
        let Value::Object(o) = &item else {
            total += cost(&item, 0, kind) * weight;
            continue;
        };
        if !seen.insert(o.addr()) {
            continue;
        }
        let size = own_size(o);
        total += cost(&item, size, kind) * weight;
        let entries = sample(o, SIZE_SAMPLE);
        let scale = if entries.len() < SIZE_SAMPLE { weight } else { (weight * size as f64) / SIZE_SAMPLE as f64 };
        for entry in entries {
            for child in entry {
                if queue.len() < SIZE_BUDGET {
                    queue.push((child, scale));
                }
            }
        }
    }
    // `Math.round`: halves go up.
    let floor = total.floor();
    if total - floor >= 0.5 { floor + 1.0 } else { floor }
}

// ---------------------------------------------------------------------------------------------------------------
// The session thread

/// What a cell switches into the runtime while it runs.
#[derive(Default)]
struct Ctx {
    logs: Vec<String>,
    calls: Vec<String>,
    seq: u64,
    run_id: Option<Rc<str>>,
    deadline: Option<Instant>,
    cancelled: Arc<AtomicBool>,
    bindings: Vec<(Rc<str>, Value)>,
    shadowed: Vec<(Rc<str>, Option<Binding>)>,
}

/// One declaration a cell made, to roll back if the cell fails.
struct Decl {
    name: Rc<str>,
    kind: Kind,
    cell: Rc<SessionCell>,
    /// The entry it replaced.
    prev: Option<Entry>,
    /// A `var` or `function` sharing the live cell: the value it had.
    shared_value: Option<Option<Value>>,
}

type CellExit = Rc<RefCell<Option<JsResult<Json>>>>;

struct Live {
    ctx: Ctx,
    exit: CellExit,
    decls: Vec<Decl>,
    reply: Option<tokio::sync::oneshot::Sender<ExecResult>>,
    cancelled: Arc<AtomicBool>,
    deadline: Option<Instant>,
}

pub(crate) struct Driver {
    pub(crate) rt: Rt,
    pub(crate) shared: Rc<Shared>,
    pub(crate) global: Env,
    pub(crate) codemode: CodeMode,
    pub(crate) options: SessionOptions,
    /// What snapshots compare built-ins against (see `snapshot`).
    pub(crate) baseline: crate::snapshot::Baseline,
    cells: BTreeMap<u32, Live>,
    active: u32,
    idle: Ctx,
    commands: Arc<Commands>,
    published: Arc<Mutex<Vec<BindingInfo>>>,
    shutdown: bool,
    /// `trim`'s memory of each binding's last use when it last considered it.
    pub(crate) trimmed: HashMap<Rc<str>, u32>,
    /// The bindings that kept groups in at the last `trim` (it plans again once one of them goes idle).
    pub(crate) trim_pinners: HashSet<Rc<str>>,
}

fn uuid() -> String {
    let n: u128 = rand::random();
    let n = (n & !(0xf000u128 << 64) | (0x4000u128 << 64)) & !(0xc000u128 << 48) | (0x8000u128 << 48);
    let h = format!("{n:032x}");
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

impl Driver {
    fn new(
        codemode: CodeMode,
        options: SessionOptions,
        external: Arc<External>,
        commands: Arc<Commands>,
        published: Arc<Mutex<Vec<BindingInfo>>>,
        snapshot: Option<crate::snapshot::Snapshot>,
    ) -> Result<Driver, SessionError> {
        let shared = Rc::new(Shared {
            bindings: RefCell::new(IndexMap::new()),
            orphans: RefCell::new(Vec::new()),
            live: RefCell::new(Default::default()),
            store: options.store.clone(),
            changed: Cell::new(false),
            counter: Cell::new(0),
            sources: RefCell::new(BTreeMap::new()),
            nodes: RefCell::new(Default::default()),
            reloads: Cell::new(0),
            global: RefCell::new(None),
        });
        let rt = codemode.session_runtime(external, shared.clone());
        crate::interp::set_rt(Some(rt.clone()));
        let global = codemode
            .session_global(&rt, &options.bindings)
            .map_err(|d| SessionError(d.message))?;
        let baseline = crate::snapshot::Baseline::take(&rt, &global);
        let mut driver = Driver {
            rt,
            shared,
            global,
            codemode,
            options,
            baseline,
            cells: BTreeMap::new(),
            active: 0,
            idle: Ctx::default(),
            commands,
            published,
            shutdown: false,
            trimmed: HashMap::new(),
            trim_pinners: HashSet::new(),
        };
        match snapshot {
            Some(snapshot) => {
                let saved = crate::snapshot::restore(&mut driver, snapshot)?;
                driver.bind_global_object(Some(saved))?;
            }
            None => driver.bind_global_object(None)?,
        }
        driver.publish();
        Ok(driver)
    }

    /// Makes the session's global object its `const` binding `globalThis`, saved with the session (psychoscript
    /// 0.20.0's `bindGlobalObject`). A new session gets an empty one, made before any cell (`cell-0`). A restored
    /// session's binding of that name becomes it when it holds a plain object (2.5.1's seeded `const globalThis = {}`
    /// is adopted); one saved with the global object (`saved`) must have that binding, and only one saved without it
    /// gets a new object.
    fn bind_global_object(&mut self, saved: Option<bool>) -> Result<(), SessionError> {
        if self.options.plain {
            return Ok(());
        }
        let taken = self.host_names().iter().any(|name| name == GLOBAL_OBJECT)
            || self.options.bindings.iter().any(|(name, _)| name == GLOBAL_OBJECT);
        if taken {
            let message = format!("globalObject.name '{GLOBAL_OBJECT}' is already a global: a host global or a binding.");
            return Err(SessionError(if saved.is_some() { format!("RangeError: {message}") } else { message }));
        }
        let existing = self.shared.bindings.borrow().get(GLOBAL_OBJECT).cloned();
        let Some(existing) = existing else {
            if saved == Some(true) {
                return Err(SessionError(format!(
                    "This state was saved with the global object '{GLOBAL_OBJECT}', but has no binding of that name."
                )));
            }
            let object = crate::object::Obj::ordinary(&self.rt.builtins.object);
            let cell = SessionCell::new(CellValue::Value(Value::Object(object)), 0);
            let entry = Entry { kind: Kind::Const, cell: cell.clone(), cell_id: 0, last_cell: 0, last_used: 0 };
            self.shared.bindings.borrow_mut().insert(Rc::from(GLOBAL_OBJECT), entry);
            *self.shared.global.borrow_mut() = Some(cell);
            return Ok(());
        };
        let loaded = existing.cell.loaded();
        if loaded.is_some_and(|value| !plain_object(&value)) {
            return Err(SessionError(not_plain_global()));
        }
        if let Some(entry) = self.shared.bindings.borrow_mut().get_mut(GLOBAL_OBJECT) {
            entry.kind = Kind::Const;
        }
        *self.shared.global.borrow_mut() = Some(existing.cell);
        Ok(())
    }

    fn teardown(&mut self) {
        let rt = self.rt.clone();
        rt.runner.teardown();
        rt.hosted.borrow_mut().clear();
        rt.bound.borrow_mut().clear();
        self.cells.clear();
        self.shared.bindings.borrow_mut().clear();
        self.shared.orphans.borrow_mut().clear();
        self.shared.sources.borrow_mut().clear();
        self.shared.nodes.borrow_mut().clear();
        crate::interp::set_rt(None);
        crate::interp::teardown_envs();
        crate::object::clear_companions();
        crate::object::teardown_registry();
    }

    fn run(&mut self) {
        loop {
            self.take_commands();
            if self.shutdown && self.cells.is_empty() {
                return;
            }
            if let Some(t) = self.finishable() {
                self.finish(t);
                continue;
            }
            if let Some((t, job)) = self.rt.runner.next_job() {
                self.run_job(t, job);
                continue;
            }
            if let Some((t, job)) = self.rt.runner.next_settlement(&self.rt) {
                self.run_job(t, job);
                continue;
            }
            // A cell replaying its recording that can't take the settlement it names next went another way than
            // the run it replays.
            let stuck = self.rt.runner.stuck_replays(&self.rt);
            if !stuck.is_empty() {
                for t in stuck {
                    let recorder = self.rt.recorders.borrow_mut().remove(&t);
                    if let (Some(recorder), Some(cell)) = (recorder, self.cells.get(&t)) {
                        recorder.diverge("it stopped where the recorded run went on");
                        if cell.exit.borrow().is_none() {
                            let message = crate::replay::diverged_message(&recorder.diverged().unwrap_or_default());
                            *cell.exit.borrow_mut() = Some(Err(crate::interp::errors::tool_runtime_error(
                                DiagnosticKind::ExecutionFailure,
                                message,
                                Vec::new(),
                            )));
                        }
                    }
                }
                continue;
            }
            if self.check_deadlines() {
                continue;
            }
            if self.shared.changed.replace(false) {
                self.publish();
            }
            if self.cells.is_empty() {
                if self.rt.runner.host_busy() {
                    self.rt.runner.wait(None);
                } else {
                    self.rt.runner.sleep();
                }
                continue;
            }
            if self.rt.runner.host_busy() {
                let limit = self.cells.values().filter_map(|c| c.deadline).min();
                self.rt.runner.wait(limit);
                continue;
            }
            // Every running cell waits on what nothing can settle.
            let tags: Vec<u32> = self.cells.keys().copied().collect();
            for t in tags {
                let stalled = self.rt.runner.stalled(Some(t));
                let cell = self.cells.get(&t).unwrap();
                if cell.exit.borrow().is_none() {
                    *cell.exit.borrow_mut() = Some(Err(stalled));
                }
            }
        }
    }

    fn take_commands(&mut self) {
        loop {
            let command = self.commands.queue.lock().unwrap().pop_front();
            let Some(command) = command else { return };
            match command {
                Command::Shutdown => self.shutdown = true,
                Command::Eval { code, options, cancelled, reply } => self.start_cell(code, options, cancelled, reply),
                Command::Save { max_bytes, reply } => {
                    let result = if self.cells.is_empty() {
                        self.deactivate();
                        crate::snapshot::save(self, max_bytes)
                    } else {
                        Err(SessionError("The session can't be saved while a cell is running.".into()))
                    };
                    let _ = reply.send(result);
                }
                Command::Unload { names, reply } => {
                    let result = self.unloading().and_then(|()| crate::snapshot::unload(self, names));
                    self.publish();
                    let _ = reply.send(result);
                }
                Command::Trim { options, reply } => {
                    let result = self.unloading().and_then(|()| crate::snapshot::trim(self, &options));
                    self.publish();
                    let _ = reply.send(result);
                }
            }
        }
    }

    /// Whether bindings can be unloaded now (upstream's `whileUnloading`): a store, and no cell running.
    fn unloading(&mut self) -> Result<(), SessionError> {
        if self.shared.store.is_none() {
            return Err(SessionError("The session has no store configured for unloading bindings.".into()));
        }
        if !self.cells.is_empty() {
            return Err(SessionError("The session can't unload bindings while busy.".into()));
        }
        self.deactivate();
        Ok(())
    }

    // --- Contexts ---

    fn stash(&mut self, t: u32) {
        let rt = self.rt.clone();
        let ctx = match self.cells.get_mut(&t) {
            Some(live) => &mut live.ctx,
            None => &mut self.idle,
        };
        ctx.logs = std::mem::take(&mut *rt.logs.borrow_mut());
        ctx.calls = std::mem::take(&mut *rt.tools.calls.borrow_mut());
        ctx.seq = rt.tools.seq.get();
        ctx.run_id = rt.tools.run_id.borrow_mut().take();
        ctx.deadline = rt.interrupt.deadline.get();
        ctx.cancelled = rt.interrupt.cancelled.borrow().clone();
        for (name, previous) in ctx.shadowed.drain(..).rev() {
            let mut vars = self.global.vars.borrow_mut();
            match previous {
                Some(binding) => {
                    vars.insert(name, binding);
                }
                None => {
                    vars.remove(&name);
                }
            }
        }
        if !self.cells.contains_key(&t) {
            self.idle = Ctx::default();
        }
    }

    fn load(&mut self, t: u32) {
        let rt = self.rt.clone();
        let ctx = match self.cells.get_mut(&t) {
            Some(live) => &mut live.ctx,
            None => &mut self.idle,
        };
        *rt.logs.borrow_mut() = std::mem::take(&mut ctx.logs);
        *rt.tools.calls.borrow_mut() = std::mem::take(&mut ctx.calls);
        rt.tools.seq.set(ctx.seq);
        *rt.tools.run_id.borrow_mut() = ctx.run_id.clone();
        rt.interrupt.deadline.set(ctx.deadline);
        *rt.interrupt.cancelled.borrow_mut() = ctx.cancelled.clone();
        rt.interrupt.fired.set(false);
        let mut shadowed = Vec::new();
        for (name, value) in &ctx.bindings {
            let previous = self.global.vars.borrow_mut().insert(
                name.clone(),
                Binding { mutable: false, value: value.clone(), initialized: true, cell: None },
            );
            shadowed.push((name.clone(), previous));
        }
        ctx.shadowed = shadowed;
    }

    fn activate(&mut self, t: u32) {
        if t == self.active {
            return;
        }
        self.stash(self.active);
        self.load(t);
        self.active = t;
    }

    pub(crate) fn deactivate(&mut self) {
        self.activate(0);
    }

    fn run_job(&mut self, t: u32, job: crate::interp::runner::Job) {
        set_tag(t);
        self.activate(t);
        job();
        if self.rt.interrupt.fired.replace(false) {
            self.interrupted(self.active);
        }
        set_tag(0);
    }

    /// Cell `t` was interrupted (timeout or abort): it ends with nothing more of it run.
    fn interrupted(&mut self, t: u32) {
        let Some(cell) = self.cells.get(&t) else { return };
        if cell.exit.borrow().is_none() {
            *cell.exit.borrow_mut() = Some(Err(Thrown::Interrupt));
        }
        self.rt.runner.drop_jobs(t);
    }

    fn check_deadlines(&mut self) -> bool {
        let now = Instant::now();
        let due: Vec<u32> = self
            .cells
            .iter()
            .filter(|(_, c)| c.exit.borrow().is_none())
            .filter(|(_, c)| c.cancelled.load(Ordering::Relaxed) || c.deadline.is_some_and(|d| now >= d))
            .map(|(t, _)| *t)
            .collect();
        for t in &due {
            self.interrupted(*t);
        }
        !due.is_empty()
    }

    fn finishable(&self) -> Option<u32> {
        self.cells.iter().find(|(t, c)| c.exit.borrow().is_some() && !self.rt.runner.has_job(**t)).map(|(t, _)| *t)
    }

    // --- Cells ---

    fn host_names(&self) -> Vec<String> {
        let mut names = vec!["tools".to_string(), "search".to_string()];
        for extension in self.rt.extensions.iter() {
            names.extend(extension.values().into_iter().map(|(name, _)| name));
        }
        names
    }

    fn start_cell(
        &mut self,
        code: String,
        options: CellOptions,
        cancelled: Arc<AtomicBool>,
        reply: tokio::sync::oneshot::Sender<ExecResult>,
    ) {
        // The cell's time starts now: loading the bindings it redeclares counts toward its `timeoutMs` (2.6.4).
        let deadline = self.codemode.timeout_ms().map(|ms| Instant::now() + Duration::from_millis(ms));
        // Cells are TypeScript as every 2.6.4 program is, unless the runtime runs plain JavaScript.
        let program = match crate::codemode::parse_program(&code, self.codemode.typescript()) {
            Ok(p) => Rc::new(p),
            Err(error) => {
                let _ = reply.send(ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() });
                return;
            }
        };
        let declared = declarations(&program);
        let host = self.host_names();
        let global = self.shared.global.borrow().is_some();
        for (name, _) in &declared {
            let reason = if host.iter().any(|h| **h == **name) {
                "a host global"
            } else if global && &**name == GLOBAL_OBJECT {
                "the global object"
            } else if options.bindings.iter().any(|(b, _)| **b == **name) {
                "a cell binding"
            } else {
                continue;
            };
            let message = format!("Cannot declare top-level '{name}' because it is {reason}.");
            let _ = reply.send(failure(DiagnosticKind::ParseError, message));
            return;
        }
        // Bindings it redeclares are loaded back before a declaration replaces them, so live closures never hold an
        // unloaded cell: in groups of 16, within the cell's time and until it is stopped; a failed load fails it.
        let unloaded = self.unloaded_redeclared(&declared);
        if !unloaded.is_empty() {
            let stopped = match self.load_groups(&unloaded, self.shared.counter.get() + 1, deadline, &cancelled) {
                Ok(()) if cancelled.load(Ordering::Relaxed) => Some(Load::Interrupted),
                Ok(()) if deadline.is_some_and(|d| Instant::now() >= d) => Some(Load::TimedOut),
                Ok(()) => None,
                Err(stop) => Some(stop),
            };
            match stopped {
                None => {}
                Some(Load::Interrupted) => return,
                Some(Load::TimedOut) => {
                    let message = format!("Execution timed out after {}ms.", self.codemode.timeout_ms().unwrap_or(0));
                    let _ = reply.send(self.codemode.bound(failure(DiagnosticKind::TimeoutExceeded, message)));
                    return;
                }
                Some(Load::Failed(error)) => {
                    let result = ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() };
                    let _ = reply.send(self.codemode.bound(result));
                    return;
                }
            }
        }
        let n = self.shared.counter.get() + 1;
        self.shared.counter.set(n);
        let source = Rc::new(CellSource { id: n, text: code.encode_utf16().collect(), code, program: program.clone() });
        self.shared.sources.borrow_mut().insert(n, source.clone());
        let decls = self.declare(n, &source, &declared, &options);
        let env = decls.1;
        let decls = decls.0;
        // The bindings it refers to were last used by it.
        {
            let names: Vec<Rc<str>> = self.shared.bindings.borrow().keys().cloned().collect();
            let wanted: Vec<&str> =
                names.iter().map(|n| &**n).filter(|n| !options.bindings.iter().any(|(b, _)| b == n)).collect();
            let used = crate::scan::referenced_names(&program, &wanted);
            let mut bindings = self.shared.bindings.borrow_mut();
            for name in used {
                if let Some(entry) = bindings.get_mut(name.as_str()) {
                    entry.last_cell = n;
                }
            }
        }
        let run_id: Rc<str> = Rc::from(options.run_id.clone().or_else(|| self.options.run_id.clone()).unwrap_or_else(uuid));
        let bindings =
            options.bindings.iter().map(|(name, json)| (Rc::from(name.as_str()), crate::data::from_json_value(&self.rt, json))).collect();
        let exit: CellExit = Rc::new(RefCell::new(None));
        if let Some(recorder) = &options.recorder {
            self.rt.recorders.borrow_mut().insert(n, recorder.clone());
        }
        let ctx = Ctx {
            run_id: Some(run_id),
            deadline,
            cancelled: cancelled.clone(),
            bindings,
            ..Default::default()
        };
        self.cells.insert(n, Live { ctx, exit: exit.clone(), decls, reply: Some(reply), cancelled, deadline });
        self.shared.live.borrow_mut().insert(n);
        set_tag(n);
        self.activate(n);
        let rt = self.rt.clone();
        let main = Box::pin(async move {
            let frame = Frame::new(rt.clone(), 0, Site::default());
            let result = match frame.run_cell(&env, &program).await {
                Ok(value) => crate::data::to_boundary(&rt, value, Site::default()).await.map(|j| j.unwrap_or(Json::Null)),
                Err(e) => Err(e),
            };
            *exit.borrow_mut() = Some(result);
        });
        self.rt.runner.spawn(main);
        if self.rt.interrupt.fired.replace(false) {
            self.interrupted(n);
        }
        set_tag(0);
    }

    /// Links cell `n`'s scope to the persistent bindings and adds its declarations to them.
    fn declare(&mut self, n: u32, source: &Rc<CellSource>, declared: &[(Rc<str>, Kind)], options: &CellOptions) -> (Vec<Decl>, Env) {
        let env = new_cell_env(Some(&self.global), source.clone());
        let skip = |name: &str| options.bindings.iter().any(|(b, _)| b == name);
        for (name, entry) in self.shared.bindings.borrow().iter() {
            if skip(name) {
                continue;
            }
            env.set_binding(
                name.clone(),
                Binding { mutable: entry.kind != Kind::Const, value: Value::Undefined, initialized: true, cell: Some(entry.cell.clone()) },
            );
        }
        let mut decls = Vec::new();
        for (name, kind) in declared {
            let prev = self.shared.bindings.borrow().get(name).cloned();
            let shares = !kind.lexical() && prev.as_ref().is_some_and(|p| matches!(p.kind, Kind::Var | Kind::Function));
            let (cell, shared_value) = if shares {
                let prev = prev.as_ref().unwrap();
                (prev.cell.clone(), Some(prev.cell.loaded()))
            } else {
                let initial = if kind.lexical() { CellValue::Hole } else { CellValue::Value(Value::Undefined) };
                let cell = match self.take_orphan(name, *kind) {
                    Some(cell) => {
                        *cell.value.borrow_mut() = initial;
                        cell.owner.set(n);
                        cell
                    }
                    None => SessionCell::new(initial, n),
                };
                if !kind.lexical() {
                    cell.owner.set(0);
                }
                (cell, None)
            };
            let entry = Entry {
                kind: *kind,
                cell: cell.clone(),
                cell_id: if shares { prev.as_ref().unwrap().cell_id } else { n },
                last_cell: n,
                last_used: if shares { prev.as_ref().unwrap().last_used } else { n },
            };
            self.shared.bindings.borrow_mut().insert(name.clone(), entry);
            env.set_binding(
                name.clone(),
                Binding { mutable: *kind != Kind::Const, value: Value::Undefined, initialized: true, cell: Some(cell.clone()) },
            );
            decls.push(Decl { name: name.clone(), kind: *kind, cell, prev, shared_value });
        }
        (decls, env)
    }

    /// The islands of the bindings `declared` replaces that are unloaded (a `var` or `function` sharing the live cell
    /// leaves it as it is), each once, in declaration order.
    fn unloaded_redeclared(&self, declared: &[(Rc<str>, Kind)]) -> Vec<Rc<Island>> {
        let hoisted = |k: Kind| matches!(k, Kind::Var | Kind::Function);
        let bindings = self.shared.bindings.borrow();
        let mut out: Vec<Rc<Island>> = Vec::new();
        for (name, kind) in declared {
            let Some(existing) = bindings.get(name) else { continue };
            if hoisted(existing.kind) && hoisted(*kind) {
                continue;
            }
            if let CellValue::Unloaded(island) = &*existing.cell.value.borrow()
                && !out.iter().any(|seen| Rc::ptr_eq(seen, island))
            {
                out.push(island.clone());
            }
        }
        out
    }

    /// Loads `islands` back for the cell numbered `current`, [`LOAD_BATCH`] at a time (psychoscript 0.20.0's
    /// `loadGroups`): before each batch the cell's abort and deadline are checked, and the store's reads honour both.
    /// Every read of a batch runs; the first failure fails the cell.
    fn load_groups(&mut self, islands: &[Rc<Island>], current: u32, deadline: Option<Instant>, cancelled: &Arc<AtomicBool>) -> Result<(), Load> {
        self.deactivate();
        let rt = self.rt.clone();
        let previous_deadline = rt.interrupt.deadline.replace(deadline);
        let previous_cancel = std::mem::replace(&mut *rt.interrupt.cancelled.borrow_mut(), cancelled.clone());
        let stop = || if cancelled.load(Ordering::Relaxed) { Load::Interrupted } else { Load::TimedOut };
        let mut result = Ok(());
        'batches: for batch in islands.chunks(LOAD_BATCH) {
            if cancelled.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
                result = Err(stop());
                break;
            }
            for island in batch {
                let failed = match crate::snapshot::fault_with(&rt, island, current) {
                    Ok(()) => continue,
                    Err(crate::snapshot::Fault::Thrown(Thrown::Interrupt)) => {
                        result = Err(stop());
                        break 'batches;
                    }
                    // A store's failure is the cell's, in the store's words.
                    Err(crate::snapshot::Fault::Store(message)) => Diagnostic::new(DiagnosticKind::ExecutionFailure, message),
                    Err(crate::snapshot::Fault::Thrown(error)) => normalize_error(&error),
                };
                if result.is_ok() {
                    result = Err(Load::Failed(failed));
                }
            }
            if result.is_err() {
                break;
            }
        }
        rt.interrupt.deadline.set(previous_deadline);
        *rt.interrupt.cancelled.borrow_mut() = previous_cancel;
        rt.interrupt.fired.set(false);
        result
    }

    fn take_orphan(&mut self, name: &str, kind: Kind) -> Option<Rc<SessionCell>> {
        let mut orphans = self.shared.orphans.borrow_mut();
        let index = orphans
            .iter()
            .position(|(n, k, _)| &**n == name && *k == kind)
            .or_else(|| orphans.iter().position(|(n, _, _)| &**n == name))?;
        Some(orphans.remove(index).2)
    }

    /// A failed cell's declarations: what it set stays, a declaration it never reached is undone.
    fn rollback(&mut self, decls: Vec<Decl>) {
        for decl in decls.into_iter().rev() {
            let mut bindings = self.shared.bindings.borrow_mut();
            let Some(current) = bindings.get(&decl.name) else { continue };
            if !Rc::ptr_eq(&current.cell, &decl.cell) {
                continue;
            }
            if let Some(before) = decl.shared_value {
                // A `var` or `function` sharing the live cell: its kind reverts if its value did not change.
                let unchanged = match (&before, decl.cell.loaded()) {
                    (Some(a), Some(b)) => a.same_value(&b),
                    (None, None) => true,
                    _ => false,
                };
                if unchanged && let Some(prev) = decl.prev {
                    bindings.insert(decl.name.clone(), prev);
                }
                continue;
            }
            let undone = if decl.kind.lexical() {
                decl.cell.is_hole()
            } else {
                decl.prev.is_some() && matches!(decl.cell.loaded(), Some(Value::Undefined))
            };
            if !undone {
                continue;
            }
            match decl.prev {
                Some(prev) => {
                    bindings.insert(decl.name.clone(), prev);
                }
                None => {
                    bindings.shift_remove(&decl.name);
                }
            }
            drop(bindings);
            decl.cell.owner.set(0);
            self.shared.orphans.borrow_mut().push((decl.name, decl.kind, decl.cell));
        }
    }

    fn finish(&mut self, t: u32) {
        set_tag(t);
        self.activate(t);
        let rt = self.rt.clone();
        let logs = std::mem::take(&mut *rt.logs.borrow_mut());
        let calls: Vec<ToolCall> = rt.tools.calls.borrow().iter().map(|n| ToolCall { name: n.clone() }).collect();
        let warnings = rt.runner.take_unhandled(t);
        self.deactivate();
        set_tag(0);
        let mut live = self.cells.remove(&t).unwrap();
        self.shared.live.borrow_mut().remove(&t);
        rt.recorders.borrow_mut().remove(&t);
        rt.runner.cancel_hosts(Some(t));
        if self.cells.is_empty() {
            rt.runner.cancel_hosts(None);
        }
        let exit = live.exit.borrow_mut().take().unwrap_or(Err(Thrown::Interrupt));
        let logs = if logs.is_empty() { None } else { Some(logs) };
        let result = match exit {
            Ok(value) => ExecResult::Success {
                value: crate::codemode::normalize_numbers(value),
                warnings: if warnings.is_empty() { None } else { Some(warnings) },
                logs,
                truncated: false,
                tool_calls: calls,
            },
            Err(Thrown::Interrupt) => ExecResult::Failure {
                error: Diagnostic::new(
                    DiagnosticKind::TimeoutExceeded,
                    format!("Execution timed out after {}ms.", self.codemode.timeout_ms().unwrap_or(0)),
                ),
                logs,
                truncated: false,
                tool_calls: calls,
            },
            Err(e) => ExecResult::Failure { error: normalize_error(&e), logs, truncated: false, tool_calls: calls },
        };
        if !result.ok() {
            let decls = std::mem::take(&mut live.decls);
            self.rollback(decls);
        }
        self.publish();
        if let Some(reply) = live.reply.take() {
            let _ = reply.send(self.codemode.bound(result));
        }
    }

    /// Makes `bindings()` show the current state.
    pub(crate) fn publish(&self) {
        let bindings = self.shared.bindings.borrow();
        let mut out = Vec::with_capacity(bindings.len());
        for (name, entry) in bindings.iter() {
            let (summary, loaded, key) = match &*entry.cell.value.borrow() {
                CellValue::Hole => continue,
                CellValue::Value(v) => (summarize(v), true, None),
                CellValue::Unloaded(island) => {
                    let index = island.names.iter().position(|n| n == name).unwrap_or(0);
                    (island.summaries[index].clone(), false, Some(island.key.clone()))
                }
            };
            out.push(BindingInfo {
                name: name.to_string(),
                kind: entry.kind.name().into(),
                type_: summary.type_,
                size_hint: summary.size_hint,
                preview: summary.preview,
                cell_id: format!("cell-{}", entry.cell_id),
                last_cell: entry.last_cell,
                last_used_cell: entry.last_used(),
                loaded,
                store_key: key,
            });
        }
        *self.published.lock().unwrap() = out;
    }

    /// Runs host work to completion on the session thread (the store's `put` and `get`).
    pub(crate) fn block_on<T>(&self, work: impl std::future::Future<Output = T>) -> Option<T> {
        self.rt.runner.block_on(&self.rt, work).ok()
    }
}

/// How many unloaded groups a cell that redeclares them loads at a time (psychoscript 0.20.0's `LOAD_BATCH`).
const LOAD_BATCH: usize = 16;

/// Why loading a cell's redeclared bindings stopped it.
enum Load {
    /// The cell was aborted.
    Interrupted,
    /// Its `timeoutMs` passed.
    TimedOut,
    /// A store read failed.
    Failed(Diagnostic),
}

/// A cell's top-level declarations in the order they are added: `let`/`const`, then classes, functions, `var`s.
fn declarations(program: &Program) -> Vec<(Rc<str>, Kind)> {
    let mut out: Vec<(Rc<str>, Kind)> = Vec::new();
    let push = |name: Rc<str>, kind: Kind, out: &mut Vec<(Rc<str>, Kind)>| {
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, kind));
        }
    };
    for statement in &program.body {
        if let Stmt::VarDecl(d) = statement
            && d.kind != VarKind::Var
        {
            let kind = if d.kind == VarKind::Const { Kind::Const } else { Kind::Let };
            for decl in &d.declarations {
                for name in crate::interp::eval::pattern_names(&decl.id) {
                    push(name, kind, &mut out);
                }
            }
        }
    }
    for statement in &program.body {
        if let Stmt::Class(c) = statement
            && let Some(id) = &c.id
        {
            push(id.name.clone(), Kind::Class, &mut out);
        }
    }
    for statement in &program.body {
        if let Stmt::FunctionDecl(f) = statement
            && let Some(id) = &f.id
        {
            push(id.name.clone(), Kind::Function, &mut out);
        }
    }
    let mut vars = Vec::new();
    for statement in &program.body {
        crate::interp::eval::collect_var_names(statement, &mut vars);
    }
    for name in vars {
        push(name, Kind::Var, &mut out);
    }
    out
}

pub use crate::snapshot::build_id;
