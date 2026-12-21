//! Public API: build a runtime over tools and run programs. Port of `codemode.ts` and `interpreter/execute.ts`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

use crate::data::{json_number, to_boundary};
use crate::host::{Extension, Host};
use crate::interp::errors::{Diagnostic, DiagnosticKind, Thrown};
use crate::interp::eval::Frame;
use crate::interp::runner::Outcome;
use crate::interp::globals::{globals, normalize_error, GLOBAL_NAMES};
use crate::interp::{new_env, set_rt, Binding, Builtins, Interp, Interrupt, Site};
use crate::tool_runtime::{Prepared, ToolDescription, ToolEntry, ToolRuntime};

/// Resource budgets enforced during each execution. No defaults: absent means unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExecutionLimits {
    /// Wall-clock milliseconds before interruption (safe integer >= 1).
    pub timeout_ms: Option<f64>,
    /// Maximum number of admitted tool calls (safe integer >= 0).
    pub max_tool_calls: Option<f64>,
    /// Maximum UTF-8 bytes retained from the result and logs; warnings have a separate equal budget.
    pub max_output_bytes: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ResolvedLimits {
    timeout_ms: Option<u64>,
    max_tool_calls: Option<usize>,
    max_output_bytes: Option<usize>,
}

/// Errors constructing a runtime (upstream throws `RangeError`/`TypeError` from `CodeMode.make`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodeModeError {
    #[error("{0}")]
    Range(String),
    #[error("{0}")]
    Type(String),
}

fn validate(name: &str, value: Option<f64>, minimum: f64) -> Result<Option<f64>, CodeModeError> {
    if let Some(v) = value
        && (!(v.is_finite() && v.fract() == 0.0 && v.abs() <= 9007199254740991.0) || v < minimum)
    {
        return Err(CodeModeError::Range(format!("{name} must be a safe integer greater than or equal to {minimum}.")));
    }
    Ok(value)
}

/// A tool call admitted during an execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub name: String,
}

/// The structured success or diagnostic returned by an execution. Program failures are data.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecResult {
    Success {
        value: Json,
        warnings: Option<Vec<Diagnostic>>,
        logs: Option<Vec<String>>,
        truncated: bool,
        tool_calls: Vec<ToolCall>,
    },
    Failure {
        error: Diagnostic,
        logs: Option<Vec<String>>,
        truncated: bool,
        tool_calls: Vec<ToolCall>,
    },
}

impl ExecResult {
    pub fn ok(&self) -> bool {
        matches!(self, ExecResult::Success { .. })
    }
    pub fn logs(&self) -> Option<&Vec<String>> {
        match self {
            ExecResult::Success { logs, .. } | ExecResult::Failure { logs, .. } => logs.as_ref(),
        }
    }
    pub fn tool_calls(&self) -> &[ToolCall] {
        match self {
            ExecResult::Success { tool_calls, .. } | ExecResult::Failure { tool_calls, .. } => tool_calls,
        }
    }
    /// The upstream `CodeMode.Result` JSON shape, key order included.
    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        let calls = Json::Array(self.tool_calls().iter().map(|c| serde_json::json!({ "name": c.name })).collect());
        match self {
            ExecResult::Success { value, warnings, logs, truncated, .. } => {
                map.insert("ok".into(), Json::Bool(true));
                map.insert("value".into(), value.clone());
                if let Some(w) = warnings {
                    map.insert("warnings".into(), serde_json::to_value(w).unwrap());
                }
                if let Some(l) = logs {
                    map.insert("logs".into(), serde_json::to_value(l).unwrap());
                }
                if *truncated {
                    map.insert("truncated".into(), Json::Bool(true));
                }
            }
            ExecResult::Failure { error, logs, truncated, .. } => {
                map.insert("ok".into(), Json::Bool(false));
                map.insert("error".into(), serde_json::to_value(error).unwrap());
                if let Some(l) = logs {
                    map.insert("logs".into(), serde_json::to_value(l).unwrap());
                }
                if *truncated {
                    map.insert("truncated".into(), Json::Bool(true));
                }
            }
        }
        map.insert("toolCalls".into(), calls);
        Json::Object(map)
    }
}

/// Extra program globals built inside the interpreter thread (test harnesses only).
#[doc(hidden)]
pub type GlobalsFactory = Arc<dyn Fn(&crate::interp::Rt) -> Vec<(String, crate::value::Value)> + Send + Sync>;

