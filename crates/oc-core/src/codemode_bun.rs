//! The `Bun` global of full Code Mode (`core/src/codemode/bun.ts`, 2.4.5): a subset of Bun's file APIs (`Bun.file`,
//! `Bun.write`, `Bun.Glob`) over the session's files, asking the permissions the file tools ask. `import ... from
//! "bun"` loads it too.
//!
//! `Bun.file` asks read permission, and external-directory approval outside the project, once: the file's own reads
//! don't ask again, and its writes ask only edit. A write shows its change as a diff when both sides are text and
//! records it among the files the program changed, as the write tool's would be.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use futures::future::BoxFuture;
use oc_codemode::host::{HostCall, HostFn, HostFunction, HostValue};
use oc_tools::file_access::{self, Kind, Target};
use oc_tools::file_mutation::{self, FileError};
use oc_tools::host::PermissionError;
use oc_tools::{ToolContext, ToolError};
use serde_json::{Map, Value};

use crate::codemode_diffs::Change;

type Outcome = Result<HostValue, HostValue>;

/// What a BunFile names: the path as the program wrote it, where it resolved to when `Bun.file` asked to read it, and
/// the part of the file a slice covers.
#[derive(Clone)]
struct Handle {
    name: String,
    target: Target,
    range: Option<(u64, u64)>,
    kind: String,
}

/// The run's side of the `Bun` global.
pub(crate) struct BunHost {
    ctx: ToolContext,
    /// Ends the run, as a declined tool call does.
    decline: Box<dyn Fn(ToolError) + Send + Sync>,
    /// Records a change among the files the program changed, and publishes it.
    record: Box<dyn Fn(Change) + Send + Sync>,
    /// A BunFile reaches a program as a copy and comes back as another, but its functions come back as themselves: its
    /// `bytes` function says which file a value passed to `Bun.write` is, and its type.
    handles: Mutex<Vec<(Arc<dyn HostFunction>, Handle)>>,
}

impl BunHost {
    pub(crate) fn new(
        ctx: ToolContext,
        decline: Box<dyn Fn(ToolError) + Send + Sync>,
        record: Box<dyn Fn(Change) + Send + Sync>,
    ) -> Arc<BunHost> {
        Arc::new(BunHost { ctx, decline, record, handles: Mutex::new(Vec::new()) })
    }

    fn handle_of(&self, value: &HostValue) -> Option<Handle> {
        let bytes = method(value, "bytes")?;
        self.handles.lock().unwrap().iter().find(|(f, _)| Arc::ptr_eq(f, &bytes)).map(|(_, h)| h.clone())
    }

    /// A permission error reaches the program as core reports it; a decline ends the run.
    fn permission(&self, error: PermissionError) -> HostValue {
        match error {
            PermissionError::Corrected { feedback } => HostValue::error("Error", feedback),
            PermissionError::Blocked { message } | PermissionError::Other { message } => HostValue::error("Error", message),
            declined => {
                (self.decline)(declined.into_tool_error(""));
                HostValue::error("Error", "")
            }
        }
    }

    async fn ask(&self, action: &str, resource: &str, metadata: Option<oc_schema::Metadata>) -> Result<(), HostValue> {
        let request = self.ctx.permission(action, vec![resource.to_string()], Some(vec!["*".into()]), metadata);
        self.ctx.host.ask_permission(request).await.map_err(|e| self.permission(e))
    }

    async fn external(&self, target: &Target) -> Result<(), HostValue> {
        file_access::authorize_external(&self.ctx, &[target], None).await.map_err(|e| self.permission(e))
    }
}

/// The `Bun` extension of a run.
pub(crate) fn extension(host: &Arc<BunHost>) -> Arc<dyn oc_codemode::host::Extension> {
    let weak = Arc::downgrade(host);
    let file = {
        let weak = weak.clone();
        HostFn::new("file", 2, move |args| match weak.upgrade() {
            Some(host) => open(host, args),
            None => gone(),
        })
        .into_value()
    };
    let write = {
        let weak = weak.clone();
        HostFn::new("write", 3, move |args| match weak.upgrade() {
            Some(host) => write_to(host, args),
            None => gone(),
        })
        .asynchronous()
        .into_value()
    };
    let glob = {
        let weak = weak.clone();
        HostFn::new("Glob", 1, move |args| match weak.upgrade() {
            Some(host) => glob_object(host, args),
            None => gone(),
        })
        .constructible()
        .into_value()
    };
    Arc::new(oc_codemode::host::GlobalsExtension {
        name: "bun".into(),
        globals: vec![("Bun".into(), HostValue::Object(vec![("file".into(), file), ("write".into(), write), ("Glob".into(), glob)]))],
        modules: vec![("bun".into(), "Bun".into())],
    })
}

fn gone() -> HostCall {
    HostCall::Ready(Err(HostValue::error("Error", "Code Mode Bun needs the session's file services.")))
}

fn type_error(message: impl Into<String>) -> HostValue {
    HostValue::error("TypeError", message)
}

