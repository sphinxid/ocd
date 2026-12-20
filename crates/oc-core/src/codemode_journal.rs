//! The journal of a full Code Mode run, for resume by replay (S16; ocd's stand-in for 2.4.6's interpreter snapshots).
//!
//! Every host call a run makes outside the interpreter is journaled by what it was (its kind, the name it called and a
//! digest of what it passed) and how many such calls came before it, so concurrent calls that start in another order
//! on the re-run (two fetches whose permission checks answer in turn, say) still find their own entries: the
//! outcome of each tool call, of each `agent()`, `llm()` and `Bun` call, and of each HTTP exchange and permission
//! check a `fetch` makes (a response's body chunk by chunk, as the program reads it). With the interpreter's own
//! [`Recorder`] (draws and settlement order), that is all a re-run needs to reach the same state.
//!
//! A planned handoff saves a run ([`Journal::freeze`]) only where 2.4.6 suspends one: not while a call that isn't safe
//! to repeat is running (a tool not marked idempotent, `agent()`, a `fetch` other than GET or HEAD, a `Bun` call),
//! not while the program holds a response whose body is still live, and not once it took a value the journal can't
//! keep (a `Bun` file, glob or writer, an `agent.start()` worker: host functions 2.4.6 can't snapshot either). An
//! idempotent call still running is left out, and runs again when the run resumes, with the outcome of its before
//! hook kept so the hook fires once.
//!
//! Resumed ([`Journal::resume`]), each call the journal holds answers from it at once, with nothing run again; the
//! first call it doesn't hold runs live, and from there the run records as before. A re-run that ends with entries it
//! never asked for again went another way than the run it replays (as does one the interpreter's recorder finds off
//! its recording): it is stopped, and reported lost.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use oc_codemode::host::{
    BodyStream, Extension, HostCall, HostFunction, HostKey, HostValue, HttpClient, HttpRequest, HttpResponse, HttpStreamingResponse,
};
use oc_codemode::replay::{Recorder, Trace};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

/// One journaled call: what it called, a digest of what it passed, and how it ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub digest: String,
    pub outcome: Value,
}

/// The tool and input an idempotent call's before hook produced, kept for its re-run (`Before.record`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Before {
    pub tool: String,
    pub input: Value,
}

/// What a saved run's journal holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// The calls, in the order they ended.
    pub entries: IndexMap<String, Entry>,
    /// The before-hook outcomes of idempotent calls that were still running.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub before: HashMap<String, Before>,
    pub trace: Trace,
}

/// How a call begins.
pub enum Begin {
    /// The journal holds it: its outcome.
    Replay(Value),
    /// It runs; `Token::finish` records how it ended.
    Live(Token),
    /// The run was saved: nothing new starts.
    Frozen,
    /// The replay went another way: nothing new starts, and the run is stopped.
    Diverged,
}

#[derive(Default)]
struct State {
    counters: HashMap<String, u64>,
    entries: IndexMap<String, Entry>,
    replay: IndexMap<String, Entry>,
    replay_before: HashMap<String, Before>,
    /// Calls running now: their name and whether they may run again.
    running: HashMap<String, (String, bool)>,
    before: HashMap<String, Before>,
    /// Responses whose body can still deliver data: their URL by their exchange's key.
    live_bodies: IndexMap<String, String>,
    unsaveable: Option<String>,
    frozen: bool,
}

/// One run's journal.
pub struct Journal {
    pub recorder: Arc<Recorder>,
    state: Mutex<State>,
    /// Cancelled once the replay went another way, so the run stops instead of waiting on calls that never start.
    pub stop: CancellationToken,
    /// A REPL cell's: the digest of the saved REPL state it started from; none while it can't be saved.
    pub base: Mutex<Option<String>>,
}

