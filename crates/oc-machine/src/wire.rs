//! Messages between the home and a machine's worker (2.4.5 `machine/wire.ts`), as UTF-8 JSON in frames. Bytes are
//! base64. Decoding follows the schemas: a message that does not match ends the link. Peer requests (worker to worker
//! over iroh) are not ported, so no `peer-*` message is ever sent; a `peer` answer or `peer-closed` is still read.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

/// The protocol of the messages after the handshake.
pub const PROTOCOL: i64 = 3;
/// The worker version this home recommends to a worker it refuses, and updates a machine to when none is named.
pub const WORKER_VERSION: &str = "0.2.0";
/// The optional protocol feature that writes a process's merged output straight to a file.
pub const OUTPUT_FILE: &str = "output-file";

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn int(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(i) = value.as_i64() {
        return (i.unsigned_abs() as f64 <= MAX_SAFE_INTEGER).then_some(i);
    }
    let f = value.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER).then_some(f as i64)
}

fn non_negative(value: Option<&Value>) -> Option<u64> {
    int(value).filter(|i| *i >= 0).map(|i| i as u64)
}

fn string(value: Option<&Value>) -> Option<String> {
    value?.as_str().map(str::to_string)
}

/// `optionalKey(String)`: absent is fine, present must be a string.
fn optional_string(object: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

fn optional_non_negative(object: &Map<String, Value>, key: &str) -> Result<Option<u64>, ()> {
    match object.get(key) {
        None => Ok(None),
        some => non_negative(some).map(Some).ok_or(()),
    }
}

fn optional_strings(object: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, ()> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => items.iter().map(|i| i.as_str().map(str::to_string).ok_or(())).collect::<Result<_, _>>().map(Some),
        Some(_) => Err(()),
    }
}

pub fn bytes(value: Option<&Value>) -> Option<Vec<u8>> {
    decode_base64(value?.as_str()?)
}

/// Standard base64 as the platform's own decoder reads it (2.5.1, #69227: `Uint8Array.fromBase64`): ASCII whitespace
/// is skipped, the padding may be left off and unused bits of the last character are ignored, but a character outside
/// the alphabet, padding in the wrong place or a lone last character is refused.
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const LOOSE: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true),
    );
    let whitespace = |c: char| matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ');
    let text: std::borrow::Cow<str> = if text.contains(whitespace) { text.chars().filter(|c| !whitespace(*c)).collect::<String>().into() } else { text.into() };
    // Padding, when there is any, completes the last group of four.
    if text.contains('=') && !text.len().is_multiple_of(4) {
        return None;
    }
    LOOSE.decode(text.as_bytes()).ok()
}

/// A process the worker still holds, as its hello lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub pid: u64,
    pub bytes: u64,
    pub running: bool,
}

/// The first message of every connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub os: String,
    pub arch: String,
    pub home: String,
    pub shell: Option<String>,
    pub instance: String,
    pub processes: Vec<Listed>,
    pub links: Vec<String>,
    pub version: Option<String>,
    pub capabilities: Option<Vec<String>>,
}

fn home_pattern() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^(?:/|[A-Za-z]:[\\/]|\\\\[^\\/]+[\\/]+[^\\/]+)").expect("regex"))
}

impl Hello {
    pub fn decode(value: &Value) -> Option<Hello> {
        let o = value.as_object()?;
        if o.get("type")?.as_str()? != "hello" || int(o.get("protocol"))? != PROTOCOL {
            return None;
        }
        let home = string(o.get("home"))?;
        if !home_pattern().is_match(&home) {
            return None;
        }
        let mut processes = Vec::new();
        for entry in o.get("processes")?.as_array()? {
            let e = entry.as_object()?;
            let listed = Listed {
                id: string(e.get("id"))?,
                pid: non_negative(e.get("pid"))?,
                bytes: non_negative(e.get("bytes"))?,
                running: match e.get("state")?.as_str()? {
                    "running" => true,
                    "exited" => {
                        // `code: Int`, or `code: null` with a `signal`.
                        match e.get("code")? {
                            Value::Null => {
                                string(e.get("signal"))?;
                            }
                            code => {
                                int(Some(code))?;
                            }
                        }
                        false
                    }
                    _ => return None,
                },
            };
            processes.push(listed);
        }
        Some(Hello {
            os: string(o.get("os"))?,
            arch: string(o.get("arch"))?,
            home,
            shell: optional_string(o, "shell").ok()?,
            instance: string(o.get("instance"))?,
            processes,
            links: optional_strings(o, "links").ok()?.unwrap_or_default(),
            version: optional_string(o, "version").ok()?,
            capabilities: optional_strings(o, "capabilities").ok()?,
        })
    }