/// Only part of Bun's options are implemented. Naming another fails, since ignoring it would give a wrong result.
fn supports(api: &str, options: Option<&HostValue>, supported: &[&str]) -> Result<(), HostValue> {
    let Some(HostValue::Object(fields)) = options else { return Ok(()) };
    match fields.iter().find(|(key, _)| !supported.contains(&key.as_str())) {
        None => Ok(()),
        Some((key, _)) => Err(type_error(format!(
            "{api} does not support the \"{key}\" option in Code Mode. Supported options: {}.",
            supported.join(", ")
        ))),
    }
}

fn field<'a>(options: Option<&'a HostValue>, key: &str) -> Option<&'a HostValue> {
    match options {
        Some(HostValue::Object(fields)) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

/// A path or a `file:` URL, as `fileURLToPath` reads one.
fn to_path(input: &HostValue) -> Result<String, HostValue> {
    let text = match input {
        HostValue::String(s) if !s.starts_with("file:") => return Ok(s.clone()),
        HostValue::String(s) | HostValue::Url(s) => s.clone(),
        _ => return Err(type_error("The \"path\" argument must be of type string or an instance of URL.")),
    };
    let url = url::Url::parse(&text).map_err(|_| type_error(format!("Invalid URL: {text}")))?;
    if url.scheme() != "file" {
        return Err(type_error("The URL must be of scheme file"));
    }
    url.to_file_path().map(|p| p.to_string_lossy().into_owned()).map_err(|_| type_error("File URL path must be absolute"))
}

/// Node's error for a failed file operation: `code`, `errno`, `syscall` and `path`, so `e.code === "ENOENT"` works.
fn node_error(error: &FileError, syscall: &str, file: &str) -> HostValue {
    let (code, message, errno) = match error {
        FileError::NotFound => ("ENOENT", "no such file or directory", -2.0),
        FileError::WrongKind(kind) if kind == "directory" => ("EISDIR", "illegal operation on a directory", -21.0),
        FileError::WrongKind(_) => ("ENOTDIR", "not a directory", -20.0),
        FileError::Failed(message) | FileError::Machine(message) => return HostValue::error("Error", message.clone()),
        FileError::InvalidUtf8 => return HostValue::error("Error", file_mutation::INVALID_UTF8),
    };
    HostValue::Error {
        name: "Error".into(),
        message: format!("{code}: {message}, {syscall} '{file}'"),
        cause: None,
        fields: vec![
            ("code".into(), HostValue::String(code.into())),
            ("errno".into(), HostValue::Number(errno)),
            ("syscall".into(), HostValue::String(syscall.into())),
            ("path".into(), HostValue::String(file.into())),
        ],
    }
}

fn io_error(error: &std::io::Error, path: &Path) -> FileError {
    if error.kind() == std::io::ErrorKind::NotADirectory {
        return FileError::WrongKind("file".into());
    }
    FileError::from_io(error, path)
}

/// What a path leads to, through a symlink. A directory behind a link keeps the link's own size.
fn followed(path: &Path) -> Result<std::fs::Metadata, FileError> {
    let own = std::fs::symlink_metadata(path).map_err(|e| io_error(&e, path))?;
    if !own.file_type().is_symlink() {
        return Ok(own);
    }
    std::fs::metadata(path).map_err(|e| io_error(&e, path))
}

fn modified_ms(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn kind_of(path: &Path) -> Option<&'static str> {
    std::fs::symlink_metadata(path).ok().map(|m| {
        if m.is_dir() {
            "directory"
        } else if m.file_type().is_symlink() {
            "symlink"
        } else {
            "file"
        }
    })
}

/// A BunFile's own asynchronous function: the program gets a promise, which a failure rejects.
fn later(name: &str, length: usize, run: impl Fn(Vec<HostValue>) -> BoxFuture<'static, Outcome> + Send + Sync + 'static) -> Arc<dyn HostFunction> {
    HostFn::new(name, length, move |args| HostCall::Pending(run(args))).into_arc()
}

// `Bun.file(path, { type })`.
fn open(host: Arc<BunHost>, args: Vec<HostValue>) -> HostCall {
    if let Err(e) = supports("Bun.file", args.get(1), &["type"]) {
        return HostCall::Ready(Err(e));
    }
    let name = match args.first().map(to_path).unwrap_or_else(|| Err(type_error("Bun.file expects a path."))) {
        Ok(name) => name,
        Err(e) => return HostCall::Ready(Err(e)),
    };
    let kind = match field(args.get(1), "type") {
        Some(HostValue::String(t)) => t.clone(),
        _ => mime(&name).to_string(),
    };
    HostCall::Block(Box::pin(async move {
        let target = file_access::authorize_read(&host.ctx, &name, None).await.map_err(|e| host.permission(e))?;
        // Bun reads `size` and `lastModified` when a program asks for them; a program's copy can't ask later. A missing
        // file has Bun's values for one.
        let (size, last_modified) = match followed(&target.absolute) {
            Ok(meta) => (meta.len(), modified_ms(&meta).trunc()),
            Err(FileError::NotFound) => (0, (2f64.powi(52) - 1.0)),
            Err(e) => return Err(node_error(&e, "stat", &name)),
        };
        Ok(file_value(&host, Handle { name, target, range: None, kind }, size, last_modified))
    }))
}

// The part of Bun's BunFile that is implemented.
fn file_value(host: &Arc<BunHost>, handle: Handle, size: u64, last_modified: f64) -> HostValue {
    let weak = Arc::downgrade(host);
    let with = |handle: &Handle, f: fn(Arc<BunHost>, Handle, Vec<HostValue>) -> BoxFuture<'static, Outcome>| {
        let (weak, handle) = (weak.clone(), handle.clone());
        move |args: Vec<HostValue>| -> BoxFuture<'static, Outcome> {
            match weak.upgrade() {
                Some(host) => f(host, handle.clone(), args),
                None => Box::pin(async { Err(HostValue::error("Error", "Code Mode Bun needs the session's file services.")) }),
            }
        }
    };
    let bytes = later("bytes", 0, with(&handle, |host, handle, _| Box::pin(async move { read(&host, &handle).map(HostValue::Bytes) })));
    host.handles.lock().unwrap().push((bytes.clone(), handle.clone()));
    let unlink = later("unlink", 0, with(&handle, |host, handle, _| Box::pin(async move { remove(&host, &handle).await })));
    let slice = {
        let (weak, handle) = (weak.clone(), handle.clone());
        HostFn::new("slice", 3, move |args| {
            let Some(host) = weak.upgrade() else { return gone() };
            // As Blob.slice: a negative index counts from the end, and a string in any position is the new type.
            let index = |value: Option<&HostValue>, fallback: u64| match value {
                Some(HostValue::Number(n)) if *n < 0.0 => (size as f64 + n.trunc()).max(0.0) as u64,
                Some(HostValue::Number(n)) => (n.trunc() as u64).min(size),
                _ => fallback,
            };
            let start = index(args.first(), 0);
            let length = index(args.get(1), size).saturating_sub(start);
            let kind = args.iter().find_map(|a| a.as_str().map(String::from)).unwrap_or_else(|| handle.kind.clone());
            let offset = handle.range.map(|(o, _)| o).unwrap_or(0) + start;
            let sliced = Handle { range: Some((offset, length)), kind, ..handle.clone() };
            HostCall::Ready(Ok(file_value(&host, sliced, length, last_modified)))
        })
        .into_value()
    };
    let writer = {
        let (weak, handle) = (weak.clone(), handle.clone());
        HostFn::new("writer", 1, move |args| match weak.upgrade() {
            Some(host) => match supports("A file writer", args.first(), &["highWaterMark"]) {
                Err(e) => HostCall::Ready(Err(e)),
                Ok(()) => {
                    let mark = match field(args.first(), "highWaterMark") {
                        Some(HostValue::Number(n)) => *n,
                        _ => f64::INFINITY,
                    };
                    HostCall::Ready(Ok(writer_value(host, handle.clone(), mark)))
                }
            },
            None => gone(),
        })
        .into_value()
    };
    HostValue::Object(vec![
        ("name".into(), HostValue::String(handle.name.clone())),
        ("type".into(), HostValue::String(handle.kind.clone())),
        ("size".into(), HostValue::Number(size as f64)),
        ("lastModified".into(), HostValue::Number(last_modified)),
        ("text".into(), HostValue::Function(later("text", 0, with(&handle, |host, handle, _| {
            Box::pin(async move { read(&host, &handle).map(|b| HostValue::String(decode(&b))) })
        })))),
        // The program catches the SyntaxError JSON.parse throws, as it would from Bun.
        ("json".into(), HostValue::Function(later("json", 0, with(&handle, |host, handle, _| {
            Box::pin(async move { read(&host, &handle).and_then(|b| parse_json(&decode(&b))) })
        })))),
        ("bytes".into(), HostValue::Function(bytes)),
        // An ArrayBuffer of only the bytes read, which crosses as one (2.6.4, #70511; a Uint8Array before).
        ("arrayBuffer".into(), HostValue::Function(later("arrayBuffer", 0, with(&handle, |host, handle, _| {
            Box::pin(async move { read(&host, &handle).map(HostValue::ArrayBuffer) })
        })))),
        // As in Bun, only a file exists: a directory doesn't.
        ("exists".into(), HostValue::Function(later("exists", 0, with(&handle, |_, handle, _| {
            Box::pin(async move { Ok(HostValue::Bool(followed(&handle.target.absolute).is_ok_and(|m| m.is_file()))) })
        })))),
        ("stat".into(), HostValue::Function(later("stat", 0, with(&handle, |_, handle, _| Box::pin(async move { stat(&handle) }))))),
        ("slice".into(), slice),
        ("write".into(), HostValue::Function(later("write", 1, with(&handle, |host, handle, args| {
            Box::pin(async move { write(&host, Dest::Handle(handle), args.into_iter().next().unwrap_or(HostValue::Undefined), true).await })
        })))),
        ("delete".into(), HostValue::Function(unlink.clone())),
        ("unlink".into(), HostValue::Function(unlink)),
        ("writer".into(), writer),
    ])
}