/// Options for one run (upstream `RunOptions`).
#[derive(Clone, Default)]
pub struct RunOptions {
    /// Which of the runtime's extensions the run gets as globals; all of them when `None`. See
    /// [`CodeMode::select_extensions`].
    pub extensions: Option<Vec<Arc<dyn Extension>>>,
}

/// A reusable confined runtime over explicit tools.
#[derive(Clone)]
pub struct CodeMode {
    prepared: Arc<Prepared>,
    host: Arc<dyn Host>,
    /// Every extension the runtime was made with.
    extensions: Arc<Vec<Arc<dyn Extension>>>,
    /// The ones its runs get (see `select_extensions`).
    run_extensions: Arc<Vec<Arc<dyn Extension>>>,
    limits: ResolvedLimits,
    globals: Option<GlobalsFactory>,
    /// Read-only JSON values bound in the program's outer global scope (upstream `execute(code, bindings)`).
    bindings: Arc<Vec<(String, Json)>>,
    /// What a run records (and replays first) for resume by replay.
    recorder: Option<Arc<crate::replay::Recorder>>,
    /// Programs are TypeScript, with type-only syntax erased (2.6.4's `Language.make({ typescript: true })`).
    typescript: bool,
    /// ArrayBuffers cross to and from extensions as ArrayBuffers (2.6.4's `translate.arrayBuffers: "preserve"`), not
    /// as Uint8Arrays.
    preserve_array_buffers: bool,
}

/// Interpreter threads get a large stack: evaluation recursion is deep (call depth limit 10 000).
const STACK_SIZE: usize = 1 << 30;

impl CodeMode {
    /// Creates a runtime (upstream `CodeMode.make`).
    pub fn new(
        tools: Vec<ToolEntry>,
        host: Arc<dyn Host>,
        extensions: Vec<Arc<dyn Extension>>,
        limits: ExecutionLimits,
    ) -> Result<CodeMode, CodeModeError> {
        let prepared = Prepared::new(tools).map_err(CodeModeError::Type)?;
        let resolved = ResolvedLimits {
            timeout_ms: validate("timeoutMs", limits.timeout_ms, 1.0)?.map(|v| v as u64),
            max_tool_calls: validate("maxToolCalls", limits.max_tool_calls, 0.0)?.map(|v| v as usize),
            max_output_bytes: validate("maxOutputBytes", limits.max_output_bytes, 0.0)?.map(|v| v as usize),
        };
        let mut bound: Vec<String> = GLOBAL_NAMES.iter().map(|s| s.to_string()).collect();
        for extension in &extensions {
            for (name, value) in extension.values() {
                if !crate::interp::extensions::is_global_value(&value) {
                    return Err(CodeModeError::Type(format!(
                        "Extension \"{}\" global \"{name}\" must be a function or an object.",
                        extension.name()
                    )));
                }
                if bound.contains(&name) {
                    return Err(CodeModeError::Type(format!(
                        "Extension \"{}\" global \"{name}\" is already defined.",
                        extension.name()
                    )));
                }
                bound.push(name);
            }
        }
        let extensions = Arc::new(extensions);
        Ok(CodeMode {
            prepared: Arc::new(prepared),
            host,
            run_extensions: extensions.clone(),
            extensions,
            limits: resolved,
            globals: None,
            bindings: Arc::new(Vec::new()),
            recorder: None,
            typescript: true,
            preserve_array_buffers: true,
        })
    }

    /// The same runtime with only some of its extensions as globals in its runs (upstream 2.3.1 `RunOptions.extensions`,
    /// #64482); all of them by default. Each must be one the runtime was made with (the same `Arc`), else
    /// `Extension "<name>" isn't one this runtime was made with.` They keep the runtime's order, whatever order they
    /// are given in. Tools, limits and bindings are shared.
    pub fn select_extensions(&self, selected: &[Arc<dyn Extension>]) -> Result<CodeMode, CodeModeError> {
        for extension in selected {
            if !self.extensions.iter().any(|known| Arc::ptr_eq(known, extension)) {
                return Err(CodeModeError::Type(format!(
                    "Extension \"{}\" isn't one this runtime was made with.",
                    extension.name()
                )));
            }
        }
        let picked = self.extensions.iter().filter(|known| selected.iter().any(|e| Arc::ptr_eq(known, e))).cloned();
        Ok(CodeMode { run_extensions: Arc::new(picked.collect()), ..self.clone() })
    }

