//! Environments while `machines` is on (2.4.5 `environment/`, `environments.ts`): this server (`local`) and the
//! paired machines a path can name. With the flag off no tool sees any of this, and every path is this server's.

use std::sync::Arc;

use oc_machine::driver::FileError as MachineFileError;
use oc_machine::wire::FileType;
use oc_machine::{Machine, Machines};
use serde_json::{Value, json};

pub use oc_machine::path::Rules;

/// The server's own environment (`Environment.localID`).
pub const LOCAL: &str = "local";

/// Where a file or a directory is: an absolute path in an environment (`Environment.Place`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub absolute: String,
    pub environment: String,
}

impl Place {
    pub fn local(absolute: impl Into<String>) -> Self {
        Place { absolute: absolute.into(), environment: LOCAL.into() }
    }

    pub fn is_local(&self) -> bool {
        self.environment == LOCAL
    }

    /// `{absolute, environment: {id}}`.
    pub fn to_json(&self) -> Value {
        json!({ "absolute": self.absolute, "environment": { "id": self.environment } })
    }

    /// `Schema.decodeUnknownOption(Environment.Place)`.
    pub fn from_json(value: &Value) -> Option<Place> {
        let absolute = value.get("absolute")?.as_str()?;
        let environment = value.get("environment")?.get("id")?.as_str()?;
        Some(Place { absolute: absolute.into(), environment: environment.into() })
    }
}

/// A paired machine a target or a working directory is on: its driver, read on each use, so a handle taken before the
/// worker first connected follows the machine it turns out to be.
#[derive(Clone)]
pub struct MachineEnv {
    pub id: String,
    pub driver: Arc<Machine>,
}

impl MachineEnv {
    /// The path rules of its newest hello: POSIX before any.
    pub fn rules(&self) -> Rules {
        Rules { windows: self.driver.rules().windows }
    }

    /// The shell every command there runs under: the worker's, or `sh`.
    pub fn shell(&self) -> String {
        self.driver.rules().shell
    }

    /// `home`: the worker's home while connected.
    pub fn home(&self) -> Result<String, String> {
        self.driver.home().map_err(|e| e.to_string())
    }