fn read(host: &BunHost, handle: &Handle) -> Result<Vec<u8>, HostValue> {
    let _ = host;
    let path = &handle.target.absolute;
    let meta = followed(path).map_err(|e| node_error(&e, "open", &handle.name))?;
    if meta.is_dir() {
        return Err(node_error(&FileError::WrongKind("directory".into()), "open", &handle.name));
    }
    let bytes = std::fs::read(path).map_err(|e| node_error(&io_error(&e, path), "open", &handle.name))?;
    Ok(match handle.range {
        None => bytes,
        Some((offset, length)) => {
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(length as usize).min(bytes.len());
            bytes[start..end].to_vec()
        }
    })
}

// The part of Node's Stats that the file's environment can tell.
fn stat(handle: &Handle) -> Outcome {
    let meta = followed(&handle.target.absolute).map_err(|e| node_error(&e, "stat", &handle.name))?;
    let mtime = modified_ms(&meta);
    let flag = |name: &str, value: bool| {
        (name.to_string(), HostFn::new(name, 0, move |_| HostCall::Ready(Ok(HostValue::Bool(value)))).into_value())
    };
    Ok(HostValue::Object(vec![
        ("size".into(), HostValue::Number(meta.len() as f64)),
        ("mtimeMs".into(), HostValue::Number(mtime)),
        ("mtime".into(), HostValue::Date(mtime.trunc())),
        flag("isFile", meta.is_file()),
        flag("isDirectory", meta.is_dir()),
        flag("isSymbolicLink", meta.file_type().is_symlink()),
    ]))
}