    /// As [`CodeMode::select_extensions`], naming the extensions (each name must be one of the runtime's).
    pub fn select_extensions_named(&self, names: &[&str]) -> Result<CodeMode, CodeModeError> {
        if let Some(missing) = names.iter().find(|name| !self.extensions.iter().any(|e| e.name() == **name)) {
            return Err(CodeModeError::Type(format!("Extension \"{missing}\" isn't one this runtime was made with.")));
        }
        let picked = self.extensions.iter().filter(|e| names.contains(&e.name())).cloned();
        Ok(CodeMode { run_extensions: Arc::new(picked.collect()), ..self.clone() })
    }

    /// Runs one program with options for this run (upstream `Runtime.execute(code, bindings, options)`): the same as
    /// `select_extensions(..)?.execute(code)`.
    pub async fn execute_with(&self, code: &str, options: &RunOptions) -> Result<ExecResult, CodeModeError> {
        let runtime = match &options.extensions {
            Some(selected) => self.select_extensions(selected)?,
            None => self.clone(),
        };
        Ok(runtime.execute(code).await)
    }

    /// Adds host-defined program globals (like upstream `executeProgram`'s `globals`); used by test harnesses.
    #[doc(hidden)]
    pub fn with_program_globals(mut self, factory: GlobalsFactory) -> CodeMode {
        self.globals = Some(factory);
        self
    }

    /// Binds read-only JSON values in the program's outer global scope, shadowable by top-level declarations
    /// (upstream `Runtime.execute(code, bindings)`).
    pub fn with_bindings(mut self, bindings: Vec<(String, Json)>) -> CodeMode {
        self.bindings = Arc::new(bindings);
        self
    }

    /// Records the run's draws and settlement order in `recorder`, replaying what it already holds first (resume by
    /// replay). A replay that diverges ends the run with an `ExecutionFailure`; the recorder says why.
    pub fn with_recorder(mut self, recorder: Arc<crate::replay::Recorder>) -> CodeMode {
        self.recorder = Some(recorder);
        self
    }

    /// Whether programs are TypeScript (the default, as 2.6.4 makes every runtime) or plain JavaScript, as before 2.6.4;
    /// the older upstream corpora replay as JavaScript.
    pub fn with_typescript(mut self, typescript: bool) -> CodeMode {
        self.typescript = typescript;
        self
    }

    /// Whether ArrayBuffers cross to and from extensions as ArrayBuffers (the default, as 2.6.4's Code Mode translates
    /// them) or as Uint8Arrays, as before 2.6.4; the older upstream corpora replay with the latter.
    pub fn with_preserved_array_buffers(mut self, preserve: bool) -> CodeMode {
        self.preserve_array_buffers = preserve;
        self
    }

    /// Structured tool descriptions (path, description, generated signature), sorted by path.
    pub fn catalog(&self) -> Vec<ToolDescription> {
        self.prepared.catalog()
    }

    /// Runs one program. The future is `Send`; the interpreter runs on a dedicated thread and host futures are
    /// polled there inside the caller's tokio runtime context. Dropping the future interrupts the execution.
    pub async fn execute(&self, code: &str) -> ExecResult {
        if code.trim_matches(|c: char| (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16)).is_empty() {
            return ExecResult::Failure {
                error: Diagnostic::new(DiagnosticKind::ParseError, "Code cannot be empty."),
                logs: None,
                truncated: false,
                tool_calls: Vec::new(),
            };
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = CancelOnDrop(cancelled.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let this = self.clone();
        let code = code.to_string();
        let handle = tokio::runtime::Handle::try_current().ok();
        let spawned = std::thread::Builder::new().name("codemode".into()).stack_size(STACK_SIZE).spawn(move || {
            let _enter = handle.as_ref().map(|h| h.enter());
            let result = this.run_on_thread(&code, cancelled);
            let _ = tx.send(result);
        });
        if spawned.is_err() {
            return ExecResult::Failure {
                error: Diagnostic::new(DiagnosticKind::ExecutionFailure, "Unable to start the interpreter thread."),
                logs: None,
                truncated: false,
                tool_calls: Vec::new(),
            };
        }
        let result = rx.await.unwrap_or_else(|_| ExecResult::Failure {
            error: Diagnostic::new(DiagnosticKind::ExecutionFailure, "The interpreter thread stopped unexpectedly."),
            logs: None,
            truncated: false,
            tool_calls: Vec::new(),
        });
        drop(guard);
        result
    }

    /// Runs a program synchronously on the current thread (blocking). Prefer [`CodeMode::execute`].
    pub fn execute_blocking(&self, code: &str) -> ExecResult {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        rt.block_on(self.execute(code))
    }

    fn run_on_thread(&self, code: &str, cancelled: Arc<AtomicBool>) -> ExecResult {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_program(code, cancelled)));
        let result = result.unwrap_or_else(|_| ExecResult::Failure {
            error: Diagnostic::new(DiagnosticKind::ExecutionFailure, "The interpreter failed unexpectedly."),
            logs: None,
            truncated: false,
            tool_calls: Vec::new(),
        });
        // Break reference cycles so every object of this run is released.
        if let Some(rt) = crate::interp::current_rt() {
            rt.runner.teardown();
            rt.hosted.borrow_mut().clear();
        }
        set_rt(None);
        crate::interp::teardown_envs();
        crate::object::clear_companions();
        crate::object::teardown_registry();
        match self.limits.max_output_bytes {
            Some(max) => bound_output(result, max),
            None => result,
        }
    }