/// A short digest of a value, to tell a re-run's call from the recorded one.
pub fn digest(value: &Value) -> String {
    use sha2::Digest as _;
    let text = serde_json::to_string(value).unwrap_or_default();
    let hash = sha2::Sha256::digest(text.as_bytes());
    hash.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

impl Journal {
    /// A journal for a fresh run.
    pub fn new() -> Arc<Journal> {
        Arc::new(Journal { recorder: Recorder::new(), state: Mutex::new(State::default()), stop: CancellationToken::new(), base: Mutex::new(None) })
    }

    /// A journal that answers from `saved` first.
    pub fn resume(saved: Saved) -> Arc<Journal> {
        let state = State { replay: saved.entries, replay_before: saved.before, ..Default::default() };
        Arc::new(Journal { recorder: Recorder::replaying(saved.trace), state: Mutex::new(state), stop: CancellationToken::new(), base: Mutex::new(None) })
    }

    /// Begins call `kind` named `name` with input digest `digest`; `idempotent` says it may run again after a save.
    pub fn begin(self: &Arc<Self>, kind: &'static str, name: &str, digest: &str, idempotent: bool) -> Begin {
        if self.recorder.diverged().is_some() {
            self.stop.cancel();
            return Begin::Diverged;
        }
        let mut state = self.state.lock();
        let what = self::digest(&json!([kind, name, digest]));
        let counter = state.counters.entry(what.clone()).or_insert(0);
        let key = format!("{kind}:{what}#{counter}");
        *counter += 1;
        if let Some(entry) = state.replay.shift_remove(&key) {
            if !state.frozen {
                state.entries.insert(key, entry.clone());
            }
            return Begin::Replay(entry.outcome);
        }
        if state.frozen {
            return Begin::Frozen;
        }
        let before = state.replay_before.remove(&key);
        state.running.insert(key.clone(), (name.to_string(), idempotent));
        Begin::Live(Token { journal: self.clone(), key, name: name.to_string(), digest: digest.to_string(), before, done: false })
    }

    /// The run took a value the journal can't keep: from here it can't be saved.
    pub fn unsaveable(&self, reason: impl Into<String>) {
        self.state.lock().unsaveable.get_or_insert(reason.into());
    }

    /// Whether the run was saved.
    pub fn frozen(&self) -> bool {
        self.state.lock().frozen
    }

    /// Saves the run's journal and stops recording, or says why it can't be saved now (and records on).
    pub fn freeze(&self) -> Result<Saved, String> {
        let mut state = self.state.lock();
        if let Some(reason) = self.recorder.diverged() {
            return Err(format!("the run diverged: {reason}"));
        }
        if let Some(reason) = &state.unsaveable {
            return Err(reason.clone());
        }
        let mut blocking: Vec<&str> = state.running.values().filter(|(_, idempotent)| !idempotent).map(|(name, _)| name.as_str()).collect();
        if !blocking.is_empty() {
            blocking.sort_unstable();
            blocking.dedup();
            return Err(format!("The run can't be suspended while {} {} running.", blocking.join(", "), if blocking.len() == 1 { "is" } else { "are" }));
        }
        if !state.live_bodies.is_empty() {
            let mut urls: Vec<&str> = state.live_bodies.values().map(String::as_str).collect();
            urls.dedup();
            return Err(format!("The run can't be suspended while it holds a response from {} whose body is still live.", urls.join(", ")));
        }
        let trace = self.recorder.freeze();
        state.frozen = true;
        let mut entries = state.entries.clone();
        // A resumed run saved again before its replay caught up keeps what it had yet to replay.
        for (key, entry) in &state.replay {
            entries.entry(key.clone()).or_insert_with(|| entry.clone());
        }
        let running: HashSet<&String> = state.running.keys().collect();
        let mut before: HashMap<String, Before> =
            state.before.iter().filter(|(key, _)| running.contains(key)).map(|(k, v)| (k.clone(), v.clone())).collect();
        for (key, recorded) in &state.replay_before {
            before.entry(key.clone()).or_insert_with(|| recorded.clone());
        }
        Ok(Saved { entries, before, trace })
    }

    /// A save that couldn't be written: the run records on.
    pub fn thaw(&self) {
        self.state.lock().frozen = false;
        self.recorder.thaw();
    }

    /// Why the replay went another way, if it did.
    pub fn diverged(&self) -> Option<String> {
        self.recorder.diverged()
    }

    /// Marks the replay as gone another way, and stops the run.
    pub fn diverge(&self, reason: impl Into<String>) {
        self.recorder.diverge(reason);
        self.stop.cancel();
    }

    /// At the end of a resumed run: the replay went another way when it never asked for calls the journal holds.
    pub fn check_spent(&self) {
        let left: Vec<String> = self.state.lock().replay.values().map(|entry| entry.name.clone()).collect();
        if let Some(first) = left.first() {
            self.diverge(format!("it never called {first} again{}", if left.len() > 1 { format!(" (nor {} more)", left.len() - 1) } else { String::new() }));
        }
    }

    fn body_chunk(&self, key: &str, chunk: &[u8]) {
        let mut state = self.state.lock();
        if state.frozen {
            return;
        }
        if let Some(entry) = state.entries.get_mut(key)
            && let Some(chunks) = entry.outcome.get_mut("chunks").and_then(Value::as_array_mut)
        {
            chunks.push(Value::String(base64::engine::general_purpose::STANDARD.encode(chunk)));
        }
    }

    fn body_closed(&self, key: &str, end: Value) {
        let mut state = self.state.lock();
        state.live_bodies.shift_remove(key);
        if state.frozen {
            return;
        }
        if let Some(entry) = state.entries.get_mut(key)
            && let Some(outcome) = entry.outcome.as_object_mut()
        {
            outcome.insert("end".into(), end);
        }
    }
}

/// A call in progress.
pub struct Token {
    journal: Arc<Journal>,
    key: String,
    name: String,
    digest: String,
    /// On a re-run after a save: what the call's before hook produced the first time.
    pub before: Option<Before>,
    done: bool,
}

impl Token {
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Keeps the before hook's outcome of an idempotent call for its re-run.
    pub fn record_before(&self, tool: &str, input: &Value) {
        let mut state = self.journal.state.lock();
        if state.running.get(&self.key).is_some_and(|(_, idempotent)| *idempotent) {
            state.before.insert(self.key.clone(), Before { tool: tool.to_string(), input: input.clone() });
        }
    }

    /// Records how the call ended (nothing once the run was saved).
    pub fn finish(mut self, outcome: Value) {
        self.done = true;
        let mut state = self.journal.state.lock();
        state.running.remove(&self.key);
        state.before.remove(&self.key);
        if !state.frozen {
            let entry = Entry { name: std::mem::take(&mut self.name), digest: std::mem::take(&mut self.digest), outcome };
            state.entries.insert(self.key.clone(), entry);
        }
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        if !self.done {
            let mut state = self.journal.state.lock();
            state.running.remove(&self.key);
            if !state.frozen {
                state.before.remove(&self.key);
            }
        }
    }
}

// --- Values ---

fn number(n: f64) -> Value {
    if n.is_finite() && !(n == 0.0 && n.is_sign_negative()) {
        json!(n)
    } else {
        json!({ "$": "number", "v": n.to_string() })
    }
}

fn pairs<T>(items: &[(T, T)], f: impl Fn(&T) -> Option<Value>) -> Option<Value> {
    items.iter().map(|(k, v)| Some(json!([f(k)?, f(v)?]))).collect::<Option<Vec<_>>>().map(Value::Array)
}

/// A host value as journal data; none when it holds a function or a live object.
pub fn encode(value: &HostValue) -> Option<Value> {
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(match value {
        HostValue::Undefined => json!({ "$": "undefined" }),
        HostValue::Null => Value::Null,
        HostValue::Bool(b) => Value::Bool(*b),
        HostValue::Number(n) => number(*n),
        HostValue::String(s) => Value::String(s.clone()),
        HostValue::Array(items) => Value::Array(items.iter().map(encode).collect::<Option<_>>()?),
        HostValue::WithRaw(items, raw) => json!({
            "$": "raw",
            "items": items.iter().map(encode).collect::<Option<Vec<_>>>()?,
            "raw": raw.iter().map(encode).collect::<Option<Vec<_>>>()?,
        }),
        HostValue::Object(fields) => json!({
            "$": "object",
            "v": fields.iter().map(|(k, v)| Some(json!([k, encode(v)?]))).collect::<Option<Vec<_>>>()?,
        }),
        HostValue::Date(t) => json!({ "$": "date", "v": number(*t) }),
        HostValue::RegExp { source, flags } => json!({ "$": "regexp", "source": source, "flags": flags }),
        HostValue::Url(u) => json!({ "$": "url", "v": u }),
        HostValue::SearchParams(p) => json!({ "$": "params", "v": p }),
        HostValue::Headers(h) => json!({ "$": "headers", "v": h }),
        HostValue::Map(entries) => json!({ "$": "map", "v": pairs(entries, encode)? }),
        HostValue::Set(items) => json!({ "$": "set", "v": items.iter().map(encode).collect::<Option<Vec<_>>>()? }),
        HostValue::Bytes(bytes) => json!({ "$": "bytes", "v": b64(bytes) }),
        HostValue::Buffer(bytes) => json!({ "$": "buffer", "v": b64(bytes) }),
        HostValue::Typed(kind, bytes) => json!({ "$": "typed", "kind": kind.name(), "v": b64(bytes) }),
        HostValue::ArrayBuffer(bytes) => json!({ "$": "arraybuffer", "v": b64(bytes) }),
        HostValue::Error { name, message, cause, fields } => json!({
            "$": "error",
            "name": name,
            "message": message,
            "cause": match cause { Some(cause) => encode(cause)?, None => json!({ "$": "none" }) },
            "fields": fields.iter().map(|(k, v)| Some(json!([k, encode(v)?]))).collect::<Option<Vec<_>>>()?,
        }),
        HostValue::Unrepresentable(d) => json!({ "$": "unrepresentable", "v": d }),
        HostValue::Function(_) | HostValue::Live(_) => return None,
    })
}

fn decode_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Object(o) => match o.get("v").and_then(Value::as_str) {
            Some("-0") => -0.0,
            Some("inf") => f64::INFINITY,
            Some("-inf") => f64::NEG_INFINITY,
            _ => f64::NAN,
        },
        _ => f64::NAN,
    }
}