// As in Bun, `delete` removes a file, never a directory. It holds the file's mutation lock, as a patch that deletes a
// file does.
async fn remove(host: &BunHost, handle: &Handle) -> Outcome {
    let target = &handle.target;
    let _guard = file_mutation::with_lock(std::slice::from_ref(&target.absolute)).await;
    let meta = std::fs::symlink_metadata(&target.absolute).map_err(|e| node_error(&io_error(&e, &target.absolute), "unlink", &handle.name))?;
    if meta.is_dir() {
        return Err(node_error(&FileError::WrongKind("directory".into()), "unlink", &handle.name));
    }
    host.ask("edit", &target.resource, None).await?;
    file_mutation::remove(&target.absolute).map_err(|e| node_error(&e, "unlink", &handle.name))?;
    host.ctx.host.files_changed(&host.ctx.session_id, std::slice::from_ref(&target.absolute)).await;
    // Removing a file builds no diff, so the change is recorded without counts.
    (host.record)(Change { file: target.resource.clone(), status: "deleted".into(), additions: None, deletions: None, patch: None });
    Ok(HostValue::Undefined)
}

enum Dest {
    Path(String),
    Handle(Handle),
}

impl Dest {
    fn name(&self) -> &str {
        match self {
            Dest::Path(name) => name,
            Dest::Handle(handle) => &handle.name,
        }
    }
}

// `Bun.write(destination, data, { createPath })`: the bytes written. The destination is a path or a BunFile; the data
// is text, bytes, a BunFile to copy, or a response, whose body is read here. Like Bun, it creates missing parent
// directories unless `createPath` is false.
fn write_to(host: Arc<BunHost>, args: Vec<HostValue>) -> HostCall {
    if let Err(e) = supports("Bun.write", args.get(2), &["createPath"]) {
        return HostCall::Ready(Err(e));
    }
    let destination = args.first().cloned().unwrap_or(HostValue::Undefined);
    let to = match &destination {
        HostValue::String(_) | HostValue::Url(_) => match to_path(&destination) {
            Ok(path) => Dest::Path(path),
            Err(e) => return HostCall::Ready(Err(e)),
        },
        other => match host.handle_of(other) {
            Some(handle) => Dest::Handle(handle),
            None => return HostCall::Ready(Err(type_error("Bun.write expects a path or a BunFile to write to."))),
        },
    };
    let parents = !matches!(field(args.get(2), "createPath"), Some(HostValue::Bool(false)));
    let data = args.get(1).cloned().unwrap_or(HostValue::Undefined);
    HostCall::Pending(Box::pin(async move { write(&host, to, data, parents).await }))
}

async fn write(host: &BunHost, to: Dest, data: HostValue, parents: bool) -> Outcome {
    // A copy asks edit without a diff of the file.
    let (bytes, diff) = match host.handle_of(&data) {
        Some(from) => (read(host, &from)?, false),
        None => (contents(data).await?, true),
    };
    put(host, &to, bytes, Put { parents, diff, append: false }).await
}

#[derive(Clone, Copy)]
struct Put {
    parents: bool,
    diff: bool,
    append: bool,
}