    fn make_rt(
        &self,
        source: &str,
        deadline: Option<Instant>,
        cancelled: Arc<AtomicBool>,
        runner: crate::interp::runner::Runner,
        session: Option<Rc<crate::session::Shared>>,
    ) -> Rc<Interp> {
        let in_session = session.is_some();
        Rc::new(Interp {
            builtins: Builtins::new(),
            runner,
            tools: ToolRuntime::new(self.prepared.clone(), self.host.clone(), self.limits.max_tool_calls),
            logs: RefCell::new(Vec::new()),
            templates: RefCell::new(HashMap::new()),
            global: RefCell::new(None),
            interrupt: Interrupt {
                deadline: Cell::new(deadline),
                cancelled: RefCell::new(cancelled),
                counter: Cell::new(0),
                fired: Cell::new(false),
            },
            extensions: self.run_extensions.as_ref().clone(),
            var_names: RefCell::new(HashMap::new()),
            arguments_use: RefCell::new(HashMap::new()),
            modules: RefCell::new(HashMap::new()),
            namespaces: RefCell::new(HashMap::new()),
            hosted: RefCell::new(HashMap::new()),
            tags: RefCell::new(Vec::new()),
            console: RefCell::new(Default::default()),
            source: source.encode_utf16().collect(),
            typescript: self.typescript && !in_session,
            preserve_array_buffers: self.preserve_array_buffers,
            array_text: RefCell::new(None),
            session,
            bound: RefCell::new(HashMap::new()),
            recorders: RefCell::new(match &self.recorder {
                Some(recorder) if !in_session => HashMap::from([(0, recorder.clone())]),
                _ => HashMap::new(),
            }),
        })
    }

    /// The global scope of a run: `this`, the built-ins, the bindings, the extensions' globals and the harness's.
    fn build_global(&self, rt: &Rc<Interp>, bindings: &[(String, Json)]) -> Result<crate::interp::Env, Diagnostic> {
        // Program code has no receiver: top-level `this` is undefined, as in a module.
        let global = new_env(None);
        let constant = |value| Binding { mutable: false, value, initialized: true, cell: None };
        global.set_binding(Rc::from("this"), constant(crate::value::Value::Undefined));
        for (name, value) in globals(rt) {
            global.set_binding(Rc::from(name), constant(value));
        }
        for (name, value) in bindings.iter() {
            let value = crate::data::from_json_value(rt, value);
            global.set_binding(Rc::from(name.as_str()), constant(value));
        }
        let extension_globals = crate::interp::extensions::extension_globals(rt).map_err(|e| normalize_error(&e))?;
        for (name, value) in extension_globals {
            global.set_binding(Rc::from(name.as_str()), constant(value));
        }
        if let Some(factory) = &self.globals {
            for (name, value) in factory(rt) {
                global.set_binding(Rc::from(name.as_str()), constant(value));
            }
        }
        *rt.global.borrow_mut() = Some(global.clone());
        Ok(global)
    }

    /// A session's runtime (no deadline of its own: each cell switches in its own).
    pub(crate) fn session_runtime(
        &self,
        external: Arc<crate::interp::runner::External>,
        shared: Rc<crate::session::Shared>,
    ) -> Rc<Interp> {
        let runner = crate::interp::runner::Runner::with_external(external);
        self.make_rt("", None, Arc::new(AtomicBool::new(false)), runner, Some(shared))
    }