fn strings(value: &Value) -> Vec<(String, String)> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// A journaled value back as a host value.
pub fn decode(value: &Value) -> HostValue {
    let bytes = |v: &Value| base64::engine::general_purpose::STANDARD.decode(v.as_str().unwrap_or_default()).unwrap_or_default();
    match value {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(*b),
        Value::Number(_) => HostValue::Number(decode_number(value)),
        Value::String(s) => HostValue::String(s.clone()),
        Value::Array(items) => HostValue::Array(items.iter().map(decode).collect()),
        Value::Object(o) => {
            let list = |key: &str| o.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
            let fields = |key: &str| {
                list(key)
                    .iter()
                    .map(|pair| (pair[0].as_str().unwrap_or_default().to_string(), decode(&pair[1])))
                    .collect::<Vec<_>>()
            };
            match o.get("$").and_then(Value::as_str).unwrap_or_default() {
                "undefined" => HostValue::Undefined,
                "number" => HostValue::Number(decode_number(value)),
                "raw" => HostValue::WithRaw(list("items").iter().map(decode).collect(), list("raw").iter().map(decode).collect()),
                "object" => HostValue::Object(fields("v")),
                "date" => HostValue::Date(decode_number(o.get("v").unwrap_or(&Value::Null))),
                "regexp" => HostValue::RegExp {
                    source: o.get("source").and_then(Value::as_str).unwrap_or_default().into(),
                    flags: o.get("flags").and_then(Value::as_str).unwrap_or_default().into(),
                },
                "url" => HostValue::Url(o.get("v").and_then(Value::as_str).unwrap_or_default().into()),
                "params" => HostValue::SearchParams(strings(o.get("v").unwrap_or(&Value::Null))),
                "headers" => HostValue::Headers(strings(o.get("v").unwrap_or(&Value::Null))),
                "map" => HostValue::Map(list("v").iter().map(|pair| (decode(&pair[0]), decode(&pair[1]))).collect()),
                "set" => HostValue::Set(list("v").iter().map(decode).collect()),
                "bytes" => HostValue::Bytes(bytes(o.get("v").unwrap_or(&Value::Null))),
                "buffer" => HostValue::Buffer(bytes(o.get("v").unwrap_or(&Value::Null))),
                "typed" => match o.get("kind").and_then(Value::as_str).and_then(oc_codemode::object::ElementKind::from_name) {
                    Some(kind) => HostValue::Typed(kind, bytes(o.get("v").unwrap_or(&Value::Null))),
                    None => HostValue::Undefined,
                },
                "arraybuffer" => HostValue::ArrayBuffer(bytes(o.get("v").unwrap_or(&Value::Null))),
                "error" => HostValue::Error {
                    name: o.get("name").and_then(Value::as_str).unwrap_or_default().into(),
                    message: o.get("message").and_then(Value::as_str).unwrap_or_default().into(),
                    cause: o.get("cause").filter(|c| c.get("$").and_then(Value::as_str) != Some("none")).map(|c| Box::new(decode(c))),
                    fields: fields("fields"),
                },
                "unrepresentable" => HostValue::Unrepresentable(o.get("v").and_then(Value::as_str).unwrap_or_default().into()),
                _ => HostValue::Undefined,
            }
        }
    }
}