// Writes exactly these bytes, with no formatting and no BOM handling, after asking edit permission. The request shows
// the change as a diff when both sides are text, like the write tool's. An append never reads the file: its diff shows
// only what it adds. Like an edit, it holds the file's mutation lock from reading the file to writing it.
async fn put(host: &BunHost, to: &Dest, bytes: Vec<u8>, options: Put) -> Outcome {
    let name = to.name().to_string();
    let target = match to {
        Dest::Path(path) => {
            let target = file_access::resolve(&host.ctx, path, Some(Kind::File));
            host.external(&target).await?;
            target
        }
        Dest::Handle(handle) => handle.target.clone(),
    };
    let _guard = file_mutation::with_lock(std::slice::from_ref(&target.absolute)).await;
    let kind = kind_of(&target.absolute);
    if kind == Some("directory") {
        return Err(node_error(&FileError::WrongKind("directory".into()), "open", &name));
    }
    if kind.is_none() && !options.parents && target.absolute.parent().is_some_and(|parent| kind_of(parent).is_none()) {
        return Err(node_error(&FileError::NotFound, "open", &name));
    }
    let after = options.diff.then(|| String::from_utf8(bytes.clone()).ok()).flatten();
    let before = if after.is_none() || options.append || kind.is_none() {
        Some(String::new())
    } else {
        let current = std::fs::read(&target.absolute).map_err(|e| node_error(&io_error(&e, &target.absolute), "open", &name))?;
        String::from_utf8(current).ok()
    };
    let status = if kind.is_none() { "added" } else { "modified" };
    let preview = match (&before, &after) {
        (Some(before), Some(after)) => Some(oc_tools::file_diff::file_diff(&target.resource, before, after, status)),
        _ => None,
    };
    let metadata = preview.as_ref().map(|p| {
        let mut m = oc_schema::Metadata::new();
        m.insert("files".into(), Value::Array(vec![p.to_json()]));
        m
    });
    host.ask("edit", &target.resource, metadata).await?;
    let written = if options.append { append(&target.absolute, &bytes) } else { file_mutation::write_bytes(&target.absolute, &bytes) };
    written.map_err(|e| node_error(&e, "open", &name))?;
    host.ctx.host.files_changed(&host.ctx.session_id, std::slice::from_ref(&target.absolute)).await;
    // The run's record reuses the request's diff. An append's diff starts at an empty file, so only its counts hold.
    let change = if options.append {
        Some(Change {
            file: target.resource.clone(),
            status: status.into(),
            additions: after.as_deref().map(|t| lines(t) as f64),
            deletions: after.as_ref().map(|_| 0.0),
            patch: None,
        })
    } else {
        match &preview {
            // An overwrite that changed nothing is no change.
            Some(p) if status == "modified" && p.additions == 0 && p.deletions == 0 => None,
            Some(p) => Some(Change {
                file: target.resource.clone(),
                status: status.into(),
                additions: Some(p.additions as f64),
                deletions: Some(p.deletions as f64),
                patch: Some(p.patch.clone()),
            }),
            None => Some(Change { file: target.resource.clone(), status: status.into(), additions: None, deletions: None, patch: None }),
        }
    };
    if let Some(change) = change {
        (host.record)(change);
    }
    Ok(HostValue::Number(bytes.len() as f64))
}

fn append(path: &Path, bytes: &[u8]) -> Result<(), FileError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).create(true).open(path).map_err(|e| io_error(&e, path))?;
    file.write_all(bytes).map_err(|e| io_error(&e, path))
}

fn lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let count = text.matches('\n').count() + 1;
    count - usize::from(text.ends_with('\n'))
}

// A value from a program is a plain copy, so its functions are among its own entries.
fn method(value: &HostValue, key: &str) -> Option<Arc<dyn HostFunction>> {
    match value {
        HostValue::Object(fields) => fields.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
            HostValue::Function(f) => Some(f.clone()),
            _ => None,
        }),
        _ => None,
    }
}

// Like Bun, a number or a boolean is written as its text.
fn to_bytes(value: &HostValue) -> Option<Vec<u8>> {
    match value {
        HostValue::String(s) => Some(s.as_bytes().to_vec()),
        HostValue::Number(n) => Some(oc_codemode::number::to_string(*n).into_bytes()),
        HostValue::Bool(b) => Some(b.to_string().into_bytes()),
        // 2.6.4: an ArrayBuffer crosses as itself (`arrayBuffers: "preserve"`) and is written as its bytes.
        HostValue::Bytes(b) | HostValue::Buffer(b) | HostValue::ArrayBuffer(b) => Some(b.clone()),
        _ => None,
    }
}

fn unwritable() -> HostValue {
    type_error("Bun.write expects a string, a Uint8Array, an ArrayBuffer, a BunFile, or a Response as the data to write.")
}