    /// A session's global scope, with the session's bindings (the runtime's own are not used).
    pub(crate) fn session_global(&self, rt: &Rc<Interp>, bindings: &[(String, Json)]) -> Result<crate::interp::Env, Diagnostic> {
        self.build_global(rt, bindings)
    }

    /// Whether programs (and session cells) are parsed as TypeScript.
    pub(crate) fn typescript(&self) -> bool {
        self.typescript
    }

    pub(crate) fn timeout_ms(&self) -> Option<u64> {
        self.limits.timeout_ms
    }

    /// A result within the output limit.
    pub(crate) fn bound(&self, result: ExecResult) -> ExecResult {
        match self.limits.max_output_bytes {
            Some(max) => bound_output(result, max),
            None => result,
        }
    }

    fn run_program(&self, code: &str, cancelled: Arc<AtomicBool>) -> ExecResult {
        let deadline = self.limits.timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let rt = self.make_rt(code, deadline, cancelled, Default::default(), None);
        set_rt(Some(rt.clone()));
        let logs = |rt: &Rc<Interp>| {
            let l = rt.logs.borrow();
            if l.is_empty() { None } else { Some(l.clone()) }
        };
        let calls = |rt: &Rc<Interp>| rt.tools.calls.borrow().iter().map(|n| ToolCall { name: n.clone() }).collect::<Vec<_>>();

        let program = match parse_program(code, self.typescript) {
            Ok(p) => Rc::new(p),
            Err(error) => {
                return ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() };
            }
        };
        let global = match self.build_global(&rt, &self.bindings) {
            Ok(global) => global,
            Err(error) => return ExecResult::Failure { error, logs: None, truncated: false, tool_calls: Vec::new() },
        };

        let rt2 = rt.clone();
        let returned: Rc<RefCell<Option<Json>>> = Rc::new(RefCell::new(None));
        let slot = returned.clone();
        // The program's body, as the first job: its completion value, copied out for the host.
        let main = Box::pin(async move {
            let frame = Frame::new(rt2.clone(), 0, Site::default());
            let value = frame.run(&global, &program).await?;
            let json = to_boundary(&rt2, value, Site::default()).await?;
            *slot.borrow_mut() = Some(json.unwrap_or(Json::Null));
            Ok(crate::value::Value::Undefined)
        });
        let outcome = rt.runner.run(&rt, main);
        let timeout_failure = |rt: &Rc<Interp>| ExecResult::Failure {
            error: Diagnostic::new(
                DiagnosticKind::TimeoutExceeded,
                format!("Execution timed out after {}ms.", self.limits.timeout_ms.unwrap_or(0)),
            ),
            logs: logs(rt),
            truncated: false,
            tool_calls: calls(rt),
        };
        match outcome {
            Outcome::Stopped | Outcome::Done(Err(Thrown::Interrupt)) => {
                rt.runner.interrupt();
                timeout_failure(&rt)
            }
            Outcome::Done(Ok(_)) => {
                let value = returned.borrow_mut().take().unwrap_or(Json::Null);
                // Host work the program left running is interrupted, not awaited.
                rt.runner.interrupt();
                let warnings = rt.runner.diagnostics();
                ExecResult::Success {
                    value: normalize_numbers(value),
                    warnings: if warnings.is_empty() { None } else { Some(warnings) },
                    logs: logs(&rt),
                    truncated: false,
                    tool_calls: calls(&rt),
                }
            }
            Outcome::Done(Err(e)) => {
                let error = normalize_error(&e);
                rt.runner.interrupt();
                ExecResult::Failure { error, logs: logs(&rt), truncated: false, tool_calls: calls(&rt) }
            }
        }
    }
}

/// `CodeMode.compile(code)`: checks a program without running it, giving the diagnostic a run of it would fail with
/// first: an empty program or a syntax error. Unsupported syntax still fails where it runs. 2.6.4 compiles as
/// TypeScript, as it runs programs.
pub fn compile(code: &str) -> Result<(), Diagnostic> {
    if code.trim_matches(|c: char| (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16)).is_empty() {
        return Err(Diagnostic::new(DiagnosticKind::ParseError, "Code cannot be empty."));
    }
    parse_program(code, true).map(|_| ())
}