/// The digest of a call's arguments; arguments the journal can't keep (a function passed back) still count, by kind.
pub fn args_digest(args: &[HostValue]) -> String {
    digest(&Value::Array(args.iter().map(|a| encode(a).unwrap_or_else(|| json!({ "$": "host" }))).collect()))
}

// --- Extensions ---

/// Whether an extension call may run again after a save (2.4.6: `llm()` is idempotent; `agent()` is durable there,
/// which ocd doesn't port, and no `Bun` call is either).
fn idempotent(path: &str) -> bool {
    path == "llm"
}

/// An extension whose functions are journaled.
pub struct JournaledExtension {
    inner: Arc<dyn Extension>,
    journal: Arc<Journal>,
}

/// `inner` with every function it gives the program journaled in `journal`.
pub fn extension(inner: Arc<dyn Extension>, journal: Arc<Journal>) -> Arc<dyn Extension> {
    Arc::new(JournaledExtension { inner, journal })
}

impl Extension for JournaledExtension {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn values(&self) -> Vec<(String, HostValue)> {
        self.inner.values().into_iter().map(|(name, value)| (name.clone(), wrap(value, &name, &self.journal))).collect()
    }
    fn modules(&self) -> Vec<(String, String)> {
        self.inner.modules()
    }
}

fn wrap(value: HostValue, path: &str, journal: &Arc<Journal>) -> HostValue {
    match value {
        HostValue::Function(inner) => HostValue::Function(Arc::new(JournaledFn { inner, path: path.to_string(), journal: journal.clone() })),
        HostValue::Object(fields) => HostValue::Object(fields.into_iter().map(|(k, v)| (k.clone(), wrap(v, &format!("{path}.{k}"), journal))).collect()),
        other => other,
    }
}