// Only a host function crosses back from a program, so a `bytes`, `arrayBuffer` or `text` function here is one a host
// value came with, such as a `fetch` response's.
async fn contents(data: HostValue) -> Result<Vec<u8>, HostValue> {
    if let Some(bytes) = to_bytes(&data) {
        return Ok(bytes);
    }
    let body = method(&data, "bytes").or_else(|| method(&data, "arrayBuffer")).or_else(|| method(&data, "text")).ok_or_else(unwritable)?;
    let result = match body.call(Vec::new()) {
        HostCall::Ready(result) => result,
        HostCall::Pending(work) | HostCall::Block(work) => work.await,
    }?;
    to_bytes(&result).ok_or_else(unwritable)
}

// As `text()` does in Bun: UTF-8 without a leading byte order mark.
fn decode(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').map(String::from).unwrap_or_else(|| text.into_owned())
}

fn parse_json(text: &str) -> Outcome {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(json_value(value)),
        Err(_) => {
            let message = match oc_codemode::stdlib::json::parse_json(&oc_codemode::value::JsStr::from(text)) {
                Err(message) => message,
                Ok(_) => "JSON Parse error: Unable to parse JSON string".into(),
            };
            Err(HostValue::error("SyntaxError", message))
        }
    }
}

fn json_value(value: Value) -> HostValue {
    match value {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(b),
        Value::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => HostValue::String(s),
        Value::Array(items) => HostValue::Array(items.into_iter().map(json_value).collect()),
        Value::Object(map) => HostValue::Object(map.into_iter().map(|(k, v)| (k, json_value(v))).collect()),
    }
}

// A subset of Bun's FileSink. Chunks collect here until a flush: the first replaces the file and later ones append to
// it, so a long write asks edit once per flush, with what that flush adds. As in Bun, a missing parent directory fails
// the flush.
fn writer_value(host: Arc<BunHost>, handle: Handle, mark: f64) -> HostValue {
    struct Sink {
        chunks: Vec<u8>,
        started: bool,
    }
    let sink = Arc::new(Mutex::new(Sink { chunks: Vec::new(), started: false }));
    let weak: Weak<BunHost> = Arc::downgrade(&host);
    let flush = {
        let (sink, weak, handle) = (sink.clone(), weak.clone(), handle.clone());
        Arc::new(move || -> BoxFuture<'static, Outcome> {
            let (sink, weak, handle) = (sink.clone(), weak.clone(), handle.clone());
            Box::pin(async move {
                let (chunks, started) = {
                    let sink = sink.lock().unwrap();
                    (sink.chunks.clone(), sink.started)
                };
                if chunks.is_empty() {
                    return Ok(HostValue::Number(0.0));
                }
                let Some(host) = weak.upgrade() else { return Err(HostValue::error("Error", "Code Mode Bun needs the session's file services.")) };
                let written = put(&host, &Dest::Handle(handle), chunks, Put { parents: false, diff: true, append: started }).await?;
                let mut sink = sink.lock().unwrap();
                sink.started = true;
                sink.chunks.clear();
                Ok(written)
            })
        })
    };
    let write = {
        let (sink, flush) = (sink.clone(), flush.clone());
        HostFn::new("write", 1, move |args| {
            let bytes = match args.first() {
                Some(chunk @ (HostValue::String(_) | HostValue::Bytes(_) | HostValue::Buffer(_) | HostValue::ArrayBuffer(_))) => {
                    to_bytes(chunk).unwrap_or_default()
                }
                _ => return HostCall::Ready(Err(type_error("A file writer takes a string, a Uint8Array, or an ArrayBuffer."))),
            };
            let length = bytes.len();
            let buffered = {
                let mut sink = sink.lock().unwrap();
                sink.chunks.extend_from_slice(&bytes);
                sink.chunks.len()
            };
            if (buffered as f64) < mark {
                return HostCall::Ready(Ok(HostValue::Number(length as f64)));
            }
            let work = flush();
            HostCall::Block(Box::pin(async move {
                work.await?;
                Ok(HostValue::Number(length as f64))
            }))
        })
        .into_value()
    };
    let flushing = |name: &str| {
        let flush = flush.clone();
        HostFn::new(name, 0, move |_| HostCall::Block(flush())).into_value()
    };
    HostValue::Object(vec![("write".into(), write), ("flush".into(), flushing("flush")), ("end".into(), flushing("end"))])
}

// `new Bun.Glob(pattern)`: `scan` and `scanSync` both give an array, which `for` and `for await` both take; `match`
// takes a dot file that a scan without `dot` leaves out.
fn glob_object(host: Arc<BunHost>, args: Vec<HostValue>) -> HostCall {
    let Some(HostValue::String(pattern)) = args.first().cloned() else {
        return HostCall::Ready(Err(type_error("Bun.Glob expects a pattern string.")));
    };
    let weak = Arc::downgrade(&host);
    let scan = |name: &str| {
        let (weak, pattern) = (weak.clone(), pattern.clone());
        HostFn::new(name, 1, move |args| match weak.upgrade() {
            Some(host) => scan(host, pattern.clone(), args.into_iter().next()),
            None => gone(),
        })
        .into_value()
    };
    let matcher = {
        let pattern = pattern.clone();
        HostFn::new("match", 1, move |args| {
            let name = args.first().and_then(HostValue::as_str).unwrap_or_default().to_string();
            HostCall::Ready(Ok(HostValue::Bool(oc_codemode::glob::matches(&pattern, &name))))
        })
        .into_value()
    };
    HostCall::Ready(Ok(HostValue::Object(vec![("scan".into(), scan("scan")), ("scanSync".into(), scan("scanSync")), ("match".into(), matcher)])))
}