/// `parseProgram`: acorn with `allowImportExportEverywhere` (imports bind globals by module name; scripts keep
/// sloppy-mode semantics), as TypeScript with type-only syntax erased when `typescript` is set (2.6.4), and a top-level
/// export is a located `ParseError`.
/// The program to run: `parse_source`, and a BigInt literal past the size limit refused, as psychoscript refuses it
/// when it reads the literal.
pub(crate) fn parse_program(code: &str, typescript: bool) -> Result<crate::ast::Program, Diagnostic> {
    let program = parse_source(code, typescript)?;
    if let Some(loc) = program.oversized_bigint {
        let location = crate::interp::errors::Location { line: loc.line, column: loc.column + 1 };
        return Err(Diagnostic {
            kind: DiagnosticKind::ParseError,
            message: format!(
                "RangeError: Maximum BigInt size exceeded{}{}",
                crate::interp::errors::format_location(Some(location)),
                code_frame(code, location)
            ),
            location: Some(location),
            suggestions: None,
        });
    }
    Ok(program)
}

/// The program as `scan` reads it: parsed, with exports refused.
pub(crate) fn parse_source(code: &str, typescript: bool) -> Result<crate::ast::Program, Diagnostic> {
    let program = crate::parser::parse_with(code, typescript).map_err(|e| parse_diagnostic(&e, code))?;
    if let Some(exported) = program.body.iter().find(|s| matches!(s, crate::ast::Stmt::Export(_))) {
        let loc = exported.loc();
        let location = crate::interp::errors::Location { line: loc.line, column: loc.column + 1 };
        return Err(Diagnostic {
            kind: DiagnosticKind::ParseError,
            message: format!(
                "SyntaxError: Exports aren't available. Return the result instead.{}{}",
                crate::interp::errors::format_location(Some(location)),
                code_frame(code, location)
            ),
            location: Some(location),
            suggestions: None,
        });
    }
    Ok(program)
}

/// A located `ParseError` for acorn's syntax errors (`parseDiagnostic`), with the code frame under it (2.6.4). Nesting
/// too deep for the parser is the host-stack overflow upstream hits instead, which normalizes to the nesting-depth
/// failure. TypeScript the plugin refuses is an `UnsupportedSyntax` failure without a frame (`unsupportedTsDiagnostic`).
pub(crate) fn parse_diagnostic(error: &crate::parser::ParseError, code: &str) -> Diagnostic {
    if error.depth {
        return Diagnostic::new(DiagnosticKind::ExecutionFailure, "Execution exceeded the maximum nesting depth.");
    }
    let location = crate::interp::errors::Location { line: error.line, column: error.column + 1 };
    if error.unsupported {
        return Diagnostic {
            kind: DiagnosticKind::UnsupportedSyntax,
            message: format!("SyntaxError: {}{}", error.message, crate::interp::errors::format_location(Some(location))),
            location: Some(location),
            suggestions: None,
        };
    }
    let where_ = format!("{}{}", crate::interp::errors::format_location(Some(location)), code_frame(code, location));
    // Acorn appends ` (line:column)` to its messages.
    let reason = match error.message.rfind(" (") {
        Some(i)
            if error.message.ends_with(')')
                && error.message[i + 2..error.message.len() - 1]
                    .split_once(':')
                    .map(|(l, c)| {
                        !l.is_empty()
                            && !c.is_empty()
                            && l.bytes().all(|b| b.is_ascii_digit())
                            && c.bytes().all(|b| b.is_ascii_digit())
                    })
                    .unwrap_or(false) =>
        {
            &error.message[..i]
        }
        _ => error.message.as_str(),
    };
    // 2.6.4: acorn's bare "Unexpected token" names the token, as V8 does.
    let named;
    let reason = if reason == "Unexpected token" {
        named = unexpected_token(code, error.pos as usize);
        named.as_str()
    } else {
        reason
    };
    // 2.4.1 (#64965): decorators and private class members say what isn't supported.
    let text = if reason == "Unexpected character '@'" {
        "Decorators are not supported.".to_string()
    } else if reason.starts_with("Private field '#") {
        "Private class members (#name) are not supported. Use a regular property instead.".to_string()
    } else {
        let sentence = if reason.ends_with('.') { reason.to_string() } else { format!("{reason}.") };
        format!("{sentence} Code must be plain JavaScript written as a program body.")
    };
    Diagnostic {
        kind: DiagnosticKind::ParseError,
        message: format!("SyntaxError: {text}{where_}"),
        location: Some(location),
        suggestions: None,
    }
}