struct JournaledFn {
    inner: Arc<dyn HostFunction>,
    path: String,
    journal: Arc<Journal>,
}

fn outcome(via: &str, result: &Result<HostValue, HostValue>) -> Option<Value> {
    let (ok, value) = match result {
        Ok(v) => (true, encode(v)?),
        Err(e) => (false, encode(e)?),
    };
    Some(json!({ "via": via, "ok": ok, "value": value }))
}

fn finish(token: Token, journal: &Journal, path: &str, via: &str, result: &Result<HostValue, HostValue>) {
    match outcome(via, result) {
        Some(outcome) => token.finish(outcome),
        None => {
            // A function or a live object the program now holds: 2.4.6 can't snapshot those either.
            journal.unsaveable(format!("The run holds a value {path}() returned, which can't be saved."));
            drop(token);
        }
    }
}

impl HostFunction for JournaledFn {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn length(&self) -> usize {
        self.inner.length()
    }
    fn asynchronous(&self) -> bool {
        self.inner.asynchronous()
    }
    fn constructible(&self) -> bool {
        self.inner.constructible()
    }
    fn properties(&self) -> Vec<(String, HostValue)> {
        self.inner.properties().into_iter().map(|(k, v)| (k.clone(), wrap(v, &format!("{}.{k}", self.path), &self.journal))).collect()
    }
    fn call(&self, args: Vec<HostValue>) -> HostCall {
        let token = match self.journal.begin("ext", &self.path, &args_digest(&args), idempotent(&self.path)) {
            Begin::Replay(recorded) => {
                let result = if recorded["ok"] == Value::Bool(true) { Ok(decode(&recorded["value"])) } else { Err(decode(&recorded["value"])) };
                return match recorded["via"].as_str() {
                    Some("pending") => HostCall::Pending(Box::pin(async move { result })),
                    Some("block") => HostCall::Block(Box::pin(async move { result })),
                    _ => HostCall::Ready(result),
                };
            }
            Begin::Frozen | Begin::Diverged => return HostCall::Pending(Box::pin(std::future::pending())),
            Begin::Live(token) => token,
        };
        // A `Bun` call changes files the journal can't give back to a re-run: from here the run can't be saved.
        if self.path.starts_with("Bun.") {
            self.journal.unsaveable(format!("The run can't be suspended once it called {}.", self.path));
        }
        let (journal, path) = (self.journal.clone(), self.path.clone());
        match self.inner.call(args) {
            HostCall::Ready(result) => {
                finish(token, &journal, &path, "ready", &result);
                HostCall::Ready(result)
            }
            HostCall::Pending(work) => HostCall::Pending(Box::pin(async move {
                let result = work.await;
                finish(token, &journal, &path, "pending", &result);
                result
            })),
            HostCall::Block(work) => HostCall::Block(Box::pin(async move {
                let result = work.await;
                finish(token, &journal, &path, "block", &result);
                result
            })),
        }
    }
}

