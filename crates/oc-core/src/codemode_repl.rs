//! The Code Mode REPL host (`codemode_repl`, opt-in, with `full_codemode`; upstream 2.4.6 `codemode/repl.ts`). With
//! the REPL, a session's `execute` calls run as cells of one persistent interpreter session (`oc_codemode::session`):
//! top-level `let`/`const`/functions/classes persist across calls and can be redeclared, and each session has a
//! `globalThis` of its own (the interpreter's global object, 2.6.4: bare names reach its properties; a row 2.5.1's
//! host seeded with `const globalThis = {}` adopts that binding when restored by the same build).
//!
//! Up to [`MAX_WARM_SESSIONS`] interpreters stay warm in memory (within [`MAX_WARM_BYTES`]); one idle for
//! [`IDLE_TTL_MS`] ([`SUBAGENT_IDLE_TTL_MS`] for a subagent) is evicted, as are the idle ones of a location that
//! closes. After each cell the interpreter trims itself (`Session::trim`, 2.5.1): groups of bindings the cell didn't
//! use and big enough to be worth a blob are unloaded to the blob store. The root snapshot is then saved to
//! `codemode_repl_session` (`oc_storage::codemode_repl`) with refs to every blob it names, so an evicted or restarted
//! session restores from SQLite and loads unloaded bindings back as a cell reads them. A row whose mode or build
//! differs reads as empty: ocd saves its own format, so a row upstream wrote starts the REPL afresh. A fork shares the
//! parent's state, a revert past its latest cell drops it, and removing the session forgets it.
//!
//! Blobs are keyed by the SHA-256 of their uncompressed bytes, checked on every read from SQLite (2.6.4): a blob that's
//! gone or corrupt fails the cell that needed it and keeps the saved state. Compression runs off the async runtime,
//! and a revert, fork or removal landing while saved state loads or a snapshot compresses wins: the cell fails with
//! [`RESET`] rather than revive what it dropped.
//!
//! A session's interpreter is built over a [`Router`]: each cell registers its own host and extensions (the execute
//! call's permissions, progress rows and files) under its run ID, and the interpreter's tool calls, hooks and
//! extension globals reach the cell that made them. Cells may overlap (a foreground call while a background script
//! still runs).
//!
//! A planned handoff saves a cell for resume by replay (S16, `codemode_runs`) only when it runs alone on the saved
//! state it started from ([`Repl::base`] names that state); the next server re-runs it on that state, which it must
//! find unchanged. Upstream saves the whole interpreter, overlapping cells and all; ocd refuses a cell that shares
//! its interpreter with another.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Weak};

use futures::future::BoxFuture;
use indexmap::IndexMap;
use oc_codemode::codemode::{CodeMode, ExecResult, ExecutionLimits};
use oc_codemode::host::{
    CallResult, Extension, ExtensionInvocation, Host, HostCall, HostFunction, HostValue, Json, ToolCallError, ToolInvocation,
};
use oc_codemode::interp::errors::{Diagnostic, DiagnosticKind};
use oc_codemode::session::{BindingInfo, CellOptions, Session, SessionOptions, SessionStore, TrimOptions};
use oc_codemode::tool_runtime::ToolEntry;
use oc_schema::message::{AssistantContent, CompactionStatus, ToolState};
use oc_schema::Message;
use oc_storage::Database;
use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use sha2::Digest;

/// Live session interpreters kept warm in memory across the process.
pub const MAX_WARM_SESSIONS: usize = 64;
/// Soft byte budget (estimated interpreter baseline plus latest root snapshot size) for warm interpreters.
pub const MAX_WARM_BYTES: u64 = 256 * 1024 * 1024;
/// Idle time before a primary session's warm interpreter is evicted back to SQLite.
pub const IDLE_TTL_MS: u64 = 30 * 60_000;
/// Idle time before a subagent session's warm interpreter is evicted back to SQLite.
pub const SUBAGENT_IDLE_TTL_MS: u64 = 5 * 60_000;
/// Estimated memory of an idle interpreter, as upstream counts it.
const WARM_SESSION_OVERHEAD_BYTES: u64 = 600 * 1024;
/// `metadata.notice` of the empty-REPL notice.
pub const NOTICE_KIND: &str = "repl-reset";
/// The synthetic message shown before a step when the REPL is empty after an `execute` call or a compaction.
pub const EMPTY_NOTICE: &str = "The Code Mode REPL is empty: variables, functions, and classes from earlier execute calls do not exist here (even if a compaction summary lists them). Redefine what you need before using it, and check before repeating side-effecting actions.";
/// The notice's description.
pub const NOTICE_DESCRIPTION: &str = "Code Mode REPL reset";

const GLOBAL_THIS: &str = "globalThis";

/// A cell whose saved state a revert, fork or removal replaced while it loaded (2.6.4).
pub const RESET: &str = "The REPL was reset while its saved state was loading. Run the cell again.";

/// `modeKey(agents)`: the Code Mode REPL's extension profile; a row saved under another one reads as empty.
pub fn mode_key(agents: bool) -> String {
    format!("full:{}", if agents { "agents" } else { "plain" })
}

/// The build saved snapshots are tagged with.
pub fn build_id() -> &'static str {
    oc_codemode::snapshot::build_id()
}

