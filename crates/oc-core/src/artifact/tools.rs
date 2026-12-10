//! The `opencode.tool.artifact` built-in plugin (`core/src/tool/plugin/artifact.ts`): `artifact_create`,
//! `artifact_read`, `artifact_update` and `artifact_delete` in the `opencode` namespace, registered only
//! where `experimental.artifacts` is on. `artifact_create`'s description names the providers.
//!
//! 2.4.6 (#66227): the tools publish either `files` or a `directory` (a build's output: read through file access,
//! every file's own read rules checked first, symlinks and special files refused, dotfiles and `node_modules`
//! skipped, 25 MiB a file and 100 MiB in all; with an `artifact.json`, only what it declares), `artifact_create`
//! takes a `visibility`, and publishing past this server asks `artifact_publish` on `<destination>:<visibility>`,
//! which a blanket allow doesn't grant.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use oc_tools::environment::{MachineEnv, Place};
use oc_tools::file_access::{self, Kind, Target as FileTarget};
use oc_tools::host::PermissionError;
use oc_tools::registry::Registry;
use oc_tools::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};

use super::{CreateInput, Error, Files, PublishOptions, Service, Target, UpdateInput};
use crate::app::App;
use crate::location::Location;

pub const PLUGIN_ID: &str = "opencode.tool.artifact";

const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

const READ_DESCRIPTION: &str = "Read an artifact's metadata and file contents so you can inspect or update it. Binary files and text past 64 KiB a file or 256 KiB in all are listed in omitted with their byte size instead.";
const UPDATE_DESCRIPTION: &str = "Replace an existing artifact's files at the same ID and URL. Files a read listed in omitted are kept unless you send that path, and can be overwritten but not deleted; text files you were shown and leave out are removed. A directory is the whole artifact, so a file it no longer has is removed.";