/// `unexpectedToken`: names what acorn found unexpected at the UTF-16 offset `pos` the way V8 does.
pub(crate) fn unexpected_token(code: &str, pos: usize) -> String {
    const KEYWORDS: &[&str] = &[
        "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "export",
        "extends", "false", "finally", "for", "function", "if", "import", "in", "instanceof", "new", "null", "return",
        "super", "switch", "this", "throw", "true", "try", "typeof", "var", "void", "while", "with",
    ];
    // Longest first, so the first match is the longest.
    const PUNCTUATORS: &[&str] = &[
        ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "=>", "==", "!=", "<=", ">=", "&&",
        "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "**", "<<", ">>", "{", "}", "(",
        ")", "[", "]", ";", ",", "<", ">", "+", "-", "*", "/", "%", "&", "|", "^", "!", "~", "?", ":", "=", ".", "#",
    ];
    let units: Vec<u16> = code.encode_utf16().collect();
    if pos >= units.len() {
        return "Unexpected end of input".to_string();
    }
    let rest: String = char::decode_utf16(units[pos..].iter().copied()).map(|c| c.unwrap_or('\u{FFFD}')).collect();
    let mut chars = rest.chars();
    let first = chars.next().unwrap_or('\0');
    let second = chars.next();
    match first {
        '"' | '\'' => return "Unexpected string".to_string(),
        '`' => return "Unexpected template string".to_string(),
        _ => {}
    }
    if first.is_ascii_digit() || (first == '.' && second.is_some_and(|c| c.is_ascii_digit())) {
        return "Unexpected number".to_string();
    }
    if first.is_alphabetic() || first == '$' || first == '_' {
        let end = rest
            .char_indices()
            .skip(1)
            .find(|&(_, c)| !(c.is_alphabetic() || c.is_numeric() || c == '$' || c == '_'))
            .map_or(rest.len(), |(i, _)| i);
        let name = &rest[..end];
        return if KEYWORDS.contains(&name) {
            format!("Unexpected token '{name}'")
        } else {
            format!("Unexpected identifier '{name}'")
        };
    }
    match PUNCTUATORS.iter().find(|p| rest.starts_with(**p)) {
        Some(p) => format!("Unexpected token '{p}'"),
        None => "Unexpected token".to_string(),
    }
}

const FRAME_WIDTH: usize = 120;

/// `codeFrame`: the source around a parse error, as Babel shows it: the line before, the error's line and a caret under
/// its column. A long line shows the 120 UTF-16 units around the column, and the line before only when it starts at its
/// start.
pub(crate) fn code_frame(code: &str, location: crate::interp::errors::Location) -> String {
    let units: Vec<u16> = code.encode_utf16().collect();
    // Split on /\r\n?|[\n\u2028\u2029]/.
    let mut lines: Vec<&[u16]> = Vec::new();
    let mut from = 0;
    let mut i = 0;
    while i < units.len() {
        match units[i] {
            0x0d => {
                lines.push(&units[from..i]);
                i += if units.get(i + 1) == Some(&0x0a) { 2 } else { 1 };
                from = i;
            }
            0x0a | 0x2028 | 0x2029 => {
                lines.push(&units[from..i]);
                i += 1;
                from = i;
            }
            _ => i += 1,
        }
    }
    lines.push(&units[from..]);
    let line = location.line as usize;
    let column = location.column as usize;
    let text: &[u16] = lines.get(line.wrapping_sub(1)).copied().unwrap_or(&[]);
    let (start, end) = if text.len() > FRAME_WIDTH { frame_window(text, column as i64 - 1) } else { (0, text.len()) };
    let mut shown: Vec<u16> = Vec::new();
    if start > 0 {
        shown.push(0x2026);
    }
    shown.extend_from_slice(&text[start..end]);
    if end < text.len() {
        shown.push(0x2026);
    }
    let caret = (column as i64 - 1 - start as i64 + if start > 0 { 1 } else { 0 }).clamp(0, shown.len() as i64) as usize;
    let width = line.to_string().len();
    let gutter = |n: usize| format!("{n:>width$}");
    let previous = if line > 1 && start == 0 {
        format!("  {} | {}\n", gutter(line - 1), clip(lines.get(line - 2).copied().unwrap_or(&[])))
    } else {
        String::new()
    };
    let pad: String = shown[..caret].iter().map(|&u| if u == 0x09 { '\t' } else { ' ' }).collect();
    format!(
        "\n\n{previous}> {} | {}\n  {} | {pad}^",
        gutter(line),
        String::from_utf16_lossy(&shown),
        " ".repeat(width)
    )
}

/// `frameWindow`: the 120 units of a long line around `column` (0-based), never splitting a surrogate pair.
fn frame_window(text: &[u16], column: i64) -> (usize, usize) {
    let half = (FRAME_WIDTH / 2) as i64;
    let from = (column - half).min(text.len() as i64 - FRAME_WIDTH as i64).max(0) as usize;
    let to = from + FRAME_WIDTH;
    let start = if is_low_surrogate(text[from]) { from + 1 } else { from };
    let end = if is_high_surrogate(text[to - 1]) { to - 1 } else { to };
    (start, end)
}

/// `clip`: a long line before the error's line, cut to its first 120 units.
fn clip(text: &[u16]) -> String {
    if text.len() <= FRAME_WIDTH {
        return String::from_utf16_lossy(text);
    }
    let end = if is_high_surrogate(text[FRAME_WIDTH - 1]) { FRAME_WIDTH - 1 } else { FRAME_WIDTH };
    format!("{}\u{2026}", String::from_utf16_lossy(&text[..end]))
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xd800..=0xdbff).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xdc00..=0xdfff).contains(&unit)
}