fn scan(host: Arc<BunHost>, pattern: String, options: Option<HostValue>) -> HostCall {
    let options = match options {
        Some(HostValue::String(cwd)) => Some(HostValue::Object(vec![("cwd".into(), HostValue::String(cwd))])),
        other => other,
    };
    if let Err(e) = supports("A Bun.Glob scan", options.as_ref(), &["cwd", "dot", "absolute", "onlyFiles"]) {
        return HostCall::Ready(Err(e));
    }
    let flag = |key: &str| match field(options.as_ref(), key) {
        Some(HostValue::Bool(b)) => Some(*b),
        _ => None,
    };
    let cwd = match field(options.as_ref(), "cwd") {
        Some(HostValue::String(cwd)) => cwd.clone(),
        _ => ".".into(),
    };
    let (dot, absolute, only_files) = (flag("dot") == Some(true), flag("absolute") == Some(true), flag("onlyFiles") != Some(false));
    HostCall::Block(Box::pin(async move {
        let entries = glob(&host, &pattern, &cwd, dot).await?;
        Ok(HostValue::Array(
            entries
                .into_iter()
                .filter(|entry| !only_files || entry.kind == "file")
                .map(|entry| HostValue::String(if absolute { entry.absolute } else { entry.path }))
                .collect(),
        ))
    }))
}

struct Entry {
    path: String,
    absolute: String,
    kind: &'static str,
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// The entries under `cwd` that a pattern matches, each by its path as the pattern names it, without a leading `./`.
async fn glob(host: &BunHost, given: &str, cwd: &str, dot: bool) -> Result<Vec<Entry>, HostValue> {
    let origin = file_access::resolve(&host.ctx, cwd, Some(Kind::Directory));
    let raw = if cfg!(windows) { given.replace('\\', "/") } else { given.to_string() };
    let mut pattern = raw.as_str();
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest;
    }
    let pattern = pattern.to_string();
    let segments: Vec<&str> = pattern.split('/').collect();
    let wild = segments.iter().position(|s| s.chars().any(|c| "*?[]{}()!+@".contains(c)));
    // The fixed part of the pattern is where listing starts. An absolute pattern keeps its root and gives absolute
    // paths. Ask read permission for the listing root, and external-directory approval where it lists outside the
    // project.
    let absolute = Path::new(&pattern).is_absolute() || pattern.starts_with('/');
    let prefix = match wild {
        None => segments.join("/"),
        Some(w) => segments[..w].join("/"),
    };
    let fixed = if absolute && prefix.is_empty() { "/".to_string() } else if prefix.is_empty() { ".".to_string() } else { prefix };
    let listing = if absolute { fixed.clone() } else { slash(&Path::new(cwd).join(&fixed)) };
    let target = file_access::resolve(&host.ctx, &listing, Some(Kind::Directory));
    host.external(&target).await?;
    let mut metadata = oc_schema::Metadata::new();
    metadata.insert("root".into(), Value::String(cwd.to_string()));
    host.ask("read", &target.resource, Some(metadata)).await?;
    let root = target.absolute.clone();
    let Some(wild) = wild else {
        let Some(kind) = kind_of(&root) else { return Ok(Vec::new()) };
        return Ok(vec![Entry { path: pattern.clone(), absolute: slash(&root), kind: entry_kind(kind) }]);
    };
    // Deep enough for every segment after the fixed part; `**` can match any depth. Without `dot`, only a segment that
    // names a leading dot itself matches inside a hidden directory.
    let depth = if pattern.contains("**") { usize::MAX } else { segments.len() - wild };
    let names_dot = segments[wild..].iter().any(|s| names_leading_dot(s));
    let hidden = dot || names_dot;
    let mut entries = Vec::new();
    // As in Bun, a fixed part that isn't a directory matches nothing, while a `cwd` that isn't one fails.
    match walk(&root, depth, hidden, "", &mut entries) {
        Ok(()) => {}
        Err(_) if wild > 0 => return Ok(Vec::new()),
        Err(e) => return Err(node_error(&e, "scandir", cwd)),
    }
    let relative_root = oc_tools::util::relative(&origin.absolute, &root);
    Ok(entries
        .into_iter()
        .filter_map(|(path, kind)| {
            let full = root.join(&path);
            // Paths relative to `origin`, or absolute for an absolute pattern.
            let matched = if absolute {
                slash(&full)
            } else if relative_root.is_empty() {
                path.clone()
            } else {
                format!("{}/{path}", slash(Path::new(&relative_root)))
            };
            if !matches(&pattern, &matched, dot) {
                return None;
            }
            Some(Entry { path: matched, absolute: slash(&full), kind })
        })
        .collect())
}