/// The tools' JSON Schemas as upstream's `definition` emits them (`scripts/artifact-schemas.ts`).
static SCHEMAS: LazyLock<Vec<(String, Value, Value)>> = LazyLock::new(|| {
    let list: Vec<Value> = serde_json::from_str(include_str!("../../../../assets/artifact/tools.json")).expect("artifact tool schemas");
    list.into_iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap_or_default().to_string(),
                v.get("inputSchema").cloned().unwrap_or(Value::Null),
                v.get("outputSchema").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind4 {
    Create,
    Read,
    Update,
    Delete,
}

impl Kind4 {
    fn name(self) -> &'static str {
        match self {
            Kind4::Create => "artifact_create",
            Kind4::Read => "artifact_read",
            Kind4::Update => "artifact_update",
            Kind4::Delete => "artifact_delete",
        }
    }
}

pub struct ArtifactTool {
    kind: Kind4,
    app: Arc<App>,
    location: Arc<Location>,
    /// `artifact_create`'s description (`renderCreateDescription`), fixed when the registry was built.
    description: String,
}

/// Whether `name` (un-namespaced) is one of this plugin's tools.
pub fn is_artifact_tool(name: &str) -> bool {
    matches!(name, "artifact_create" | "artifact_read" | "artifact_update" | "artifact_delete")
}

/// The four tools of a location where artifacts are on.
pub async fn tools(app: &Arc<App>, location: &Arc<Location>) -> Vec<Arc<dyn Tool>> {
    if !super::enabled(location) {
        return vec![];
    }
    let providers = super::providers(&app.plugins, &location.key).await;
    let description = super::create_description(&providers);
    [Kind4::Create, Kind4::Read, Kind4::Update, Kind4::Delete]
        .into_iter()
        .map(|kind| {
            Arc::new(ArtifactTool { kind, app: app.clone(), location: location.clone(), description: description.clone() })
                as Arc<dyn Tool>
        })
        .collect()
}

/// Inserts the tools where the plugin registers them: after the tools of the built-in plugins before
/// it (`opencode.tool.read`), before those after it.
pub fn insert(registry: &mut Registry, tools: Vec<Arc<dyn Tool>>) {
    crate::plugins::insert_tools(registry, PLUGIN_ID, tools);
}

/// `new ToolFailure({ message, error })`: a failure of the artifact service, which the session sees as its cause.
fn tool_failure(message: impl Into<String>) -> ToolError {
    let message = message.into();
    ToolError::with_cause(message.clone(), ErrorCause::Error(message))
}

/// `new ToolFailure({ message })`: the tool's own refusal (`tool.execution`). Every tool's failure passes through
/// `Effect.mapError(failure)`, so the refusal arrives as the cause of another `ToolFailure` with its message, and the
/// session sees the refusal (a repair note on the outer failure stays out of sight, as upstream's does).
fn refusal(message: impl Into<String>) -> ToolError {
    let message = message.into();
    ToolError::new(message.clone()).wrap(message)
}

/// A permission's refusal, as the tool runtime finds it through the failure that wraps it.
fn permission_failure(error: PermissionError) -> ToolError {
    let leaf = match &error {
        PermissionError::Blocked { message } | PermissionError::Other { message } => message.clone(),
        PermissionError::Corrected { feedback } => feedback.clone(),
        _ => String::new(),
    };
    error.into_tool_error(leaf)
}

fn failure(error: Error) -> ToolError {
    match error {
        Error::Defect(message) => ToolError::new(message),
        Error::Permission(error) => permission_failure(error),
        error => tool_failure(error.message()),
    }
}

fn opt_string(input: &Value, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(str::to_string)
}

/// `publish(context, title)`: publishing past this server needs an explicit allow; a blanket
/// `"permission": "allow"` doesn't grant it.
fn publish(ctx: &ToolContext, title: String, complete: bool) -> PublishOptions {
    let ctx = ctx.clone();
    let authorize: super::Authorize = Arc::new(move |target: Target| {
        let ctx = ctx.clone();
        let title = title.clone();
        Box::pin(async move {
            let resource = format!("{}:{}", target.destination, target.visibility);
            let mut metadata = oc_schema::Metadata::new();
            metadata.insert("title".into(), json!(title));
            metadata.insert("provider".into(), json!(target.provider));
            metadata.insert("destination".into(), json!(target.destination));
            metadata.insert("visibility".into(), json!(target.visibility));
            let request = ctx.permission("artifact_publish", vec![resource.clone()], Some(vec![resource]), Some(metadata));
            ctx.host.ask_permission(request).await
        })
    });
    PublishOptions { authorize: Some(authorize), complete }
}

/// The files to publish: the given ones, or a folder's, which are the whole artifact.
async fn source(input: &Value, ctx: &ToolContext) -> Result<(Files, bool), ToolError> {
    let files = input.get("files").filter(|f| !f.is_null());
    let directory = opt_string(input, "directory");
    match (files, directory) {
        (Some(files), None) => Ok((super::text_files(super::string_entries(files)), false)),
        (None, Some(directory)) => {
            let files = read_folder(&directory, ctx).await.map_err(|error| match error {
                // The file system's error says nothing more, so the session sees this message.
                FolderError::Unreadable => refusal(format!("Unable to read {directory}")),
                FolderError::Tool(error) => error,
            })?;
            Ok((files, true))
        }
        _ => Err(refusal("Pass either files or directory")),
    }
}

enum FolderError {
    /// An environment error (missing, wrong kind, failed): `Unable to read <directory>`.
    Unreadable,
    Tool(ToolError),
}

impl From<ToolError> for FolderError {
    fn from(error: ToolError) -> Self {
        FolderError::Tool(error)
    }
}

impl From<PermissionError> for FolderError {
    fn from(error: PermissionError) -> Self {
        FolderError::Tool(permission_failure(error))
    }
}

/// What a folder's file system answers: this server's, or a machine's.
enum FolderFiles {
    Local,
    Machine(MachineEnv),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Type {
    File,
    Directory,
    Other,
}

impl FolderFiles {
    /// `files.stat`: the type and size, a final symlink not followed; `None` when missing.
    async fn stat(&self, path: &str) -> Result<Option<(Type, u64)>, FolderError> {
        match self {
            FolderFiles::Local => match std::fs::symlink_metadata(path) {
                Ok(meta) => {
                    let kind = if meta.is_file() {
                        Type::File
                    } else if meta.is_dir() {
                        Type::Directory
                    } else {
                        Type::Other
                    };
                    Ok(Some((kind, meta.len())))
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
                Err(_) => Err(FolderError::Unreadable),
            },
            FolderFiles::Machine(machine) => match machine.driver.stat(path).await {
                Ok(info) => {
                    let kind = match info.kind {
                        oc_machine::wire::FileType::File => Type::File,
                        oc_machine::wire::FileType::Directory => Type::Directory,
                        _ => Type::Other,
                    };
                    Ok(Some((kind, info.size)))
                }
                Err(oc_machine::driver::FileError::NotFound { .. }) => Ok(None),
                Err(_) => Err(FolderError::Unreadable),
            },
        }
    }

    /// `files.list`: the names in a folder, in the order the file system lists them.
    async fn list(&self, path: &str) -> Result<Vec<String>, FolderError> {
        match self {
            FolderFiles::Local => {
                let entries = std::fs::read_dir(path).map_err(|_| FolderError::Unreadable)?;
                Ok(entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            }
            FolderFiles::Machine(machine) => {
                Ok(machine.driver.list(path).await.map_err(|_| FolderError::Unreadable)?.into_iter().map(|e| e.name).collect())
            }
        }
    }

    async fn read(&self, path: &str) -> Result<Vec<u8>, FolderError> {
        match self {
            FolderFiles::Local => std::fs::read(path).map_err(|_| FolderError::Unreadable),
            FolderFiles::Machine(machine) => machine.read_all(path).await.map_err(|_| FolderError::Unreadable),
        }
    }
}

/// `readFolder`: reads a folder the caller may read: with artifact.json only what it declares, and every file's own
/// read rules checked before any bytes are. Symlinks inside it are refused, so nothing outside it is published.
async fn read_folder(directory: &str, ctx: &ToolContext) -> Result<Files, FolderError> {
    let folder = file_access::authorize_read_at(ctx, directory, None).await.map_err(|e| match e {
        file_access::AccessError::Permission(error) => FolderError::from(error),
        file_access::AccessError::Failed(_) => FolderError::Unreadable,
    })?;
    let rules = folder.rules();
    let files = match &folder.machine {
        Some(machine) => FolderFiles::Machine(machine.clone()),
        None => FolderFiles::Local,
    };
    let root = match &folder.machine {
        Some(_) => folder.path(),
        None => real_folder(&folder, ctx).await?,
    };
    let refuse = |message: String| FolderError::Tool(refusal(message));
    match files.stat(&root).await? {
        None => return Err(FolderError::Unreadable),
        Some((Type::Directory, _)) => {}
        Some(_) => return Err(refuse(format!("{} is not a folder", folder.resource))),
    }
    let absolute = |relative: &str| -> String {
        let mut out = root.clone();
        for part in relative.split('/') {
            out = rules.join(&out, part);
        }
        out
    };
    let manifest = files.stat(&absolute(super::MANIFEST_FILE)).await?;
    if manifest.is_some_and(|(kind, _)| kind != Type::File) {
        return Err(refuse(format!("Can't publish {}: symlinks and special files aren't published", super::MANIFEST_FILE)));
    }
    let mut out: Files = Vec::new();
    let mut pending: Vec<String> = vec![String::new()];
    if manifest.is_some() {
        let target = resolve(ctx, &folder, super::MANIFEST_FILE).await?;
        authorize(ctx, &folder, &[target]).await?;
        let raw = files.read(&absolute(super::MANIFEST_FILE)).await?;
        let declared = super::read_manifest(&raw).map_err(failure)?;
        out.push((super::MANIFEST_FILE.to_string(), raw));
        pending = declared.assets.into_iter().chain(declared.server).chain(declared.migrations).collect();
    }
    // Every subfolder is walked as it is found.
    let mut found: Vec<(String, u64)> = Vec::new();
    let mut index = 0;
    while index < pending.len() {
        let relative = pending[index].clone();
        index += 1;
        let at = if relative.is_empty() { root.clone() } else { absolute(&relative) };
        // A declared path that doesn't exist is named by the artifact's own checks.
        let Some((kind, size)) = files.stat(&at).await? else { continue };
        match kind {
            Type::Directory => {
                for name in files.list(&at).await? {
                    if !name.starts_with('.') && name != "node_modules" {
                        pending.push(if relative.is_empty() { name } else { format!("{relative}/{name}") });
                    }
                }
            }
            Type::Other => return Err(refuse(format!("Can't publish {relative}: symlinks and special files aren't published"))),
            Type::File if size > MAX_FILE_BYTES => return Err(refuse(format!("{relative} is over the 25 MiB limit for one file"))),
            Type::File => found.push((relative, size)),
        }
    }
    if found.iter().map(|(_, size)| size).sum::<u64>() > MAX_TOTAL_BYTES {
        return Err(refuse("The folder is over the 100 MiB limit".into()));
    }
    if !found.is_empty() {
        let mut targets = Vec::with_capacity(found.len());
        for (relative, _) in &found {
            targets.push(resolve(ctx, &folder, relative).await?);
        }
        authorize(ctx, &folder, &targets).await?;
    }
    for (relative, _) in found {
        let bytes = files.read(&absolute(&relative)).await?;
        out.push((relative, bytes));
    }
    Ok(super::js_entries(out))
}

/// `access.resolve({ path: relative, base: folder, kind: "file" })`.
async fn resolve(ctx: &ToolContext, folder: &FileTarget, relative: &str) -> Result<FileTarget, FolderError> {
    if ctx.host.environments().is_none() {
        let mut absolute = folder.absolute.clone();
        for part in relative.split('/') {
            absolute.push(part);
        }
        return Ok(file_access::resolve(ctx, &absolute.to_string_lossy(), Some(Kind::File)));
    }
    let base = Place { absolute: folder.path(), environment: folder.environment().to_string() };
    file_access::resolve_at(ctx, relative, Some(Kind::File), Some(&base)).await.map_err(|_| FolderError::Unreadable)
}

/// Every file's own read rules, in one request, saved as the folder's (`FileAccess.always(folder)`).
async fn authorize(ctx: &ToolContext, folder: &FileTarget, targets: &[FileTarget]) -> Result<(), FolderError> {
    let request = ctx.permission(
        "read",
        targets.iter().map(|t| t.resource.clone()).collect(),
        Some(vec![file_access::always(folder)]),
        None,
    );
    ctx.host.ask_permission(request).await?;
    Ok(())
}

/// `realFolder`: a folder is read where it really is. When that's outside the working directory and project, as
/// through a symlinked folder or parent, reading it there needs approval too.
async fn real_folder(folder: &FileTarget, ctx: &ToolContext) -> Result<String, FolderError> {
    let real = real_path(&folder.absolute);
    if real == folder.absolute {
        return Ok(real.to_string_lossy().into_owned());
    }
    let working = match ctx.host.environments().and_then(|envs| envs.cwd.clone()) {
        Some(place) if place.is_local() => PathBuf::from(place.absolute),
        _ => ctx.directory.clone(),
    };
    let worktree = oc_tools::util::normalize(&ctx.worktree);
    let mut roots = vec![real_path(&working)];
    if worktree.parent().is_some() {
        roots.push(real_path(&worktree));
    }
    if !roots.iter().any(|root| oc_tools::util::contains(root, &real)) {
        file_access::authorize_read_at(ctx, &real.to_string_lossy(), None).await.map_err(|e| match e {
            file_access::AccessError::Permission(error) => FolderError::from(error),
            file_access::AccessError::Failed(_) => FolderError::Unreadable,
        })?;
    }
    Ok(real.to_string_lossy().into_owned())
}

/// `FSUtil.resolve`: the real path, or the path itself when it can't be had.
fn real_path(path: &Path) -> PathBuf {
    oc_util::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[async_trait]
impl Tool for ArtifactTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn options(&self) -> ToolOptions {
        // `artifact_read` is safe to repeat (2.4.5).
        ToolOptions { namespace: Some("opencode".into()), codemode: true, idempotent: self.kind == Kind4::Read, ..ToolOptions::default() }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let description = match self.kind {
            Kind4::Create => self.description.clone(),
            Kind4::Read => READ_DESCRIPTION.into(),
            Kind4::Update => UPDATE_DESCRIPTION.into(),
            Kind4::Delete => "Delete an artifact and remove its stored copy.".into(),
        };
        let (input, output) = SCHEMAS
            .iter()
            .find(|(name, _, _)| name == self.kind.name())
            .map(|(_, i, o)| (i.clone(), o.clone()))
            .unwrap_or((Value::Null, Value::Null));
        ToolDefinition::new(format!("opencode_{}", self.kind.name()), description, input).with_output(Some(output))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let service = Service::new(&self.app, &self.location);
        match self.kind {
            Kind4::Create => {
                let (files, _) = source(&input, &ctx).await?;
                let title = opt_string(&input, "title").unwrap_or_default();
                let info = service
                    .create_with(
                        CreateInput {
                            title: title.clone(),
                            files,
                            entry: opt_string(&input, "entry"),
                            provider: opt_string(&input, "provider"),
                            visibility: opt_string(&input, "visibility"),
                            session_id: Some(ctx.session_id.clone()),
                        },
                        publish(&ctx, title, false),
                    )
                    .await
                    .map_err(failure)?;
                let content = format!("Published {} ({} via {}): {}", info.title, info.id, info.provider, info.url);
                Ok(ToolResult::text(content).with_output(serde_json::to_value(&info).unwrap_or(Value::Null)))
            }
            Kind4::Read => {
                let id = opt_string(&input, "id").unwrap_or_default();
                let content = service.get(&id).await.map_err(failure)?;
                let count = content.get("files").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
                let omitted: Vec<String> = content
                    .get("omitted")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(path, bytes)| format!("{path} ({bytes} bytes)"))
                    .collect();
                let text = format!(
                    "{} ({} · {count} files){}",
                    content.pointer("/info/title").and_then(Value::as_str).unwrap_or_default(),
                    content.pointer("/info/id").and_then(Value::as_str).unwrap_or_default(),
                    if omitted.is_empty() { String::new() } else { format!("; omitted: {}", omitted.join(", ")) },
                );
                Ok(ToolResult::text(text).with_output(content))
            }
            Kind4::Update => {
                let id = opt_string(&input, "id").unwrap_or_default();
                let (files, complete) = source(&input, &ctx).await?;
                let title = opt_string(&input, "title");
                let info = service
                    .update_with(
                        &id,
                        UpdateInput { title: title.clone(), files, entry: opt_string(&input, "entry"), session_id: Some(ctx.session_id.clone()) },
                        publish(&ctx, title.unwrap_or_else(|| id.clone()), complete),
                    )
                    .await
                    .map_err(failure)?;
                let content = format!("Updated {} ({}): {}", info.title, info.id, info.url);
                Ok(ToolResult::text(content).with_output(serde_json::to_value(&info).unwrap_or(Value::Null)))
            }
            Kind4::Delete => {
                let id = opt_string(&input, "id").unwrap_or_default();
                service.remove(&id).await.map_err(failure)?;
                Ok(ToolResult::text(format!("Deleted {id}")).with_output(json!({ "id": id, "deleted": true })))
            }
        }
    }
}