// --- fetch ---

/// Whether a request may be sent again after a save: only a GET or a HEAD (`fetch.ts` `idempotent`).
fn safe_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

/// The method a `fetch` call's arguments ask for.
pub fn fetch_method(args: &[HostValue]) -> Option<String> {
    match args.get(1).and_then(|init| init.field("method")) {
        None | Some(HostValue::Undefined) | Some(HostValue::Null) => Some("GET".into()),
        Some(HostValue::String(method)) => Some(method.clone()),
        // fetch only accepts a string method: anything else may be a write it would reject.
        Some(_) => None,
    }
}

/// Whether a `fetch` call may run again after a save.
pub fn fetch_idempotent(args: &[HostValue]) -> bool {
    fetch_method(args).is_some_and(|method| safe_method(&method))
}

fn request_digest(request: &HttpRequest) -> String {
    let body = request.body.as_ref().map(|b| base64::engine::general_purpose::STANDARD.encode(b));
    digest(&json!([request.method, request.url, request.headers, body]))
}

/// The HTTP client of a journaled run: each exchange's head and body are journaled as the program reads them.
pub struct JournalClient {
    pub inner: Arc<dyn HttpClient>,
    pub journal: Arc<Journal>,
}

impl HttpClient for JournalClient {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, String>> {
        self.inner.send(request)
    }