    /// `typeFollowing`: the type of a path, a final symlink followed; `Ok(None)` when it does not exist.
    pub async fn type_following(&self, path: &str) -> Result<Option<FileType>, MachineFileError> {
        let info = match self.driver.stat(path).await {
            Ok(info) => info,
            Err(MachineFileError::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        if info.kind != FileType::Symlink {
            return Ok(Some(info.kind));
        }
        match self.driver.read(path, Some((0, 0))).await {
            Ok((info, _)) => Ok(Some(info.kind)),
            Err(MachineFileError::WrongKind { actual, .. }) => Ok(Some(actual)),
            Err(MachineFileError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Reads a whole file through ranges of at most 4 MiB (`paginate`), so no reply exceeds a message.
    pub async fn read_all(&self, path: &str) -> Result<Vec<u8>, MachineFileError> {
        const CHUNK: u64 = 4 * 1024 * 1024;
        let mut bytes = Vec::new();
        loop {
            let (_, chunk) = self.driver.read(path, Some((bytes.len() as u64, CHUNK))).await?;
            let short = (chunk.len() as u64) < CHUNK;
            bytes.extend_from_slice(&chunk);
            if short {
                return Ok(bytes);
            }
        }
    }

    /// Writes a whole file, in pieces that fit a message: the first written, the rest appended.
    pub async fn write_all(&self, path: &str, bytes: &[u8]) -> Result<(), MachineFileError> {
        const CHUNK: usize = 4 * 1024 * 1024;
        let mut pieces = bytes.chunks(CHUNK);
        self.driver.write(path, pieces.next().unwrap_or_default().to_vec()).await?;
        for piece in pieces {
            self.driver.append(path, piece.to_vec()).await?;
        }
        Ok(())
    }
}

impl PartialEq for MachineEnv {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for MachineEnv {}

impl std::fmt::Debug for MachineEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineEnv").field("id", &self.id).finish()
    }
}

/// What the tools of a session reach other environments through, while `machines` is on and the session is on this
/// server's own Location: the paired machines, and the session's working directory from the step's start.
#[derive(Clone)]
pub struct Environments {
    pub machines: Arc<Machines>,
    /// `Environment.CurrentWorkingDirectory`: the session's cwd, when it set one.
    pub cwd: Option<Place>,
}

/// Why an environment could not be reached: the message is what the model sees (`machineMessage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub message: String,
    /// A machine's own failure (offline, unknown, not absolute), which says why however the tool wrapped it. Any other
    /// failure keeps the tool's curated message.
    pub machine: bool,
}

impl Failed {
    pub fn machine(message: impl Into<String>) -> Self {
        Failed { message: message.into(), machine: true }
    }

    /// From a machine file call: a machine-level cause says why; a refusal of the path itself does not.
    pub fn file(error: &MachineFileError) -> Self {
        match error {
            MachineFileError::Failed { cause: Some(cause), .. } => Failed::machine(cause.to_string()),
            other => Failed { message: other.to_string(), machine: false },
        }
    }

    /// The tool failure `leaf` with this as its cause.
    pub fn into_tool_error(self, leaf: impl Into<String>) -> crate::tool::ToolError {
        machine_error(leaf, self)
    }
}

/// A tool failure `leaf` whose cause is `failed`: a machine's failure says why after the leaf (see [`with_reason`]),
/// any other cause leaves the leaf's message.
pub fn machine_error(leaf: impl Into<String>, failed: Failed) -> crate::tool::ToolError {
    use crate::tool::{ErrorCause, ToolError};
    if failed.machine {
        let message = with_reason(leaf, &failed.message);
        ToolError::with_cause(message, ErrorCause::Tool(Box::new(ToolError::new(failed.message))))
    } else {
        ToolError::with_cause(leaf, ErrorCause::Error(String::new()))
    }
}

/// The message of a tool that failed on a machine: the tool's own, then why (`Unable to read gpu:x: gpu is offline,
/// command not sent`). A deliberate difference: 2.6.4's session keeps only the tool's message (#69535), which leaves
/// a failure on a machine without its reason.
pub fn with_reason(leaf: impl Into<String>, reason: &str) -> String {
    let leaf = leaf.into();
    match (leaf.is_empty(), reason.is_empty()) {
        (_, true) => leaf,
        (true, false) => reason.to_string(),
        (false, false) => format!("{leaf}: {reason}"),
    }
}

impl Environments {
    /// `Environments.has`: local, or a registered machine (no workspace provider is registered here).
    pub fn has(&self, id: &str) -> bool {
        id == LOCAL || (!oc_machine::path::is_workspace_id(id) && self.machines.get(id).is_some())
    }

    /// `Environments.lookup` for another environment than this server's: a machine, or why there is none.
    pub fn lookup(&self, id: &str) -> Result<MachineEnv, Failed> {
        if oc_machine::path::is_workspace_id(id) {
            return Err(Failed::machine(format!("No workspace named {}.", crate::util::js::quote(id))));
        }
        match self.machines.get(id) {
            Some(driver) => Ok(MachineEnv { id: id.into(), driver }),
            None => Err(Failed::machine(oc_machine::machines::Error::NotFound(id.into()).to_string())),
        }
    }

    /// `availability(id)` as `reachable`: a machine whose worker is offline fails with why.
    pub fn reachable(&self, id: &str) -> Result<(), Failed> {
        if oc_machine::path::is_workspace_id(id) {
            return Err(Failed::machine(format!("No workspace named {}.", crate::util::js::quote(id))));
        }
        self.machines.ready(id).map(drop).map_err(|e| Failed::machine(e.to_string()))
    }

    /// The path rules of an environment: the host's for this server, the machine's newest hello otherwise.
    pub fn rules_of(&self, id: &str) -> Rules {
        if id == LOCAL {
            return Rules { windows: cfg!(windows) };
        }
        match self.machines.get(id) {
            Some(driver) => Rules { windows: driver.rules().windows },
            None => Rules { windows: false },
        }
    }

    /// The machine of the session's working directory, when it is on one.
    pub fn cwd_machine(&self) -> Option<MachineEnv> {
        let cwd = self.cwd.as_ref().filter(|cwd| !cwd.is_local())?;
        self.lookup(&cwd.environment).ok()
    }
}

/// `SessionCwd.format`: a path in a cwd's environment as the model writes it: plain here, `machine:/path` elsewhere.
pub fn format_in(environment: &str, path: &str) -> String {
    if environment == LOCAL { path.to_string() } else { oc_machine::path::format(environment, path) }
}