    /// Whether the worker supports an optional protocol feature.
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.as_ref().is_some_and(|c| c.iter().any(|x| x == capability))
    }
}

/// A file's kind, as `Files` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    File,
    Directory,
    Symlink,
    Other,
}

impl FileType {
    pub fn parse(value: Option<&Value>) -> Option<FileType> {
        Some(match value?.as_str()? {
            "file" => FileType::File,
            "directory" => FileType::Directory,
            "symlink" => FileType::Symlink,
            "other" => FileType::Other,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FileType::File => "file",
            FileType::Directory => "directory",
            FileType::Symlink => "symlink",
            FileType::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileInfo {
    pub kind: FileType,
    pub size: u64,
    pub mtime_ms: f64,
}

impl FileInfo {
    fn parse(value: &Value) -> Option<FileInfo> {
        let o = value.as_object()?;
        let mtime = o.get("mtimeMs")?.as_f64()?;
        Some(FileInfo { kind: FileType::parse(o.get("type"))?, size: non_negative(o.get("size"))?, mtime_ms: mtime })
    }

    pub fn to_json(&self) -> Value {
        json!({ "type": self.kind.as_str(), "size": self.size, "mtimeMs": self.mtime_ms })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: FileType,
}

/// A successful file call's result.
#[derive(Debug, Clone, PartialEq)]
pub enum FsResult {
    None,
    Info(FileInfo),
    List(Vec<DirEntry>),
    Read(FileInfo, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum FsError {
    NotFound(String),
    Failed(String),
    WrongKind(String, FileType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    pub id: String,
    pub bytes: u64,
    pub code: Option<i64>,
    pub signal: Option<String>,
    pub lines: Option<u64>,
    pub output_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReply {
    pub req: Option<u64>,
    pub ok: bool,
    pub state: Option<String>,
    pub running_processes: Option<u64>,
    pub active_forwards: Option<u64>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

pub const UPDATE_STATES: [&str; 4] = ["downloading", "draining", "restarting", "up-to-date"];

/// Every message after the hello. A second hello is as bad as any other message that is not valid here.
#[derive(Debug, Clone, PartialEq)]
pub enum FromWorker {
    Started { id: String, pid: u64 },
    Failed { id: String, request: String, message: String },
    Output { id: String, offset: u64, stream: Stream, data: Vec<u8> },
    Stdin { id: String, req: u64, result: Result<(), String> },
    Exit(Exit),
    Fs { req: u64, result: Result<FsResult, FsError> },
    Peer { req: u64, result: Result<(), String> },
    PeerClosed { link: String },
    Update(UpdateReply),
}

impl FromWorker {
    pub fn decode(value: &Value) -> Option<FromWorker> {
        let o = value.as_object()?;
        let id = || string(o.get("id"));
        Some(match o.get("type")?.as_str()? {
            "started" => FromWorker::Started { id: id()?, pid: non_negative(o.get("pid"))? },
            "failed" => {
                let request = string(o.get("request"))?;
                if !["start", "attach", "kill"].contains(&request.as_str()) {
                    return None;
                }
                FromWorker::Failed { id: id()?, request, message: string(o.get("message"))? }
            }
            "output" => FromWorker::Output {
                id: id()?,
                offset: non_negative(o.get("offset"))?,
                stream: match o.get("stream")?.as_str()? {
                    "stdout" => Stream::Stdout,
                    "stderr" => Stream::Stderr,
                    _ => return None,
                },
                data: bytes(o.get("data"))?,
            },
            "stdin" => FromWorker::Stdin {
                id: id()?,
                req: non_negative(o.get("req"))?,
                result: match o.get("ok")?.as_bool()? {
                    true => Ok(()),
                    false => Err(string(o.get("message"))?),
                },
            },
            "exit" => {
                let (code, signal) = match o.get("code")? {
                    Value::Null => (None, Some(string(o.get("signal"))?)),
                    code => (Some(int(Some(code))?), None),
                };
                FromWorker::Exit(Exit {
                    id: id()?,
                    bytes: non_negative(o.get("bytes"))?,
                    code,
                    signal,
                    lines: optional_non_negative(o, "lines").ok()?,
                    output_error: optional_string(o, "outputError").ok()?,
                })
            }
            "fs" => {
                let req = non_negative(o.get("req"))?;
                let result = match o.get("ok")?.as_bool()? {
                    true => Ok(match o.get("result")? {
                        Value::Null => FsResult::None,
                        Value::Array(items) => FsResult::List(
                            items
                                .iter()
                                .map(|i| Some(DirEntry { name: string(i.get("name"))?, kind: FileType::parse(i.get("type"))? }))
                                .collect::<Option<_>>()?,
                        ),
                        result if result.get("info").is_some() => {
                            FsResult::Read(FileInfo::parse(result.get("info")?)?, bytes(result.get("bytes"))?)
                        }
                        result => FsResult::Info(FileInfo::parse(result)?),
                    }),
                    false => {
                        let error = o.get("error")?;
                        let message = string(error.get("message"))?;
                        Err(match error.get("kind")?.as_str()? {
                            "not_found" => FsError::NotFound(message),
                            "failed" => FsError::Failed(message),
                            "wrong_kind" => FsError::WrongKind(message, FileType::parse(error.get("actual"))?),
                            _ => return None,
                        })
                    }
                };
                FromWorker::Fs { req, result }
            }
            "peer" => FromWorker::Peer {
                req: non_negative(o.get("req"))?,
                result: match o.get("ok")?.as_bool()? {
                    true => Ok(()),
                    false => Err(string(o.get("message"))?),
                },
            },
            "peer-closed" => FromWorker::PeerClosed { link: string(o.get("link"))? },
            "update" => {
                let state = optional_string(o, "state").ok()?;
                if state.as_deref().is_some_and(|s| !UPDATE_STATES.contains(&s)) {
                    return None;
                }
                FromWorker::Update(UpdateReply {
                    req: optional_non_negative(o, "req").ok()?,
                    ok: o.get("ok")?.as_bool()?,
                    state,
                    running_processes: optional_non_negative(o, "runningProcesses").ok()?,
                    active_forwards: optional_non_negative(o, "activeForwards").ok()?,
                    reason: optional_string(o, "reason").ok()?,
                    message: optional_string(o, "message").ok()?,
                })
            }
            _ => return None,
        })
    }
}

/// A file call, with the semantics of the environment's `Files`.
#[derive(Debug, Clone, PartialEq)]
pub enum FileCall {
    Stat(String),
    List(String),
    Remove(String),
    Mkdir(String),
    Read(String, Option<(u64, u64)>),
    Write(String, Vec<u8>),
    Append(String, Vec<u8>),
    Move(String, String),
}

impl FileCall {
    pub fn name(&self) -> &'static str {
        match self {
            FileCall::Stat(_) => "stat",
            FileCall::List(_) => "list",
            FileCall::Remove(_) => "remove",
            FileCall::Mkdir(_) => "mkdir",
            FileCall::Read(..) => "read",
            FileCall::Write(..) => "write",
            FileCall::Append(..) => "append",
            FileCall::Move(..) => "move",
        }
    }

    /// The message, in the schema's key order.
    pub fn encode(&self, req: u64) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("fs"));
        m.insert("req".into(), json!(req));
        m.insert("call".into(), json!(self.name()));
        match self {
            FileCall::Stat(p) | FileCall::List(p) | FileCall::Remove(p) | FileCall::Mkdir(p) => {
                m.insert("path".into(), json!(p));
            }
            FileCall::Read(p, range) => {
                m.insert("path".into(), json!(p));
                if let Some((offset, length)) = range {
                    m.insert("range".into(), json!({ "offset": offset, "length": length }));
                }
            }
            FileCall::Write(p, b) | FileCall::Append(p, b) => {
                m.insert("path".into(), json!(p));
                m.insert("bytes".into(), json!(STANDARD.encode(b)));
            }
            FileCall::Move(from, to) => {
                m.insert("from".into(), json!(from));
                m.insert("to".into(), json!(to));
            }
        }
        Value::Object(m)
    }

    /// The exact length of the encoded message, without encoding the bytes.
    pub fn encoded_len(&self, req: u64) -> usize {
        match self {
            FileCall::Write(p, b) | FileCall::Append(p, b) => {
                let envelope = json!({ "type": "fs", "req": req, "call": self.name(), "path": p, "bytes": "" }).to_string().len();
                envelope + b.len().div_ceil(3) * 4
            }
            _ => self.encode(req).to_string().len(),
        }
    }
}

/// Messages the home sends, built in the schema's key order.
pub mod to_worker {
    use super::*;

    pub fn start(id: &str, argv: &[String], cwd: &str, env: &[(String, String)], stdin: bool, output_file: Option<&str>) -> Value {
        let env: Map<String, Value> = env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let mut m = Map::new();
        m.insert("type".into(), json!("start"));
        m.insert("id".into(), json!(id));
        m.insert("argv".into(), json!(argv));
        m.insert("cwd".into(), json!(cwd));
        m.insert("env".into(), Value::Object(env));
        m.insert("stdin".into(), json!(stdin));
        if let Some(file) = output_file {
            m.insert("outputFile".into(), json!(file));
        }
        Value::Object(m)
    }

    pub fn stdin(id: &str, req: u64, data: Option<&[u8]>) -> Value {
        json!({ "type": "stdin", "id": id, "req": req, "data": data.map(|d| STANDARD.encode(d)) })
    }

    pub fn attach(id: &str, from: u64) -> Value {
        json!({ "type": "attach", "id": id, "from": from })
    }

    pub fn kill(id: &str, signal: &str) -> Value {
        json!({ "type": "kill", "id": id, "signal": signal })
    }

    pub fn release(id: &str) -> Value {
        json!({ "type": "release", "id": id })
    }

    pub fn update(req: u64, version: &str, mode: &str) -> Value {
        json!({ "type": "update", "req": req, "version": version, "mode": mode })
    }

    pub fn hello_refused(worker: i64, server: i64) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("hello-refused"));
        m.insert("reason".into(), json!("protocol-mismatch"));
        m.insert("minProtocol".into(), json!(PROTOCOL));
        m.insert("maxProtocol".into(), json!(PROTOCOL));
        if worker < server {
            m.insert("recommendedVersion".into(), json!(WORKER_VERSION));
        }
        Value::Object(m)
    }
}

/// `Machine.Version`: `major.minor.patch` in ASCII digits with no leading zeros.
pub fn is_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (*p == "0" || !p.starts_with('0')))
}

fn parse_version(version: &str) -> Option<[f64; 3]> {
    if !is_version(version) {
        return None;
    }
    let parts: Vec<f64> = version.split('.').map(|p| p.parse::<f64>().unwrap_or(f64::INFINITY)).collect();
    parts.iter().all(|p| *p <= MAX_SAFE_INTEGER).then(|| [parts[0], parts[1], parts[2]])
}

/// Whether `version` is `minimum` or newer.
pub fn at_least(version: &str, minimum: &str) -> bool {
    let (Some(left), Some(right)) = (parse_version(version), parse_version(minimum)) else { return false };
    if left[0] != right[0] {
        return left[0] > right[0];
    }
    if left[1] != right[1] {
        return left[1] > right[1];
    }
    left[2] >= right[2]
}

/// `Machines.Name`: two to 63 characters of lowercase letters, digits and hyphens, starting with a letter, never
/// `local`.
pub fn is_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (2..=63).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && name != "local"
}