/// `needsEmptyNotice`: whether history has a completed `execute` call or compaction since the last empty-REPL notice.
pub fn needs_empty_notice(messages: &[Message]) -> bool {
    for message in messages.iter().rev() {
        match message {
            Message::Synthetic { metadata: Some(metadata), .. }
                if metadata.get("notice").and_then(|v| v.as_str()) == Some(NOTICE_KIND) =>
            {
                return false;
            }
            Message::Compaction(compaction) if matches!(compaction.status, CompactionStatus::Completed { .. }) => return true,
            Message::Assistant(assistant)
                if assistant.content.iter().any(|part| {
                    matches!(part, AssistantContent::Tool { name, state: ToolState::Completed { .. }, .. } if name == "execute")
                }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// What the REPL reads the time from (milliseconds); tests set it by hand.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
}

struct SystemClock(std::time::Instant);

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

/// A clock tests move by hand.
#[derive(Clone, Default)]
pub struct ManualClock(Arc<std::sync::atomic::AtomicU64>);

impl ManualClock {
    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn compress(bytes: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(bytes, 1).unwrap_or_default()
}

fn decompress(bytes: &[u8]) -> Option<Vec<u8>> {
    zstd::stream::decode_all(bytes).ok()
}

/// [`compress`] for `session`, off the async runtime.
async fn compress_async(session: &str, bytes: Vec<u8>) -> Vec<u8> {
    zstd_hold::wait(session, zstd_hold::Op::Compress).await;
    tokio::task::spawn_blocking(move || compress(&bytes)).await.unwrap_or_default()
}

/// [`decompress`] for `session`, off the async runtime.
async fn decompress_async(session: &str, bytes: Vec<u8>) -> Option<Vec<u8>> {
    zstd_hold::wait(session, zstd_hold::Op::Decompress).await;
    tokio::task::spawn_blocking(move || decompress(&bytes)).await.ok().flatten()
}

/// A blob that's gone or corrupt won't come back, so the binding it held can only be replaced under another name:
/// redeclaring it loads the old value first (2.6.4).
fn lost_blob(state: &str, hash: &str) -> String {
    format!(
        "{state} REPL blob {hash}: a saved variable can't be loaded anymore. Store what you need under a new name instead of reading or redeclaring it."
    )
}

/// Holds a session's next zstd call until released, so a test can act while a snapshot compresses or saved state
/// decompresses (upstream's tests spy on `Bun.zstdCompress` and `Bun.zstdDecompress`).
#[doc(hidden)]
pub mod zstd_hold {
    use std::sync::LazyLock;

    use parking_lot::Mutex;
    use tokio::sync::oneshot;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Op {
        Compress,
        Decompress,
    }

    struct Slot {
        session: String,
        op: Op,
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    static HOLDS: LazyLock<Mutex<Vec<Slot>>> = LazyLock::new(Default::default);

    /// A held call: [`Hold::entered`] waits for it to start, and releasing (or dropping) the hold lets it go on.
    pub struct Hold {
        entered: Option<oneshot::Receiver<()>>,
        release: Option<oneshot::Sender<()>>,
    }

    impl Hold {
        pub async fn entered(&mut self) {
            if let Some(entered) = self.entered.take() {
                let _ = entered.await;
            }
        }
        pub fn release(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }

    /// Holds `session`'s next `op`.
    pub fn hold(session: &str, op: Op) -> Hold {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        HOLDS.lock().push(Slot { session: session.into(), op, entered: entered_tx, release: release_rx });
        Hold { entered: Some(entered_rx), release: Some(release_tx) }
    }

    pub(super) async fn wait(session: &str, op: Op) {
        let slot = {
            let mut holds = HOLDS.lock();
            if holds.is_empty() {
                return;
            }
            let Some(at) = holds.iter().position(|slot| slot.session == session && slot.op == op) else { return };
            holds.remove(at)
        };
        let _ = slot.entered.send(());
        let _ = slot.release.await;
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The blob store

/// The session's `SessionStore`: blobs are staged in memory and written with the next saved row, so a cancelled cell
/// never strands one; without a database they stay in memory.
struct Store {
    /// The REPL's session, which [`zstd_hold`] keys on.
    session: String,
    db: Option<Database>,
    memory: Mutex<HashMap<String, Vec<u8>>>,
    /// Staged blobs: hash → (uncompressed size, compressed bytes).
    pending: Mutex<IndexMap<String, (i64, Vec<u8>)>>,
    /// The refs the session's row has, when known.
    committed: Mutex<Option<HashSet<String>>>,
    /// A blob a cell needed is missing or unreadable: the interpreter's state is gone.
    failed: Mutex<Option<String>>,
    /// Reading a blob from SQLite failed (`readError`): it was missing, unreadable or the read itself failed (2.6.4;
    /// 2.5.1 counted only the last). The rest of the saved state may still be whole, so it is kept and the cell (or
    /// the restore) fails.
    read_error: Mutex<Option<String>>,
}

impl Store {
    fn new(session: &str, db: Option<Database>, committed: Option<HashSet<String>>) -> Arc<Store> {
        Arc::new(Store {
            session: session.into(),
            db,
            memory: Default::default(),
            pending: Default::default(),
            committed: Mutex::new(committed),
            failed: Default::default(),
            read_error: Default::default(),
        })
    }

    /// Whether the blob `hash` is held already (staged, saved with the row, or in memory).
    fn holds(&self, hash: &str) -> bool {
        if self.db.is_none() {
            return self.memory.lock().contains_key(hash);
        }
        self.pending.lock().contains_key(hash) || self.committed.lock().as_ref().is_some_and(|refs| refs.contains(hash))
    }

    fn insert(&self, hash: &str, size: usize, data: Vec<u8>) {
        if self.db.is_none() {
            self.memory.lock().entry(hash.into()).or_insert(data);
        } else {
            self.pending.lock().entry(hash.into()).or_insert((size as i64, data));
        }
    }

    fn get_sync(&self, hash: &str) -> Result<Vec<u8>, String> {
        let staged = self.pending.lock().get(hash).map(|(_, data)| data.clone());
        if let Some(data) = staged {
            return decompress(&data).ok_or_else(|| lost_blob("Unreadable", hash));
        }
        let Some(db) = &self.db else {
            let data = self.memory.lock().get(hash).cloned().ok_or_else(|| format!("Missing REPL blob {hash}."))?;
            return decompress(&data).ok_or_else(|| lost_blob("Unreadable", hash));
        };
        let result = match db.with(|c| oc_storage::codemode_repl::blob(c, hash)) {
            Err(error) => Err(format!("{error:#}")),
            Ok(None) => Err(lost_blob("Missing", hash)),
            // The hash also catches corruption zstd decodes.
            Ok(Some(data)) => decompress(&data).filter(|bytes| sha256(bytes) == hash).ok_or_else(|| lost_blob("Unreadable", hash)),
        };
        if let Err(message) = &result {
            // A failed read must not wipe the rest of the saved REPL along with the binding it couldn't load.
            self.read_error.lock().get_or_insert_with(|| message.clone());
            self.failed.lock().get_or_insert_with(|| message.clone());
        }
        result
    }
}

struct StoreHandle(Arc<Store>);

impl SessionStore for StoreHandle {
    fn put(&self, bytes: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
        let store = self.0.clone();
        Box::pin(async move {
            let hash = sha256(&bytes);
            if !store.holds(&hash) {
                // The interpreter runs on a thread of its own, so this compresses off the async runtime.
                zstd_hold::wait(&store.session, zstd_hold::Op::Compress).await;
                let data = compress(&bytes);
                store.insert(&hash, bytes.len(), data);
            }
            Ok(hash)
        })
    }
    fn get(&self, key: &str) -> BoxFuture<'static, Result<Vec<u8>, String>> {
        let store = self.0.clone();
        let key = key.to_string();
        Box::pin(async move {
            zstd_hold::wait(&store.session, zstd_hold::Op::Decompress).await;
            store.get_sync(&key)
        })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Routing a session's calls to the cell that made them

/// What one cell runs with: the execute call's host and extensions.
pub struct Target {
    host: Arc<dyn Host>,
    functions: HashMap<(String, String), Arc<dyn HostFunction>>,
}

fn collect_functions(extension: &str, prefix: &str, value: &HostValue, out: &mut HashMap<(String, String), Arc<dyn HostFunction>>) {
    match value {
        HostValue::Function(f) => {
            out.insert((extension.to_string(), prefix.to_string()), f.clone());
            for (name, property) in f.properties() {
                collect_functions(extension, &format!("{prefix}.{name}"), &property, out);
            }
        }
        HostValue::Object(fields) => {
            for (name, field) in fields {
                collect_functions(extension, &format!("{prefix}.{name}"), field, out);
            }
        }
        _ => {}
    }
}

impl Target {
    pub fn new(host: Arc<dyn Host>, extensions: &[Arc<dyn Extension>]) -> Target {
        let mut functions = HashMap::new();
        for extension in extensions {
            for (name, value) in extension.values() {
                collect_functions(extension.name(), &name, &value, &mut functions);
            }
        }
        Target { host, functions }
    }
}

/// The host and extension globals of a session's interpreter: each call goes to the cell that made it, by the run ID
/// in its key (tool calls and hooks) or of the cell running on the interpreter thread (extension globals).
#[derive(Default)]
struct Router {
    targets: Mutex<HashMap<String, Arc<Target>>>,
}

fn run_of(key: Option<&str>) -> Option<String> {
    key.and_then(|key| key.rsplit_once(':')).map(|(run, _)| run.to_string())
}

const UNAVAILABLE: &str = "Execute context is unavailable";

impl Router {
    fn target(&self, run: Option<String>) -> Option<Arc<Target>> {
        let run = run.or_else(oc_codemode::session::current_run_id)?;
        self.targets.lock().get(&run).cloned()
    }
}

impl Host for Router {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        self.call_keyed(None, path, input)
    }
    fn call_keyed(&self, key: Option<&str>, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        match self.target(run_of(key)) {
            Some(target) => target.host.call_keyed(key, path, input),
            None => Box::pin(async { Err(ToolCallError::failure(UNAVAILABLE)) }),
        }
    }
    fn call_invocation(&self, call: &ToolInvocation) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        match self.target(run_of(call.key.as_deref())) {
            Some(target) => target.host.call_invocation(call),
            None => Box::pin(async { Err(ToolCallError::failure(UNAVAILABLE)) }),
        }
    }
    fn unlisted(&self, path: &str) -> Option<oc_codemode::host::Unlisted> {
        self.target(None)?.host.unlisted(path)
    }
    fn decode_input(&self, path: &str, input: Option<Json>) -> Result<Option<Json>, String> {
        match self.target(None) {
            Some(target) => target.host.decode_input(path, input),
            None => Ok(input),
        }
    }
    fn tool_before(&self, call: &ToolInvocation) -> BoxFuture<'static, Result<(), ToolCallError>> {
        match self.target(run_of(call.key.as_deref())) {
            Some(target) => target.host.tool_before(call),
            None => Box::pin(async { Ok(()) }),
        }
    }
    fn tool_after(&self, call: &ToolInvocation, result: &CallResult) {
        if let Some(target) = self.target(run_of(call.key.as_deref())) {
            target.host.tool_after(call, result);
        }
    }
    fn extension_before(&self, call: &ExtensionInvocation) -> BoxFuture<'static, Result<(), HostValue>> {
        match self.target(run_of(call.key.as_deref())) {
            Some(target) => target.host.extension_before(call),
            None => Box::pin(async { Ok(()) }),
        }
    }
    fn extension_after(&self, call: &ExtensionInvocation, result: &CallResult) {
        if let Some(target) = self.target(run_of(call.key.as_deref())) {
            target.host.extension_after(call, result);
        }
    }
}

/// One extension global (or a function inside one) of the session's interpreter, calling the running cell's own.
struct Routed {
    router: Weak<Router>,
    extension: String,
    path: String,
    template: Arc<dyn HostFunction>,
}

impl HostFunction for Routed {
    fn name(&self) -> &str {
        self.template.name()
    }
    fn length(&self) -> usize {
        self.template.length()
    }
    fn asynchronous(&self) -> bool {
        self.template.asynchronous()
    }
    fn constructible(&self) -> bool {
        self.template.constructible()
    }
    fn properties(&self) -> Vec<(String, HostValue)> {
        self.template
            .properties()
            .into_iter()
            .map(|(name, value)| {
                let routed = route(&self.router, &self.extension, &format!("{}.{name}", self.path), value);
                (name, routed)
            })
            .collect()
    }
    fn call(&self, args: Vec<HostValue>) -> HostCall {
        let found = self
            .router
            .upgrade()
            .and_then(|router| router.target(None))
            .and_then(|target| target.functions.get(&(self.extension.clone(), self.path.clone())).cloned());
        match found {
            Some(function) => function.call(args),
            None => HostCall::Ready(Err(HostValue::error("Error", UNAVAILABLE))),
        }
    }
}

fn route(router: &Weak<Router>, extension: &str, path: &str, value: HostValue) -> HostValue {
    match value {
        HostValue::Function(template) => HostValue::Function(Arc::new(Routed {
            router: router.clone(),
            extension: extension.to_string(),
            path: path.to_string(),
            template,
        })),
        HostValue::Object(fields) => HostValue::Object(
            fields.into_iter().map(|(name, field)| {
                let routed = route(router, extension, &format!("{path}.{name}"), field);
                (name, routed)
            }).collect(),
        ),
        other => other,
    }
}

/// An extension of the session's interpreter: a template extension's globals, each routed.
struct RoutedExtension {
    name: String,
    values: Vec<(String, HostValue)>,
    modules: Vec<(String, String)>,
}

impl Extension for RoutedExtension {
    fn name(&self) -> &str {
        &self.name
    }
    fn values(&self) -> Vec<(String, HostValue)> {
        self.values.clone()
    }
    fn modules(&self) -> Vec<(String, String)> {
        self.modules.clone()
    }
}

fn routed_extensions(router: &Arc<Router>, templates: &[Arc<dyn Extension>]) -> Vec<Arc<dyn Extension>> {
    let weak = Arc::downgrade(router);
    templates
        .iter()
        .map(|template| {
            let name = template.name().to_string();
            let values = template.values().into_iter().map(|(global, value)| {
                let routed = route(&weak, &name, &global, value);
                (global, routed)
            }).collect();
            Arc::new(RoutedExtension { name, values, modules: template.modules() }) as Arc<dyn Extension>
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// Cells

/// What a session's interpreter is made of: its tools (whose identity is `key`), limits and extensions, and this
/// cell's own host and extensions.
pub struct Runtime {
    /// Identifies the tool inventory and extensions: another key moves the REPL's state onto a new interpreter.
    pub key: String,
    pub tools: Vec<ToolEntry>,
    pub limits: ExecutionLimits,
    pub host: Arc<dyn Host>,
    pub extensions: Vec<Arc<dyn Extension>>,
}

impl Runtime {
    /// A runtime whose key is derived from its tools and extension names.
    pub fn new(tools: Vec<ToolEntry>, limits: ExecutionLimits, host: Arc<dyn Host>, extensions: Vec<Arc<dyn Extension>>) -> Runtime {
        let names: Vec<&str> = extensions.iter().map(|e| e.name()).collect();
        let key = sha256(format!("{tools:?}\0{names:?}").as_bytes());
        Runtime { key, tools, limits, host, extensions }
    }

    fn interpreter(&self, router: &Arc<Router>) -> Result<CodeMode, String> {
        CodeMode::new(self.tools.clone(), router.clone(), routed_extensions(router, &self.extensions), self.limits.clone())
            .map_err(|e| e.to_string())
    }
}

/// One `execute` call run as a REPL cell (upstream `ProgramInput`).
pub struct Cell {
    pub db: Option<Database>,
    pub session_id: String,
    pub message_id: Option<String>,
    pub run_id: String,
    pub runtime: Runtime,
    pub mode_key: String,
    /// The session's location (its canonical directory), so a closing location evicts its idle interpreters.
    pub location: Option<String>,
    pub subagent: Option<bool>,
    pub code: String,
    /// This cell's read-only globals (`inputs`); later cells don't see them.
    pub bindings: Vec<(String, Json)>,
    /// Rewrites a failure's diagnostic (`CodeModeInputBlocks.explain`).
    pub on_parse_error: Option<Box<dyn Fn(Diagnostic) -> Diagnostic + Send + Sync>>,
    /// A durable full run's journal (S16): the cell records into it, and a cell re-run after a restart replays it.
    pub journal: Option<Arc<crate::codemode_journal::Journal>>,
}

/// What a cell can't be saved with: another cell shares its interpreter, or the state it started from isn't saved.
const SHARED: &str = "The session can't be suspended while its cells share unsaved state.";

/// The digest of a session's saved REPL state (`none` without one): what a cell saved at a handoff started from, which
/// its re-run after the restart must find again.
fn row_digest(db: &Database, session: &str) -> String {
    use sha2::Digest as _;
    match db.with(|c| oc_storage::codemode_repl::row(c, session)).ok().flatten() {
        None => "none".into(),
        Some(row) => {
            let mut hash = sha2::Sha256::new();
            hash.update(row.metadata.as_deref().unwrap_or_default().as_bytes());
            hash.update(&row.root_blob);
            hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Foreground,
    Background,
}

struct EntryState {
    location: Option<String>,
    subagent: bool,
    last_used: u64,
    bytes: u64,
    cell_counter: u32,
    dirty: bool,
    persisted: bool,
    /// The interpreter replaced state it couldn't restore (a failed runtime swap in the same mode, or a current row
    /// that didn't restore): the REPL reads as empty until a cell saves (2.6.4).
    replaced: bool,
    pending_cleanup: bool,
    max_visible_seq: i64,
    committing: usize,
    runs: IndexMap<String, Role>,
    pending_messages: HashSet<String>,
}

/// A warm interpreter.
struct Entry {
    session: Session,
    router: Arc<Router>,
    runtime_key: String,
    mode_key: String,
    store: Arc<Store>,
    db: Option<Database>,
    epoch: u64,
    state: Mutex<EntryState>,
}

impl Entry {
    fn busy(&self) -> bool {
        let state = self.state.lock();
        !state.runs.is_empty() || state.committing > 0
    }

    /// When the entry expires: its last use plus its TTL (shorter for a subagent's).
    fn expires_at(&self) -> u64 {
        let state = self.state.lock();
        state.last_used + if state.subagent { SUBAGENT_IDLE_TTL_MS } else { IDLE_TTL_MS }
    }
}

struct LockState {
    live: Vec<Arc<Entry>>,
    pending_runs: HashSet<String>,
    acquiring: usize,
    epoch: u64,
}

/// A session's lock: one cell prepares, or one idle point commits, at a time.
struct SessionLock {
    gate: tokio::sync::Mutex<()>,
    state: Mutex<LockState>,
}

impl SessionLock {
    fn epoch(&self) -> u64 {
        self.state.lock().epoch
    }

    fn detach_if_idle(&self, entry: &Arc<Entry>) {
        if !entry.busy() {
            self.state.lock().live.retain(|live| !Arc::ptr_eq(live, entry));
        }
    }
}

#[derive(Default)]
struct Inner {
    warm: IndexMap<String, Arc<Entry>>,
    locks: HashMap<String, Arc<SessionLock>>,
    pending_background: HashSet<String>,
}

/// The process's Code Mode REPLs (upstream's `CodeModeRepl` service).
pub struct Repl {
    inner: Mutex<Inner>,
    clock: Arc<dyn Clock>,
    wake: Arc<tokio::sync::Notify>,
    sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
    sweep: bool,
    me: Weak<Repl>,
}

static GLOBAL: LazyLock<Arc<Repl>> = LazyLock::new(Repl::new);

/// The process's REPLs.
pub fn global() -> &'static Arc<Repl> {
    &GLOBAL
}

/// The session's global object, never used by a cell (2.6.4; a 2.5.1 row's seeded one counts as used).
fn is_untouched_global_this(item: &BindingInfo) -> bool {
    item.name == GLOBAL_THIS && item.last_used_cell == 0
}

/// `hasNoUserBindings`: nothing but the untouched `globalThis`.
fn has_no_user_bindings(session: &Session) -> bool {
    let bindings = session.bindings();
    bindings.is_empty() || (bindings.len() == 1 && is_untouched_global_this(&bindings[0]))
}

fn max_last_cell(bindings: &[BindingInfo]) -> u32 {
    bindings.iter().map(|b| b.last_cell).max().unwrap_or(0)
}

fn failure(message: impl Into<String>) -> ExecResult {
    ExecResult::Failure {
        error: Diagnostic::new(DiagnosticKind::ExecutionFailure, message),
        logs: None,
        truncated: false,
        tool_calls: Vec::new(),
    }
}

/// `deletePersisted`: the session's saved state, in a transaction of its own.
fn delete_persisted(db: &Database, session: &str) {
    if let Err(error) = db.immediate(|c| Ok(oc_storage::codemode_repl::release_session(c, session)?)) {
        tracing::warn!(sessionID = session, error = %error, "failed to delete Code Mode REPL state");
    }
}

/// Releases a cell's run when its future ends, however it ends.
struct RunGuard {
    repl: Arc<Repl>,
    lock: Arc<SessionLock>,
    entry: Arc<Entry>,
    session_id: String,
    run_id: String,
    blob_failed: bool,
    done: bool,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let release = self.repl.clone().release(self.lock.clone(), self.entry.clone(), self.session_id.clone(), self.run_id.clone(), self.blob_failed);
        // A cell interrupted by dropping its future still commits what its siblings left dirty.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(release);
            }
            Err(_) => {
                let _ = futures::executor::block_on(release);
            }
        }
    }
}

/// While a cell waits for its session's lock.
struct Acquiring {
    repl: Arc<Repl>,
    lock: Arc<SessionLock>,
    session_id: String,
    run_id: String,
}

impl Drop for Acquiring {
    fn drop(&mut self) {
        {
            let mut state = self.lock.state.lock();
            state.acquiring -= 1;
            state.pending_runs.remove(&self.run_id);
        }
        self.repl.drop_lock_if_idle(&self.session_id, &self.lock);
    }
}

impl Repl {
    /// A REPL cache on the system clock, with its idle sweeper.
    pub fn new() -> Arc<Repl> {
        Repl::build(Arc::new(SystemClock(std::time::Instant::now())), true)
    }

    /// A REPL cache on `clock`; without a sweeper, idle entries go only through [`Repl::sweep_idle`] and new cells.
    pub fn with_clock(clock: Arc<dyn Clock>, sweep: bool) -> Arc<Repl> {
        Repl::build(clock, sweep)
    }

    fn build(clock: Arc<dyn Clock>, sweep: bool) -> Arc<Repl> {
        Arc::new_cyclic(|me| Repl {
            inner: Mutex::new(Inner::default()),
            clock,
            wake: Arc::new(tokio::sync::Notify::new()),
            sweeper: Mutex::new(None),
            sweep,
            me: me.clone(),
        })
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    fn notify_sweep(&self) {
        self.wake.notify_one();
    }

    /// Starts the sweeper on the current runtime unless one runs (a test runtime that ended took its task along).
    fn ensure_sweeper(&self) {
        if !self.sweep {
            return;
        }
        let mut sweeper = self.sweeper.lock();
        if sweeper.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let me = self.me.clone();
        *sweeper = Some(handle.spawn(async move {
            loop {
                let Some(repl) = me.upgrade() else { return };
                let next = repl.next_expiry();
                let now = repl.now();
                match next {
                    None => {
                        let wake = repl.wake.clone();
                        drop(repl);
                        wake.notified().await;
                    }
                    Some(at) if at > now => {
                        let wake = repl.wake.clone();
                        drop(repl);
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(at - now)) => {}
                            _ = wake.notified() => {}
                        }
                    }
                    Some(_) => {
                        repl.evict_expired(now, None);
                    }
                }
            }
        }));
    }

    fn lock_for(&self, session: &str) -> Arc<SessionLock> {
        self.inner
            .lock()
            .locks
            .entry(session.to_string())
            .or_insert_with(|| {
                Arc::new(SessionLock {
                    gate: tokio::sync::Mutex::new(()),
                    state: Mutex::new(LockState { live: Vec::new(), pending_runs: HashSet::new(), acquiring: 0, epoch: 0 }),
                })
            })
            .clone()
    }

    fn drop_lock_if_idle(&self, session: &str, lock: &Arc<SessionLock>) {
        let mut inner = self.inner.lock();
        let idle = {
            let state = lock.state.lock();
            state.acquiring == 0 && state.live.is_empty() && state.pending_runs.is_empty()
        };
        if idle && !inner.warm.contains_key(session) && inner.locks.get(session).is_some_and(|l| Arc::ptr_eq(l, lock)) {
            inner.locks.remove(session);
        }
    }

    fn is_current(&self, lock: &SessionLock, session: &str, entry: &Arc<Entry>) -> bool {
        lock.epoch() == entry.epoch && self.inner.lock().warm.get(session).is_some_and(|warm| Arc::ptr_eq(warm, entry))
    }

    fn touch(&self, session: &str, entry: &Arc<Entry>) {
        entry.state.lock().last_used = self.now();
        let mut inner = self.inner.lock();
        inner.warm.shift_remove(session);
        inner.warm.insert(session.to_string(), entry.clone());
    }

    fn evictable(&self, inner: &Inner, id: &str, entry: &Arc<Entry>) -> bool {
        !entry.busy() && inner.locks.get(id).is_none_or(|lock| lock.state.lock().acquiring == 0)
    }

    fn evict_where(&self, mut predicate: impl FnMut(&str, &Arc<Entry>) -> bool) -> usize {
        let mut evicted = Vec::new();
        {
            let mut inner = self.inner.lock();
            let candidates: Vec<(String, Arc<Entry>)> = inner.warm.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            for (id, entry) in candidates {
                if !self.evictable(&inner, &id, &entry) || !predicate(&id, &entry) {
                    continue;
                }
                inner.warm.shift_remove(&id);
                evicted.push(id);
            }
        }
        for id in &evicted {
            let lock = self.inner.lock().locks.get(id).cloned();
            if let Some(lock) = lock {
                self.drop_lock_if_idle(id, &lock);
            }
        }
        evicted.len()
    }

    fn evict_expired(&self, now: u64, keep: Option<&str>) -> usize {
        self.evict_where(|id, entry| Some(id) != keep && now >= entry.expires_at())
    }

    fn next_expiry(&self) -> Option<u64> {
        let inner = self.inner.lock();
        inner
            .warm
            .iter()
            .filter(|(id, entry)| self.evictable(&inner, id, entry))
            .map(|(_, entry)| entry.expires_at())
            .min()
    }

    fn evict_if_needed(&self, keep: &str) {
        self.evict_expired(self.now(), Some(keep));
        let (mut count, mut total) = {
            let inner = self.inner.lock();
            (inner.warm.len(), inner.warm.values().map(|e| e.state.lock().bytes).sum::<u64>())
        };
        self.evict_where(|id, entry| {
            if count <= MAX_WARM_SESSIONS && total <= MAX_WARM_BYTES {
                return false;
            }
            if id == keep {
                return false;
            }
            count -= 1;
            total = total.saturating_sub(entry.state.lock().bytes);
            true
        });
        self.notify_sweep();
    }

    // --- The service's operations ---

    /// `sweepIdle`: evicts the warm interpreters idle past their TTL; SQLite state stays.
    pub fn sweep_idle(&self, now: Option<u64>) -> usize {
        let evicted = self.evict_expired(now.unwrap_or_else(|| self.now()), None);
        self.notify_sweep();
        evicted
    }

    /// `forgetLocation`: drops the idle warm interpreters last used at `directory` when its location closes.
    pub fn forget_location(&self, directory: &str) -> usize {
        let target = crate::location::canonical_directory(directory);
        let evicted = self.evict_where(|_, entry| entry.state.lock().location.as_deref() == Some(target.as_str()));
        self.notify_sweep();
        evicted
    }

    /// `forget`: drops the live interpreter of `session` without touching its saved state; a cell still running on it
    /// finishes but saves nothing.
    pub fn forget(&self, session: &str) {
        let (current, lock) = {
            let mut inner = self.inner.lock();
            (inner.warm.shift_remove(session), inner.locks.get(session).cloned())
        };
        if let Some(lock) = lock {
            lock.state.lock().epoch += 1;
            if let Some(current) = &current {
                lock.detach_if_idle(current);
            }
            self.drop_lock_if_idle(session, &lock);
        }
        self.notify_sweep();
    }

    /// `markBackground`: a REPL run (or one starting) moved to the background, so a revert cancels it.
    pub fn mark_background(&self, session: &str, run: &str) {
        let mut inner = self.inner.lock();
        if let Some(lock) = inner.locks.get(session).cloned() {
            for entry in &lock.state.lock().live {
                let mut state = entry.state.lock();
                if let Some(role) = state.runs.get_mut(run) {
                    *role = Role::Background;
                    inner.pending_background.remove(run);
                    return;
                }
            }
        }
        inner.pending_background.insert(run.to_string());
    }

    /// `unmarkBackground`: a background job ended.
    pub fn unmark_background(&self, run: &str) {
        self.inner.lock().pending_background.remove(run);
    }

    /// `backgroundRuns`: the background REPL runs of `session` executing or starting now.
    pub fn background_runs(&self, session: &str) -> Vec<String> {
        let inner = self.inner.lock();
        let Some(lock) = inner.locks.get(session) else { return Vec::new() };
        let state = lock.state.lock();
        let mut ids: IndexMap<String, ()> = IndexMap::new();
        for id in &state.pending_runs {
            if inner.pending_background.contains(id) {
                ids.insert(id.clone(), ());
            }
        }
        for entry in &state.live {
            for (id, role) in &entry.state.lock().runs {
                if *role == Role::Background {
                    ids.insert(id.clone(), ());
                }
            }
        }
        ids.into_keys().collect()
    }

    /// `activeRuns`: the runs sharing `run`'s interpreter, or every active run of `session`.
    pub fn active_runs(&self, session: &str, run: Option<&str>) -> Vec<String> {
        let inner = self.inner.lock();
        let Some(lock) = inner.locks.get(session) else { return Vec::new() };
        let state = lock.state.lock();
        match run {
            Some(run) => state
                .live
                .iter()
                .find(|entry| entry.state.lock().runs.contains_key(run))
                .map(|entry| entry.state.lock().runs.keys().cloned().collect())
                .unwrap_or_default(),
            None => state.live.iter().flat_map(|entry| entry.state.lock().runs.keys().cloned().collect::<Vec<_>>()).collect(),
        }
    }

    /// The digest of the saved REPL state a cell would start from now, when it is all there is: none while a cell runs
    /// or the warm interpreter holds changes not yet saved (S16: a cell re-run after a restart checks it).
    pub fn base(&self, db: Option<&Database>, session: &str) -> Option<String> {
        let db = db?;
        {
            let inner = self.inner.lock();
            if let Some(lock) = inner.locks.get(session) {
                let state = lock.state.lock();
                if state.acquiring > 0 || !state.live.is_empty() {
                    return None;
                }
            }
            if inner.warm.get(session).is_some_and(|entry| entry.busy() || entry.state.lock().dirty) {
                return None;
            }
        }
        Some(row_digest(db, session))
    }

    /// `isWarm`: whether `session` has a live interpreter in memory.
    pub fn is_warm(&self, session: &str) -> bool {
        self.inner.lock().warm.contains_key(session)
    }

    /// Whether this process has REPL state for `session` in memory (a warm interpreter or a cell under way).
    pub fn knows(&self, session: &str) -> bool {
        let inner = self.inner.lock();
        inner.warm.contains_key(session) || inner.locks.contains_key(session)
    }

    /// `isEmpty`: read-only; whether `session` has no live or restorable REPL state for `mode_key`: no saved row in
    /// that mode and build, or a warm interpreter that replaced state it couldn't restore and has saved nothing since.
    pub fn is_empty(&self, db: &Database, session: &str, mode_key: &str) -> bool {
        {
            let inner = self.inner.lock();
            if let Some(lock) = inner.locks.get(session) {
                let state = lock.state.lock();
                if state.acquiring > 0 || !state.live.is_empty() {
                    return false;
                }
            }
            if let Some(cached) = inner.warm.get(session) {
                if cached.busy() {
                    return false;
                }
                // A live interpreter ran every cell since it started, so a cell that declared nothing lost nothing,
                // unless the interpreter itself replaced state it could not restore (2.6.4).
                if cached.mode_key == mode_key {
                    let state = cached.state.lock();
                    return state.replaced
                        && state.cell_counter == 0
                        && !state.persisted
                        && has_no_user_bindings(&cached.session);
                }
            }
        }
        let metadata = db.with(|c| oc_storage::codemode_repl::metadata(c, session)).ok().flatten();
        let Some(metadata) = metadata else { return true };
        let (mode, build) = oc_storage::codemode_repl::metadata_fields(metadata.as_deref());
        mode.as_deref() != Some(mode_key) || build.as_deref() != Some(build_id())
    }

    /// `releaseSession`: forgets the session and drops its saved state, in the caller's transaction.
    pub fn release_session(&self, c: &rusqlite::Connection, session: &str) -> rusqlite::Result<()> {
        self.forget(session);
        oc_storage::codemode_repl::release_session(c, session)
    }

    /// `releaseFrom`: forgets the session and drops its saved state if its latest cell came at or after `seq`.
    pub fn release_from(&self, c: &rusqlite::Connection, session: &str, seq: i64) -> rusqlite::Result<()> {
        self.forget(session);
        oc_storage::codemode_repl::release_from(c, session, seq)
    }

    /// `fork`: the fork shares the parent's saved state when forked at or after its latest cell.
    pub fn fork(&self, c: &rusqlite::Connection, source: &str, target: &str, through: Option<i64>) -> rusqlite::Result<()> {
        if through.is_none() {
            return Ok(());
        }
        self.forget(target);
        oc_storage::codemode_repl::fork(c, source, target, through)
    }

    /// Keeps the warm cache in step with a committed session event: removal, a revert staged, cleared or committed,
    /// and a fork's target (the SQL ran in the projector).
    pub fn committed(&self, event: &oc_schema::event::SessionEvent) {
        use oc_schema::event::SessionEvent as E;
        match event {
            E::Deleted { session_id }
            | E::RevertStaged { session_id, .. }
            | E::RevertCleared { session_id }
            | E::RevertCommitted { session_id, .. }
            | E::Forked { session_id, .. } => {
                if self.knows(session_id) {
                    self.forget(session_id);
                }
            }
            _ => {}
        }
    }

    // --- Running a cell ---

    /// `program(input).run()`: runs one cell on the session's interpreter, warm, restored from SQLite or new.
    /// Dropping the future interrupts the cell.
    pub async fn run(self: &Arc<Self>, cell: Cell) -> ExecResult {
        self.ensure_sweeper();
        let session_id = cell.session_id.clone();
        let run_id = cell.run_id.clone();
        let lock = self.lock_for(&session_id);
        {
            let mut state = lock.state.lock();
            state.acquiring += 1;
            state.pending_runs.insert(run_id.clone());
        }
        let acquiring = Acquiring { repl: self.clone(), lock: lock.clone(), session_id: session_id.clone(), run_id: run_id.clone() };
        let entry = {
            let _permit = lock.gate.lock().await;
            let entry = match self.prepare(&lock, &cell).await {
                Ok(entry) => entry,
                Err(message) => return failure(message),
            };
            lock.state.lock().live.push(entry.clone());
            lock.state.lock().pending_runs.remove(&run_id);
            let role = if self.inner.lock().pending_background.remove(&run_id) { Role::Background } else { Role::Foreground };
            entry.state.lock().runs.insert(run_id.clone(), role);
            // A journaled cell can be re-run after a restart only on the saved state it started from, by itself.
            let (others, dirty) = {
                let state = entry.state.lock();
                (state.runs.keys().filter(|id| **id != run_id).cloned().collect::<Vec<_>>(), state.dirty)
            };
            if let Some(journal) = &cell.journal {
                match (&cell.db, others.is_empty() && !dirty && lock.state.lock().live.len() == 1) {
                    (Some(db), true) => *journal.base.lock() = Some(row_digest(db, &session_id)),
                    _ => journal.unsaveable(SHARED),
                }
            }
            for other in &others {
                if let Some(journal) = crate::codemode_runs::journal(other) {
                    journal.unsaveable(SHARED);
                    *journal.base.lock() = None;
                }
            }
            entry
        };
        drop(acquiring);
        let mut guard = RunGuard {
            repl: self.clone(),
            lock: lock.clone(),
            entry: entry.clone(),
            session_id: session_id.clone(),
            run_id: run_id.clone(),
            blob_failed: false,
            done: false,
        };
        entry.router.targets.lock().insert(run_id.clone(), Arc::new(Target::new(cell.runtime.host.clone(), &cell.runtime.extensions)));
        struct Unroute(Arc<Router>, String);
        impl Drop for Unroute {
            fn drop(&mut self) {
                self.0.targets.lock().remove(&self.1);
            }
        }
        let _unroute = Unroute(entry.router.clone(), run_id.clone());
        let recorder = cell.journal.as_ref().map(|journal| journal.recorder.clone());
        let options = CellOptions { bindings: cell.bindings.clone(), run_id: Some(run_id.clone()), recorder };
        let raw = entry.session.eval(&cell.code, options).await;
        let blob_failed = entry.store.failed.lock().take();
        let outcome = match blob_failed {
            Some(message) => {
                guard.blob_failed = true;
                // A blob SQLite failed to read may still be there: the saved state stays (2.5.1, #69186).
                let keep_rows = entry.store.read_error.lock().is_some();
                self.invalidate(&lock, &entry, &session_id, cell.db.as_ref().filter(|_| !keep_rows)).await;
                failure(message)
            }
            None => {
                // A cell that failed to parse stopped before any of it ran or any binding changed, so there is
                // nothing new to save; a SyntaxError the program raised as it ran still saves (2.5.1, #69036).
                let failed_before_run = matches!(
                    &raw,
                    ExecResult::Failure { error, logs: None, tool_calls, .. }
                        if error.kind == DiagnosticKind::ParseError && tool_calls.is_empty()
                );
                let outcome = match (raw, &cell.on_parse_error) {
                    (ExecResult::Failure { error, logs, truncated, tool_calls }, Some(explain)) => {
                        ExecResult::Failure { error: explain(error), logs, truncated, tool_calls }
                    }
                    (raw, _) => raw,
                };
                if !failed_before_run && lock.epoch() == entry.epoch {
                    let mut state = entry.state.lock();
                    state.dirty = true;
                    if let Some(message) = &cell.message_id {
                        state.pending_messages.insert(message.clone());
                    }
                }
                outcome
            }
        };
        guard.done = true;
        // The release runs to its end whatever becomes of this future, as upstream's runs uninterruptibly: a call
        // stopped while it commits must not leave the run counted on its interpreter, or the session would look busy
        // (never empty, no saved base) for as long as this process lives.
        let release = self.clone().release(lock, entry, session_id, run_id, guard.blob_failed);
        let _ = tokio::spawn(release).await;
        outcome
    }

    /// A blob the cell needed is gone: the REPL's state can't be trusted, so it starts afresh (its saved state too,
    /// unless a sibling cell may still load from it).
    async fn invalidate(&self, lock: &Arc<SessionLock>, entry: &Arc<Entry>, session: &str, db: Option<&Database>) {
        let _permit = lock.gate.lock().await;
        {
            let mut state = lock.state.lock();
            if state.epoch != entry.epoch {
                return;
            }
            state.epoch += 1;
        }
        {
            let mut inner = self.inner.lock();
            if inner.warm.get(session).is_some_and(|warm| Arc::ptr_eq(warm, entry)) {
                inner.warm.shift_remove(session);
            }
        }
        if let Some(db) = db {
            let alone = entry.state.lock().runs.len() <= 1 && lock.state.lock().live.len() <= 1;
            if alone {
                delete_persisted(db, session);
            } else {
                entry.state.lock().pending_cleanup = true;
            }
        }
    }

    /// The run lease's release: commits the state once no cell runs on it, and cleans up a deferred delete.
    async fn release(self: Arc<Self>, lock: Arc<SessionLock>, entry: Arc<Entry>, session: String, run: String, blob_failed: bool) {
        self.inner.lock().pending_background.remove(&run);
        let idle = {
            let mut state = entry.state.lock();
            state.runs.shift_remove(&run);
            state.runs.is_empty()
        };
        let invalidated = blob_failed || lock.epoch() != entry.epoch;
        let is_warm = |repl: &Repl| repl.inner.lock().warm.get(&session).is_some_and(|warm| Arc::ptr_eq(warm, &entry));
        if invalidated && idle {
            if is_warm(&self) {
                self.inner.lock().warm.shift_remove(&session);
            }
            entry.store.pending.lock().clear();
        }
        let dirty = entry.state.lock().dirty;
        if !invalidated && dirty && idle && is_warm(&self) {
            self.commit_if_idle(&lock, &session, &entry).await;
        }
        let cleanup = {
            let state = entry.state.lock();
            state.pending_cleanup && state.runs.is_empty() && entry.db.is_some()
        } && !self.inner.lock().warm.contains_key(&session);
        if cleanup {
            let _permit = lock.gate.lock().await;
            let go = {
                let mut state = entry.state.lock();
                let go = state.pending_cleanup && state.runs.is_empty() && lock.state.lock().live.len() <= 1;
                if go {
                    state.pending_cleanup = false;
                }
                go
            };
            if go && !self.inner.lock().warm.contains_key(&session) {
                if let Some(db) = &entry.db {
                    delete_persisted(db, &session);
                }
            }
        }
        if !entry.busy() {
            entry.state.lock().last_used = self.now();
        }
        lock.detach_if_idle(&entry);
        self.drop_lock_if_idle(&session, &lock);
        self.evict_if_needed(&session);
    }

    /// `commitEntryIfIdle`.
    async fn commit_if_idle(&self, lock: &Arc<SessionLock>, session: &str, entry: &Arc<Entry>) {
        entry.state.lock().committing += 1;
        {
            let _permit = lock.gate.lock().await;
            let skip = {
                let state = entry.state.lock();
                lock.epoch() != entry.epoch || !state.runs.is_empty() || !state.dirty
            } || !self.inner.lock().warm.get(session).is_some_and(|warm| Arc::ptr_eq(warm, entry));
            if !skip {
                self.commit(lock, session, entry).await;
            }
        }
        entry.state.lock().committing -= 1;
        lock.detach_if_idle(entry);
        self.drop_lock_if_idle(session, lock);
    }

    /// `commitEntry`: unloads cold bindings and saves the root snapshot (and the blobs it refers to).
    async fn commit(&self, lock: &Arc<SessionLock>, session: &str, entry: &Arc<Entry>) {
        if !self.is_current(lock, session, entry) {
            return;
        }
        let fresh = {
            let state = entry.state.lock();
            !state.persisted && state.cell_counter == 0
        };
        if fresh && has_no_user_bindings(&entry.session) {
            {
                let mut state = entry.state.lock();
                state.dirty = false;
                state.pending_messages.clear();
            }
            if self.is_current(lock, session, entry) {
                self.touch(session, entry);
            }
            self.evict_if_needed(session);
            return;
        }
        // Without a database nothing is unloaded: the blobs would only move within memory (2.5.1).
        if entry.db.is_some() {
            self.unload_cold(session, entry).await;
            if !self.is_current(lock, session, entry) {
                return;
            }
        }
        let saved = entry.session.save_snapshot(None).await;
        if !self.is_current(lock, session, entry) {
            return;
        }
        // A failed save or write leaves the entry dirty with its pending messages, so the next commit tries again
        // (2.5.1, #69186).
        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                tracing::warn!(sessionID = session, cause = %error, "failed to capture Code Mode REPL snapshot");
                self.touch(session, entry);
                self.evict_if_needed(session);
                return;
            }
        };
        let Some(db) = &entry.db else {
            {
                let mut state = entry.state.lock();
                state.bytes = WARM_SESSION_OVERHEAD_BYTES + saved.bytes.len() as u64;
                state.dirty = false;
                state.pending_messages.clear();
            }
            self.touch(session, entry);
            self.evict_if_needed(session);
            return;
        };
        let compressed = compress_async(session, saved.bytes.clone()).await;
        let (mut visible, ids) = {
            let state = entry.state.lock();
            (state.max_visible_seq, state.pending_messages.iter().cloned().collect::<Vec<_>>())
        };
        let seqs = if ids.is_empty() {
            Ok(Vec::new())
        } else {
            db.with(|c| {
                let mut statement = c.prepare("SELECT seq FROM session_message WHERE session_id = ? AND id = ?")?;
                let mut out = Vec::new();
                for id in &ids {
                    if let Some(seq) = statement.query_row(rusqlite::params![session, id], |r| r.get::<_, i64>(0)).optional()? {
                        out.push(seq);
                    }
                }
                Ok(out)
            })
        };
        let persisted = match seqs {
            Err(error) => Err(error),
            Ok(seqs) => {
                for seq in seqs {
                    visible = visible.max(seq);
                }
                if !self.is_current(lock, session, entry) {
                    return;
                }
                self.save_row(db, session, entry, visible, &saved, &compressed)
            }
        };
        match persisted {
            Ok(()) => {
                let mut state = entry.state.lock();
                state.max_visible_seq = visible;
                state.bytes = WARM_SESSION_OVERHEAD_BYTES + saved.bytes.len() as u64;
                state.persisted = true;
                state.dirty = false;
                state.pending_messages.clear();
            }
            Err(error) => {
                tracing::warn!(sessionID = session, bytes = saved.bytes.len(), cause = %error, "failed to persist Code Mode REPL snapshot");
            }
        }
        if self.is_current(lock, session, entry) {
            self.touch(session, entry);
        }
        self.evict_if_needed(session);
    }

    /// `unloadCold`: the interpreter picks what to unload (`session.trim()`, 2.5.1): groups no binding of which the
    /// latest cell used, estimated big enough to be worth a blob; groups sharing state with bindings in use stay.
    async fn unload_cold(&self, session: &str, entry: &Arc<Entry>) {
        entry.state.lock().cell_counter += 1;
        let Ok(trimmed) = entry.session.trim(TrimOptions::default()).await else { return };
        if trimmed.unloaded.is_empty() && trimmed.skipped.is_empty() && trimmed.reloads == 0 {
            return;
        }
        tracing::debug!(
            sessionID = session,
            unloaded = trimmed.unloaded.len(),
            unloadedBytes = trimmed.unloaded.iter().map(|group| group.bytes).sum::<usize>(),
            skipped = trimmed.skipped.len(),
            reloads = trimmed.reloads,
            "trimmed Code Mode REPL"
        );
    }

    /// `saveRow`.
    /// The refs are the store keys the snapshot names (`header.session.storeKeys`, 2.5.1), islands only an orphaned or
    /// redeclared cell still holds included, so no blob the snapshot needs is pruned.
    fn save_row(
        &self,
        db: &Database,
        session: &str,
        entry: &Arc<Entry>,
        visible: i64,
        saved: &oc_codemode::session::SavedSession,
        compressed: &[u8],
    ) -> anyhow::Result<()> {
        let raw = &saved.bytes;
        let metadata = oc_storage::codemode_repl::metadata_json(&entry.mode_key, build_id());
        let next: HashSet<String> = saved.store_keys.iter().cloned().collect();
        let staged: Vec<oc_storage::codemode_repl::Staged> = entry
            .store
            .pending
            .lock()
            .iter()
            .filter(|(hash, _)| next.contains(*hash))
            .map(|(hash, (bytes, data))| oc_storage::codemode_repl::Staged { hash: hash.clone(), bytes: *bytes, data: data.clone() })
            .collect();
        let previous = entry.store.committed.lock().clone();
        let now = oc_storage::db::now_ms();
        db.immediate(|c| {
            oc_storage::codemode_repl::save(
                c,
                &oc_storage::codemode_repl::Save {
                    session,
                    visible_seq: visible,
                    root_blob: compressed,
                    bytes: raw.len() as i64,
                    metadata: &metadata,
                    now,
                    staged: &staged,
                    next: &next,
                    previous: previous.as_ref(),
                },
            )?;
            Ok(())
        })?;
        entry.store.pending.lock().clear();
        *entry.store.committed.lock() = Some(next);
        Ok(())
    }

    fn make_entry(
        &self,
        init: EntryInit,
    ) -> Arc<Entry> {
        Arc::new(Entry {
            session: init.session,
            router: init.router,
            runtime_key: init.runtime_key,
            mode_key: init.mode_key,
            store: init.store,
            db: init.db,
            epoch: init.epoch,
            state: Mutex::new(EntryState {
                location: init.location,
                subagent: init.subagent,
                last_used: self.now(),
                bytes: init.bytes,
                cell_counter: init.cell_counter,
                dirty: init.dirty,
                persisted: init.persisted,
                replaced: init.replaced,
                pending_cleanup: false,
                max_visible_seq: init.max_visible_seq,
                committing: 0,
                runs: IndexMap::new(),
                pending_messages: init.pending_messages,
            }),
        })
    }

    /// `clearPersistedIfIdle`: drops the saved state unless an older cell can still load from it.
    fn clear_persisted_if_idle(&self, db: Option<&Database>, lock: &SessionLock, session: &str) -> bool {
        if !lock.state.lock().live.is_empty() {
            return false;
        }
        if let Some(db) = db {
            delete_persisted(db, session);
        }
        true
    }

    /// The `prepare` of `program`: the session's warm interpreter, moved onto a new tool inventory if it changed,
    /// else one restored from SQLite, else a new one.
    async fn prepare(&self, lock: &Arc<SessionLock>, cell: &Cell) -> Result<Arc<Entry>, String> {
        let session_id = &cell.session_id;
        let mut epoch = lock.epoch();
        let location = cell.location.as_deref().map(crate::location::canonical_directory);
        let mut replaced = false;
        let cached = self.inner.lock().warm.get(session_id).cloned();
        if let Some(cached) = cached.filter(|cached| cached.epoch == epoch) {
            {
                let mut state = cached.state.lock();
                if location.is_some() {
                    state.location = location.clone();
                }
                if let Some(subagent) = cell.subagent {
                    state.subagent = subagent;
                }
            }
            if cached.runtime_key == cell.runtime.key && cached.mode_key == cell.mode_key {
                self.evict_if_needed(session_id);
                return Ok(cached);
            }
            if cached.mode_key == cell.mode_key && cached.busy() {
                // Another cell runs on this interpreter: the move onto the new inventory waits.
                self.evict_if_needed(session_id);
                return Ok(cached);
            }
            if cached.mode_key == cell.mode_key {
                // The tool inventory changed (an MCP server came or went): the state moves onto a new interpreter,
                // every group that can go unloaded first (`trim({ all: true })`, 2.5.1).
                let _ = cached.session.trim(TrimOptions { all: true, ..Default::default() }).await;
                if let Ok(saved) = cached.session.save(None).await
                    && let Ok(interpreter) = cell.runtime.interpreter(&cached.router)
                {
                    cached.store.read_error.lock().take();
                    let options = SessionOptions { store: Some(Arc::new(StoreHandle(cached.store.clone()))), ..Default::default() };
                    let restored = interpreter.restore_session(&saved, options);
                    // A blob SQLite failed to read fails the cell rather than start the REPL empty (2.5.1, #69186).
                    if restored.is_err()
                        && let Some(error) = cached.store.read_error.lock().clone()
                    {
                        tracing::warn!(sessionID = %session_id, cause = %error, "failed to read Code Mode REPL blob during runtime swap");
                        return Err(error);
                    }
                    if let Ok(restored) = restored {
                        // The trim and save yield, so a revert or forget can land meanwhile: don't revive what it
                        // dropped.
                        if lock.epoch() != epoch {
                            return Err(RESET.into());
                        }
                        let state = cached.state.lock();
                        let next = self.make_entry(EntryInit {
                            session: restored,
                            router: cached.router.clone(),
                            runtime_key: cell.runtime.key.clone(),
                            mode_key: cell.mode_key.clone(),
                            store: cached.store.clone(),
                            db: cell.db.clone(),
                            location: location.clone().or(state.location.clone()),
                            subagent: cell.subagent.unwrap_or(state.subagent),
                            bytes: state.bytes,
                            cell_counter: state.cell_counter,
                            epoch,
                            dirty: state.dirty,
                            persisted: state.persisted,
                            replaced: false,
                            max_visible_seq: state.max_visible_seq,
                            pending_messages: state.pending_messages.clone(),
                        });
                        drop(state);
                        self.touch(session_id, &next);
                        self.evict_if_needed(session_id);
                        return Ok(next);
                    }
                }
            }
            self.inner.lock().warm.shift_remove(session_id);
            lock.detach_if_idle(&cached);
            replaced = cached.mode_key == cell.mode_key;
            epoch = {
                let mut state = lock.state.lock();
                state.epoch += 1;
                state.epoch
            };
            // An older cell may still load from the saved blobs: then the next save prunes them instead.
            self.clear_persisted_if_idle(cell.db.as_ref(), lock, session_id);
        }

        let mut cleared = true;
        if let Some(db) = &cell.db {
            // A row SQLite failed to read fails the cell: starting empty would overwrite it at the next save.
            let row = db.with(|c| oc_storage::codemode_repl::row(c, session_id)).map_err(|error| format!("{error:#}"))?;
            if let Some(row) = row {
                let store = Store::new(session_id, Some(db.clone()), None);
                let (mode, build) = row.mode_and_build();
                let current = mode.as_deref() == Some(cell.mode_key.as_str()) && build.as_deref() == Some(build_id());
                // Rows from another mode or build are discarded below, so they aren't decompressed (2.6.4).
                let raw = if current { decompress_async(session_id, row.root_blob.clone()).await } else { None };
                let router = Arc::new(Router::default());
                let restored = raw.and_then(|raw| {
                    cell.runtime.interpreter(&router).ok().and_then(|interpreter| {
                        let options = SessionOptions { store: Some(Arc::new(StoreHandle(store.clone()))), ..Default::default() };
                        interpreter.restore_session(&raw, options).ok()
                    })
                });
                // Even a row that failed to load must not be cleared below once a reset may have replaced it.
                if lock.epoch() != epoch {
                    return Err(RESET.into());
                }
                if restored.is_none()
                    && let Some(error) = store.read_error.lock().clone()
                {
                    tracing::warn!(sessionID = %session_id, cause = %error, "failed to read Code Mode REPL blob during restore");
                    return Err(error);
                }
                if let Some(session) = restored {
                    let cell_counter = max_last_cell(&session.bindings());
                    let entry = self.make_entry(EntryInit {
                        session,
                        router,
                        runtime_key: cell.runtime.key.clone(),
                        mode_key: cell.mode_key.clone(),
                        store,
                        db: Some(db.clone()),
                        location: location.clone(),
                        subagent: cell.subagent.unwrap_or(false),
                        bytes: WARM_SESSION_OVERHEAD_BYTES + row.bytes.max(0) as u64,
                        cell_counter,
                        epoch,
                        dirty: false,
                        persisted: true,
                        replaced: false,
                        max_visible_seq: row.visible_seq,
                        pending_messages: HashSet::new(),
                    });
                    self.touch(session_id, &entry);
                    self.evict_if_needed(session_id);
                    return Ok(entry);
                }
                // A current row looks restorable before the cell, so the fresh REPL replacing it reads as empty.
                replaced |= current;
                cleared = self.clear_persisted_if_idle(Some(db), lock, session_id);
            }
        }

        // With rows from an older interpreter possibly left, the next save reads and prunes the refs.
        let store = Store::new(session_id, cell.db.clone(), cleared.then(HashSet::new));
        let router = Arc::new(Router::default());
        let interpreter = cell.runtime.interpreter(&router)?;
        // A session refuses an extension global named `globalThis` (2.6.4).
        let session = interpreter
            .try_session(SessionOptions {
                run_id: Some(cell.run_id.clone()),
                store: Some(Arc::new(StoreHandle(store.clone()))),
                ..Default::default()
            })
            .map_err(|error| error.0)?;
        let entry = self.make_entry(EntryInit {
            session,
            router,
            runtime_key: cell.runtime.key.clone(),
            mode_key: cell.mode_key.clone(),
            store,
            db: cell.db.clone(),
            location,
            subagent: cell.subagent.unwrap_or(false),
            bytes: WARM_SESSION_OVERHEAD_BYTES,
            cell_counter: 0,
            epoch,
            dirty: false,
            persisted: false,
            replaced,
            max_visible_seq: 0,
            pending_messages: HashSet::new(),
        });
        self.touch(session_id, &entry);
        self.evict_if_needed(session_id);
        Ok(entry)
    }
}

struct EntryInit {
    session: Session,
    router: Arc<Router>,
    runtime_key: String,
    mode_key: String,
    store: Arc<Store>,
    db: Option<Database>,
    location: Option<String>,
    subagent: bool,
    bytes: u64,
    cell_counter: u32,
    epoch: u64,
    dirty: bool,
    persisted: bool,
    replaced: bool,
    max_visible_seq: i64,
    pending_messages: HashSet<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_keys_and_run_ids() {
        assert_eq!(mode_key(false), "full:plain");
        assert_eq!(mode_key(true), "full:agents");
        assert_eq!(run_of(Some("cmr_1:0")), Some("cmr_1".into()));
        assert_eq!(run_of(Some("a:b:3")), Some("a:b".into()));
        assert_eq!(run_of(None), None);
    }
}