fn entry_kind(kind: &str) -> &'static str {
    match kind {
        "directory" => "directory",
        "symlink" => "symlink",
        _ => "file",
    }
}

fn names_leading_dot(segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    chars.iter().enumerate().any(|(i, c)| *c == '.' && (i == 0 || matches!(chars[i - 1], '{' | ',' | '(' | '|')))
}

/// `Glob.matcher(pattern, { dot })`: Bun's matching, where a segment starting with a dot matches only a pattern
/// segment that names the dot itself unless `dot` is set.
fn matches(pattern: &str, path: &str, dot: bool) -> bool {
    if !oc_codemode::glob::matches(pattern, path) {
        return false;
    }
    if dot {
        return true;
    }
    let hidden = path.split('/').any(|s| s.starts_with('.') && s != "." && s != "..");
    !hidden || pattern.split('/').any(names_leading_dot)
}

// Lists `depth` levels below `directory`: 1 is its own entries. It goes into a directory whose name starts with a dot
// only when `hidden` is set. As in Bun without `followSymlinks`, a symlink is neither a file nor a directory to look
// inside.
fn walk(directory: &Path, depth: usize, hidden: bool, prefix: &str, out: &mut Vec<(String, &'static str)>) -> Result<(), FileError> {
    let here: PathBuf = if prefix.is_empty() { directory.to_path_buf() } else { directory.join(prefix) };
    let mut items: Vec<(String, &'static str)> = std::fs::read_dir(&here)
        .map_err(|e| io_error(&e, &here))?
        .filter_map(Result::ok)
        .map(|entry| {
            let kind = match entry.file_type() {
                Ok(t) if t.is_dir() => "directory",
                Ok(t) if t.is_symlink() => "symlink",
                _ => "file",
            };
            (entry.file_name().to_string_lossy().into_owned(), kind)
        })
        .collect();
    items.sort();
    for (name, kind) in items {
        let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        out.push((path.clone(), kind));
        if depth > 1 && kind == "directory" && (hidden || !name.starts_with('.')) {
            walk(directory, depth - 1, hidden, &path, out)?;
        }
    }
    Ok(())
}

// Bun's MIME types for common extensions, with the charset Bun adds to some text types.
fn mime(name: &str) -> &'static str {
    let extension = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" | "ini" => "text/plain;charset=utf-8",
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => "text/javascript;charset=utf-8",
        "json" | "map" => "application/json;charset=utf-8",
        "html" | "htm" => "text/html;charset=utf-8",
        "css" => "text/css;charset=utf-8",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "yaml" | "yml" => "text/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "mp3" => "audio/mpeg",
        "wav" => "audio/x-wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

/// What to show for a Bun call: the file tool it stands in for, or else the function and its path or pattern.
pub(crate) fn display(host: &BunHost, name: &str, args: &[HostValue]) -> (String, Map<String, Value>) {
    let shown = |value: Option<&HostValue>| -> String {
        match value {
            Some(v) => match host.handle_of(v) {
                Some(handle) => handle.name,
                None => oc_codemode::execute_tool::js_string(v),
            },
            None => "undefined".into(),
        }
    };
    let path = shown(args.first());
    let from = args.get(1).and_then(|v| host.handle_of(v)).map(|h| h.name);
    let mut input = Map::new();
    let tool = match name {
        "Bun.file" => {
            input.insert("path".into(), Value::String(path));
            "read"
        }
        "Bun.Glob" => {
            input.insert("pattern".into(), Value::String(path));
            "glob"
        }
        "Bun.write" => {
            input.insert("path".into(), Value::String(path));
            if let Some(from) = from {
                input.insert("from".into(), Value::String(from));
            }
            "write"
        }
        _ => {
            input.insert("method".into(), Value::String(name.rsplit('.').next().unwrap_or(name).to_string()));
            input.insert("path".into(), Value::String(path));
            "Bun"
        }
    };
    (tool.to_string(), input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_counts() {
        assert_eq!(lines(""), 0);
        assert_eq!(lines("a"), 1);
        assert_eq!(lines("a\n"), 1);
        assert_eq!(lines("a\nb"), 2);
    }

    #[test]
    fn dot_files_need_dot_or_a_dot_segment() {
        assert!(matches("**/*.ts", "src/a.ts", false));
        assert!(!matches("**/*.ts", ".hidden/a.ts", false));
        assert!(matches("**/*.ts", ".hidden/a.ts", true));
        assert!(matches(".hidden/*.ts", ".hidden/a.ts", false));
        assert!(names_leading_dot("{a,.b}"));
    }

    #[test]
    fn mime_types() {
        assert_eq!(mime("a.TS"), "text/javascript;charset=utf-8");
        assert_eq!(mime("noext"), "application/octet-stream");
    }
}