pub(crate) fn normalize_numbers(value: Json) -> Json {
    match value {
        Json::Number(n) => json_number(n.as_f64().unwrap_or(0.0)),
        Json::Array(a) => Json::Array(a.into_iter().map(normalize_numbers).collect()),
        Json::Object(m) => Json::Object(m.into_iter().map(|(k, v)| (k, normalize_numbers(v))).collect()),
        other => other,
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn utf8_truncate(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

// Warnings have a separate budget so result data cannot starve diagnostics.
fn bound_output(result: ExecResult, max: usize) -> ExecResult {
    let mut truncated = false;
    let mut value = Json::Null;
    let mut value_bytes = 0;
    let (warnings, logs) = match &result {
        ExecResult::Success { value: v, warnings, logs, .. } => {
            let serialized = crate::data::stringify(v, "");
            let bytes = serialized.len();
            if bytes > max {
                truncated = true;
                value = Json::String(format!(
                    "{} [result truncated: {bytes} bytes exceeds the {max}-byte output limit; return a smaller value]",
                    utf8_truncate(&serialized, max)
                ));
                value_bytes = max;
            } else {
                value = v.clone();
                value_bytes = bytes;
            }
            (warnings.clone().unwrap_or_default(), logs.clone().unwrap_or_default())
        }
        ExecResult::Failure { logs, .. } => (Vec::new(), logs.clone().unwrap_or_default()),
    };
    let mut kept_warnings = Vec::new();
    let mut warning_bytes = 0;
    for w in &warnings {
        let bytes = serde_json::to_string(w).unwrap().len() + 1;
        if warning_bytes + bytes > max {
            break;
        }
        warning_bytes += bytes;
        kept_warnings.push(w.clone());
    }
    if kept_warnings.len() < warnings.len() {
        truncated = true;
        kept_warnings.push(Diagnostic::new(
            DiagnosticKind::Truncated,
            format!("{} additional warnings omitted by the output limit.", warnings.len() - kept_warnings.len()),
        ));
    }
    let mut kept = Vec::new();
    let budget = max.saturating_sub(value_bytes);
    let mut log_bytes = 0;
    for line in &logs {
        let bytes = line.len() + 1;
        if log_bytes + bytes > budget {
            break;
        }
        log_bytes += bytes;
        kept.push(line.clone());
    }
    if kept.len() < logs.len() {
        truncated = true;
        kept.push(format!("[logs truncated: showing {} of {} lines]", kept.len(), logs.len()));
    }
    if !truncated {
        return result;
    }
    let logs_part = if kept.is_empty() { None } else { Some(kept) };
    match result {
        ExecResult::Success { tool_calls, .. } => ExecResult::Success {
            value,
            warnings: if kept_warnings.is_empty() { None } else { Some(kept_warnings) },
            logs: logs_part,
            truncated: true,
            tool_calls,
        },
        ExecResult::Failure { error, tool_calls, .. } => {
            ExecResult::Failure { error, logs: logs_part, truncated: true, tool_calls }
        }
    }
}