    fn send_streaming(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpStreamingResponse, String>> {
        let name = format!("{} {}", request.method.to_uppercase(), request.url);
        let token = match self.journal.begin("http", &name, &request_digest(&request), safe_method(&request.method)) {
            Begin::Replay(recorded) => return Box::pin(async move { replayed(recorded) }),
            Begin::Frozen | Begin::Diverged => return Box::pin(std::future::pending()),
            Begin::Live(token) => token,
        };
        let null_body = request.method.eq_ignore_ascii_case("HEAD");
        let url = request.url.clone();
        let journal = self.journal.clone();
        let sent = self.inner.send_streaming(request);
        Box::pin(async move {
            match sent.await {
                Err(message) => {
                    token.finish(json!({ "error": message }));
                    Err(message)
                }
                Ok(response) => {
                    let key = token.key().to_string();
                    let head = json!({
                        "url": response.url,
                        "status": response.status,
                        "statusText": response.status_text,
                        "redirected": response.redirected,
                        "headers": response.headers,
                        "chunks": [],
                    });
                    token.finish(head);
                    let null_body = null_body || matches!(response.status, 101 | 103 | 204 | 205 | 304);
                    if !null_body {
                        journal.state.lock().live_bodies.insert(key.clone(), url);
                    }
                    let body = Box::pin(Tap { inner: response.body, journal, key, closed: null_body });
                    Ok(HttpStreamingResponse { body, ..response })
                }
            }
        })
    }
}

/// A response as the journal recorded it: its body is the chunks the program read, then how it ended.
fn replayed(recorded: Value) -> Result<HttpStreamingResponse, String> {
    if let Some(message) = recorded.get("error").and_then(Value::as_str) {
        return Err(message.to_string());
    }
    let mut chunks: Vec<Result<Vec<u8>, String>> = recorded["chunks"]
        .as_array()
        .map(|chunks| {
            chunks
                .iter()
                .map(|c| Ok(base64::engine::general_purpose::STANDARD.decode(c.as_str().unwrap_or_default()).unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(message) = recorded["end"].get("error").and_then(Value::as_str) {
        chunks.push(Err(message.to_string()));
    }
    Ok(HttpStreamingResponse {
        url: recorded["url"].as_str().unwrap_or_default().to_string(),
        status: recorded["status"].as_u64().unwrap_or(200) as u16,
        status_text: recorded["statusText"].as_str().unwrap_or_default().to_string(),
        redirected: recorded["redirected"].as_bool().unwrap_or(false),
        headers: strings(&recorded["headers"]),
        body: Box::pin(futures::stream::iter(chunks)),
    })
}

/// A body that journals each chunk the program takes, and tells the journal when it can't deliver data any more.
struct Tap {
    inner: BodyStream,
    journal: Arc<Journal>,
    key: String,
    closed: bool,
}

impl futures::Stream for Tap {
    type Item = Result<Vec<u8>, String>;
    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let polled = self.inner.as_mut().poll_next(cx);
        match &polled {
            std::task::Poll::Ready(Some(Ok(chunk))) => self.journal.body_chunk(&self.key, chunk),
            std::task::Poll::Ready(Some(Err(message))) => {
                self.closed = true;
                self.journal.body_closed(&self.key, json!({ "error": message }));
            }
            std::task::Poll::Ready(None) => {
                self.closed = true;
                self.journal.body_closed(&self.key, json!("done"));
            }
            std::task::Poll::Pending => {}
        }
        polled
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if !self.closed {
            self.journal.body_closed(&self.key, json!("dropped"));
        }
    }
}

/// A `fetch` check (permission or redirect rule): journaled, so a resumed run asks nothing again.
pub fn check<F>(journal: &Arc<Journal>, name: &str, digest: String, idempotent: bool, run: F) -> BoxFuture<'static, Result<(), HostValue>>
where
    F: FnOnce() -> BoxFuture<'static, Result<(), HostValue>>,
{
    match journal.begin("check", name, &digest, idempotent) {
        Begin::Replay(recorded) => {
            let result = if recorded["ok"] == Value::Bool(true) { Ok(()) } else { Err(decode(&recorded["value"])) };
            Box::pin(async move { result })
        }
        Begin::Frozen | Begin::Diverged => Box::pin(std::future::pending()),
        Begin::Live(token) => {
            let work = run();
            Box::pin(async move {
                let result = work.await;
                let recorded = match &result {
                    Ok(()) => json!({ "ok": true }),
                    Err(error) => json!({ "ok": false, "value": encode(error).unwrap_or(Value::Null) }),
                };
                token.finish(recorded);
                result
            })
        }
    }
}

/// The keys of a live response's properties, for tests.
#[doc(hidden)]
pub fn live_keys(value: &HostValue) -> Vec<String> {
    match value {
        HostValue::Live(props) => props
            .iter()
            .map(|(k, _)| match k {
                HostKey::String(s) => s.clone(),
                HostKey::AsyncIterator => "@@asyncIterator".into(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let value = HostValue::Object(vec![
            ("$".into(), HostValue::Undefined),
            ("n".into(), HostValue::Number(-0.0)),
            ("nan".into(), HostValue::Number(f64::NAN)),
            ("d".into(), HostValue::Date(1.5)),
            ("m".into(), HostValue::Map(vec![(HostValue::str("k"), HostValue::Bytes(vec![1, 2]))])),
            ("t".into(), HostValue::Typed(oc_codemode::object::ElementKind::Float32, vec![0, 0, 128, 63])),
            ("ab".into(), HostValue::ArrayBuffer(vec![9])),
            ("e".into(), HostValue::Error { name: "TypeError".into(), message: "x".into(), cause: None, fields: vec![("code".into(), HostValue::Number(1.0))] }),
        ]);
        let encoded = encode(&value).unwrap();
        let back = decode(&encoded);
        assert_eq!(encode(&back).unwrap(), encoded);
        assert_eq!(format!("{back:?}"), format!("{value:?}"));
        assert!(encode(&oc_codemode::host::host_fn("f", 0, |_| HostCall::Ready(Ok(HostValue::Null)))).is_none());
    }

    fn key(kind: &str, name: &str, digest: &str, n: u64) -> String {
        format!("{kind}:{}#{n}", super::digest(&json!([kind, name, digest])))
    }

    #[test]
    fn concurrent_calls_find_their_own_entries_in_any_order() {
        let journal = Journal::new();
        let Begin::Live(a) = journal.begin("http", "GET a", "1", true) else { panic!() };
        let Begin::Live(b) = journal.begin("http", "GET b", "2", true) else { panic!() };
        let Begin::Live(again) = journal.begin("http", "GET a", "1", true) else { panic!() };
        a.finish(json!("a0"));
        b.finish(json!("b"));
        again.finish(json!("a1"));
        let resumed = Journal::resume(journal.freeze().unwrap());
        assert!(matches!(resumed.begin("http", "GET b", "2", true), Begin::Replay(v) if v == json!("b")));
        assert!(matches!(resumed.begin("http", "GET a", "1", true), Begin::Replay(v) if v == json!("a0")));
        assert!(matches!(resumed.begin("http", "GET a", "1", true), Begin::Replay(v) if v == json!("a1")));
        resumed.check_spent();
        assert!(resumed.diverged().is_none());
    }

    #[test]
    fn freezes_only_where_a_save_may_be_resumed() {
        let journal = Journal::new();
        let Begin::Live(done) = journal.begin("tool", "write", "a", false) else { panic!() };
        done.finish(json!({ "ok": true }));
        let Begin::Live(reading) = journal.begin("tool", "read", "b", true) else { panic!() };
        reading.record_before("read", &json!({ "path": "x" }));
        let Begin::Live(writing) = journal.begin("tool", "edit", "c", false) else { panic!() };
        assert_eq!(journal.freeze().unwrap_err(), "The run can't be suspended while edit is running.");
        drop(writing);
        let saved = journal.freeze().unwrap();
        assert_eq!(saved.entries.keys().cloned().collect::<Vec<_>>(), vec![key("tool", "write", "a", 0)]);
        assert_eq!(saved.before.get(&key("tool", "read", "b", 0)), Some(&Before { tool: "read".into(), input: json!({ "path": "x" }) }));
        // Nothing new starts once saved.
        assert!(matches!(journal.begin("tool", "write", "d", false), Begin::Frozen));
        drop(reading);

        let resumed = Journal::resume(saved);
        assert!(matches!(resumed.begin("tool", "write", "a", false), Begin::Replay(v) if v == json!({ "ok": true })));
        match resumed.begin("tool", "read", "b", true) {
            Begin::Live(token) => assert_eq!(token.before, Some(Before { tool: "read".into(), input: json!({ "path": "x" }) })),
            _ => panic!(),
        }
        // Another call runs live; the journaled one, never asked for again, makes the run diverged.
        let other = Journal::resume(Saved { entries: IndexMap::from([(key("tool", "write", "a", 0), Entry { name: "write".into(), digest: "a".into(), outcome: json!(1) })]), ..Default::default() });
        assert!(matches!(other.begin("tool", "edit", "a", false), Begin::Live(_)));
        other.check_spent();
        assert_eq!(other.diverged().as_deref(), Some("it never called write again"));
        assert!(other.stop.is_cancelled());
        assert!(matches!(other.begin("tool", "write", "a", false), Begin::Diverged));

        let held = Journal::new();
        held.unsaveable("The run holds a value Bun.file() returned, which can't be saved.");
        assert!(held.freeze().is_err());
    }
}
