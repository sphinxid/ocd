//! The `cd` tool (`tool/plugin/cd.ts`) and the `machine` tools (`tool/plugin/machine.ts`), both behind the `machines`
//! flag (2.4.5).
//!
//! `cd` keeps the session's working directory, which may be on a paired machine; it takes effect from the next step.
//! `machine.list` lists the machines, and `machine.copy` and `machine.move` stream one file between a machine and this
//! server through the server. A transfer between two machines connects them to each other directly upstream, and port
//! forwards (`machine.forward`, `machine.unforward`) do too: those peer links are not part of ocd, so neither tool is
//! registered and a transfer between two machines is refused.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::environment::{Place, format_in};
use crate::file_access::{self, Kind, Target};
use crate::tool::{DefinitionContext, ErrorCause, Namespace, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode, meta};

pub const CD_PLUGIN_ID: &str = "opencode.tool.cd";
pub const MACHINE_PLUGIN_ID: &str = "opencode.tool.machine";
pub const NAMESPACE: &str = "machine";

const CD_DESCRIPTION: &str = "Change this session's working directory. Plain paths resolve in the current working directory's environment; use `local:/path` (or `null` to reset to the session default) to return to the server host, `gpu:/work/app` for a paired computer, or `wrk_…:/workspace` for a sandbox. Takes effect from the next step (other tool calls in the same step keep the current working directory). Loads the new directory's AGENTS.md automatically; project .opencode/ plugins stay with the session's Location.";

const NAMESPACE_DESCRIPTION: &str = "The other computers this server can work on. See which machines exist and which are connected, to pick one or to run the same thing on several. Use a machine by naming it in a path, such as `gpu:~/project`, for the file tools or as the shell tool's workdir. Copy or move a file between two machines, or between a machine and this server (an unprefixed path, or `local:...`), or map a port on one to a port on another. Two machines connect to each other directly for a transfer; a transfer with this server streams through the server.";

const LIST_DESCRIPTION: &str = "List the machines: each one's name (`id`) and `status`: `online` with its system, chip and worker version (`os`, `arch`, `version`), `offline`, `unpaired` while it is still waiting to join, or `incompatible` with the `reason` its worker was refused.";

const COPY_DESCRIPTION: &str = "Copy one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. Only single files, not directories.";

const MOVE_DESCRIPTION: &str = "Move one file between two machines, or between a machine and this server. A path names a machine (`gpu:~/data.bin`) or this server (`/tmp/data.bin`, `local:~/data.bin`); two machines transfer directly, while a transfer with this server streams through the server. The source is removed once the copy is written. Only single files, not directories.";

/// What a transfer streams per read and write: 4 MiB, so no message exceeds the link's limit.
const COPY_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// What a transfer from a machine has in flight at once: 3 MiB, so three reads of at most 1 MiB each (2.5.1).
const READ_AHEAD_BYTES: u64 = 3 * 1024 * 1024;

/// `editor.namespace({ name: "machine", description })`.
pub fn namespace() -> Namespace {
    Namespace { name: NAMESPACE.into(), description: NAMESPACE_DESCRIPTION.into() }
}

/// The `cd` tool.
pub struct CdTool;

#[derive(Deserialize)]
struct CdInput {
    path: Option<String>,
}

#[async_trait]
impl Tool for CdTool {
    fn name(&self) -> &str {
        "cd"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { codemode: true, ..ToolOptions::default() }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("cd", CD_DESCRIPTION, include_str!("../../schemas/cd.json"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: CdInput = decode(input)?;
        let leaf = format!("Unable to change working directory to {}", input.path.as_deref().unwrap_or("default"));
        let failed = |message: String| ToolError::with_cause(leaf.clone(), ErrorCause::Error(message));
        let Some(path) = input.path.as_deref() else {
            ctx.host.set_cwd(&ctx.session_id, None).await.map_err(failed)?;
            return Ok(ToolResult::text("Reset working directory to the session default from the next step.")
                .with_output(json!({ "cwd": null, "environment": null })));
        };
        let trimmed = crate::util::js::trim(path);
        if trimmed.is_empty() {
            return Err(ToolError::new("Working directory path must not be empty."));
        }
        let target = file_access::resolve_at(&ctx, trimmed, Some(Kind::Directory), None).await.map_err(|f| f.into_tool_error(leaf.clone()))?;
        // Authorize leaving the current boundary before probing the target, so a denied call cannot probe external
        // paths. Only this server's own project worktrees are exempt.
        if target.external_directory.is_some() {
            let worktrees = if target.machine.is_none() { ctx.host.worktree_list(&ctx.project_id).await.unwrap_or(json!([])) } else { json!([]) };
            let inside = worktrees.as_array().into_iter().flatten().any(|worktree| {
                worktree.get("directory").and_then(Value::as_str).is_some_and(|dir| crate::util::contains(std::path::Path::new(dir), &target.absolute))
            });
            if !inside {
                file_access::authorize_external(&ctx, &[&target], Some(meta(vec![("cd", json!(true))])))
                    .await
                    .map_err(super::perm(leaf.clone()))?;
            }
        }
        match directory_kind(&target).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => return Err(ToolError::new(format!("Working directory is not a directory: {trimmed}"))),
            Ok(None) => return Err(ToolError::new(format!("Working directory does not exist: {trimmed}"))),
            Err(failure) => return Err(failure.into_tool_error(leaf.clone())),
        }
        let environment = target.environment().to_string();
        let absolute = target.path();
        ctx.host.set_cwd(&ctx.session_id, Some(Place { absolute: absolute.clone(), environment: environment.clone() })).await.map_err(failed)?;
        let formatted = format_in(&environment, &absolute);
        Ok(ToolResult::text(format!(
            "Working directory set to {formatted} from the next step. Other tool calls in this step still use the previous working directory."
        ))
        .with_output(json!({ "cwd": formatted, "environment": environment })))
    }
}

/// `typeFollowing` in the target's environment: whether it is a directory, `None` when nothing is there.
async fn directory_kind(target: &Target) -> Result<Option<bool>, crate::environment::Failed> {
    match &target.machine {
        None => match std::fs::metadata(&target.absolute) {
            Ok(meta) => Ok(Some(meta.is_dir())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(crate::environment::Failed { message: error.to_string(), machine: false }),
        },
        Some(machine) => match machine.type_following(&target.path()).await {
            Ok(kind) => Ok(kind.map(|kind| kind == oc_machine::wire::FileType::Directory)),
            Err(error) => Err(crate::environment::Failed::file(&error)),
        },
    }
}

/// `machine.list`.
pub struct MachineListTool {
    machines: Arc<oc_machine::Machines>,
}

#[async_trait]
impl Tool for MachineListTool {
    fn name(&self) -> &str {
        "list"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { idempotent: true, ..ToolOptions::codemode(NAMESPACE) }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("machine_list", LIST_DESCRIPTION, include_str!("../../schemas/machine_list.json"))
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let _: Value = decode(input)?;
        Ok(ToolResult { output: Some(json!({ "machines": self.machines.list() })), content: Vec::new(), metadata: None })
    }
}

/// `machine.copy` and `machine.move`: one file between a machine and this server, streamed through the server.
pub struct MachineTransferTool {
    remove: bool,
}

#[derive(Deserialize)]
struct FileInput {
    from: String,
    to: String,
}

#[async_trait]
impl Tool for MachineTransferTool {
    fn name(&self) -> &str {
        if self.remove { "move" } else { "copy" }
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::codemode(NAMESPACE)
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let (name, description) = if self.remove { ("machine_move", MOVE_DESCRIPTION) } else { ("machine_copy", COPY_DESCRIPTION) };
        super::definition(name, description, include_str!("../../schemas/machine_transfer.json"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: FileInput = decode(input)?;
        let leaf = format!("Unable to {} {} to {}", if self.remove { "move" } else { "copy" }, input.from, input.to);
        let source = file_access::resolve_at(&ctx, &input.from, Some(Kind::File), None).await.map_err(|f| f.into_tool_error(leaf.clone()))?;
        let target = file_access::resolve_at(&ctx, &input.to, Some(Kind::File), None).await.map_err(|f| f.into_tool_error(leaf.clone()))?;
        if source.machine.is_none() && target.machine.is_none() {
            return Err(ToolError::new("At least one path must be on a machine, such as `gpu:~/file`."));
        }
        if source.environment() == target.environment() {
            return Err(ToolError::new(
                "Source and destination must be on different machines (or one on this server); use the shell tool to copy or move files within one machine.",
            ));
        }
        // Two machines transfer directly upstream, over a link between them, which ocd does not have.
        if source.machine.is_some() && target.machine.is_some() {
            return Err(ToolError::new(
                "Copying between two machines needs a direct link between them, which this server does not support. Copy the file to this server first, then from this server to the other machine.",
            ));
        }
        file_access::authorize_external(&ctx, &[&source, &target], None).await.map_err(super::perm(leaf.clone()))?;
        let perm = super::perm(leaf.clone());
        super::assert(&ctx, "read", vec![source.resource.clone()], Some(vec![file_access::always(&source)]), None).await.map_err(perm)?;
        super::assert(&ctx, "edit", vec![target.resource.clone()], Some(vec![file_access::always(&target)]), None)
            .await
            .map_err(super::perm(leaf.clone()))?;
        if self.remove {
            super::assert(&ctx, "edit", vec![source.resource.clone()], Some(vec![file_access::always(&source)]), None)
                .await
                .map_err(super::perm(leaf.clone()))?;
        }
        relay_copy(&source, &target, self.remove).await.map_err(|failure| match failure {
            Relay::Tool(error) => *error,
            Relay::Failed(failed) => failed.into_tool_error(leaf.clone()),
        })?;
        Ok(ToolResult::text(format!("{} {} to {}.", if self.remove { "Moved" } else { "Copied" }, source.resource, target.resource))
            .with_output(json!({ "from": source.resource, "to": target.resource })))
    }
}

enum Relay {
    /// A failure the model reads as it is.
    Tool(Box<ToolError>),
    /// A file call that failed: a machine's failure says why.
    Failed(crate::environment::Failed),
}

/// One side of a transfer: this server's files, or a machine's.
enum Side<'a> {
    Local(&'a Target),
    Machine(&'a crate::environment::MachineEnv, String),
}

impl<'a> Side<'a> {
    fn of(target: &'a Target) -> Self {
        match &target.machine {
            Some(machine) => Side::Machine(machine, target.path()),
            None => Side::Local(target),
        }
    }

    fn rules(&self) -> crate::environment::Rules {
        match self {
            Side::Local(_) => crate::environment::Rules { windows: cfg!(windows) },
            Side::Machine(machine, _) => machine.rules(),
        }
    }

    /// `typeFollowing(path)`: `None` when nothing is there.
    async fn kind(&self, path: &str) -> Result<Option<oc_machine::wire::FileType>, Relay> {
        use oc_machine::wire::FileType;
        match self {
            Side::Local(_) => match std::fs::metadata(path) {
                Ok(meta) if meta.is_dir() => Ok(Some(FileType::Directory)),
                Ok(meta) if meta.is_file() => Ok(Some(FileType::File)),
                Ok(_) => Ok(Some(FileType::Other)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(Relay::Failed(crate::environment::Failed { message: error.to_string(), machine: false })),
            },
            Side::Machine(machine, _) => machine.type_following(path).await.map_err(|e| Relay::Failed(crate::environment::Failed::file(&e))),
        }
    }

    async fn read(&self, path: &str, offset: u64, length: u64) -> Result<Vec<u8>, Relay> {
        match self {
            Side::Local(_) => {
                use std::io::{Read, Seek, SeekFrom};
                let io = |e: std::io::Error| Relay::Failed(crate::environment::Failed { message: e.to_string(), machine: false });
                let mut file = std::fs::File::open(path).map_err(io)?;
                file.seek(SeekFrom::Start(offset)).map_err(io)?;
                let mut buffer = Vec::new();
                file.take(length).read_to_end(&mut buffer).map_err(io)?;
                Ok(buffer)
            }
            Side::Machine(machine, _) => {
                machine.driver.read(path, Some((offset, length))).await.map(|(_, bytes)| bytes).map_err(|e| Relay::Failed(crate::environment::Failed::file(&e)))
            }
        }
    }

    /// The file's bytes in order, none empty. A machine's are read ahead (2.5.1, #69227): up to three reads in flight,
    /// at most 3 MiB in all, each capped at the transfer's chunk size when it is made; this server's are read one
    /// chunk at a time.
    fn chunks(&self) -> futures::stream::BoxStream<'_, Result<Vec<u8>, Relay>> {
        use futures::StreamExt;
        match self {
            Side::Machine(machine, path) => {
                let (driver, path) = (machine.driver.clone(), path.clone());
                oc_machine::files::read_ahead_capped(0, u64::MAX, Some(READ_AHEAD_BYTES), || COPY_CHUNK_BYTES, move |offset, length| {
                    let (driver, path) = (driver.clone(), path.clone());
                    async move {
                        driver.read(&path, Some((offset, length))).await.map(|(_, bytes)| bytes).map_err(|e| Relay::Failed(crate::environment::Failed::file(&e)))
                    }
                })
            }
            Side::Local(_) => {
                let path = self.path();
                futures::stream::unfold(Some(0u64), move |offset| {
                    let path = path.clone();
                    async move {
                        let offset = offset?;
                        match self.read(&path, offset, COPY_CHUNK_BYTES).await {
                            Err(error) => Some((Err(error), None)),
                            Ok(bytes) => {
                                let next = ((bytes.len() as u64) == COPY_CHUNK_BYTES).then_some(offset + COPY_CHUNK_BYTES);
                                Some((Ok(bytes), next))
                            }
                        }
                    }
                })
                .filter(|chunk| futures::future::ready(!matches!(chunk, Ok(bytes) if bytes.is_empty())))
                .boxed()
            }
        }
    }

    async fn write(&self, path: &str, bytes: Vec<u8>, append: bool) -> Result<(), Relay> {
        match self {
            Side::Local(_) => {
                use std::io::Write;
                let io = |e: std::io::Error| Relay::Failed(crate::environment::Failed { message: e.to_string(), machine: false });
                let mut file = std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(path).map_err(io)?;
                file.write_all(&bytes).map_err(io)
            }
            Side::Machine(machine, _) => {
                let done = if append { machine.driver.append(path, bytes).await } else { machine.driver.write(path, bytes).await };
                done.map_err(|e| Relay::Failed(crate::environment::Failed::file(&e)))
            }
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), Relay> {
        match self {
            Side::Local(_) => {
                std::fs::rename(from, to).map_err(|e| Relay::Failed(crate::environment::Failed { message: e.to_string(), machine: false }))
            }
            Side::Machine(machine, _) => machine.driver.rename(from, to).await.map_err(|e| Relay::Failed(crate::environment::Failed::file(&e))),
        }
    }

    async fn remove(&self, path: &str) -> Result<(), Relay> {
        match self {
            Side::Local(_) => std::fs::remove_file(path).map_err(|e| Relay::Failed(crate::environment::Failed { message: e.to_string(), machine: false })),
            Side::Machine(machine, _) => machine.driver.remove(path).await.map_err(|e| Relay::Failed(crate::environment::Failed::file(&e))),
        }
    }

    fn path(&self) -> String {
        match self {
            Side::Local(target) => target.path(),
            Side::Machine(_, path) => path.clone(),
        }
    }
}

/// `relayCopy`: streams a file through this server in chunks into a sibling temporary file, moved into place only once
/// every byte arrived, so a failure never corrupts an existing destination or leaves partial output.
async fn relay_copy(source: &Target, target: &Target, remove: bool) -> Result<(), Relay> {
    use oc_machine::wire::FileType;
    let from = Side::of(source);
    let to = Side::of(target);
    let source_kind = from.kind(&from.path()).await?;
    match source_kind {
        Some(FileType::File) => {}
        Some(kind) => return Err(Relay::Tool(Box::new(ToolError::new(format!("Source {} is a {}, not a file.", source.resource, kind.as_str()))))),
        None => return Err(Relay::Failed(crate::environment::Failed { message: format!("not found: {}", from.path()), machine: false })),
    }
    let rules = to.rules();
    let destination = to.path();
    let directory = rules.dirname(&destination);
    if to.kind(&directory).await? != Some(FileType::Directory) {
        return Err(Relay::Tool(Box::new(ToolError::new(format!("Destination directory for {} does not exist.", target.resource)))));
    }
    if to.kind(&destination).await? == Some(FileType::Directory) {
        return Err(Relay::Tool(Box::new(ToolError::new(format!("Destination {} is a directory, not a file.", target.resource)))));
    }
    let temporary = rules.join(&directory, &format!(".opencode-copy-{}.tmp", uuid::Uuid::new_v4()));
    let mut created = false;
    let copied: Result<(), Relay> = async {
        use futures::StreamExt;
        let mut chunks = from.chunks();
        while let Some(bytes) = chunks.next().await {
            to.write(&temporary, bytes?, created).await?;
            created = true;
        }
        if !created {
            to.write(&temporary, Vec::new(), false).await?;
            created = true;
        }
        to.rename(&temporary, &destination).await
    }
    .await;
    if let Err(error) = copied {
        if created {
            let _ = to.remove(&temporary).await;
        }
        return Err(error);
    }
    if remove {
        from.remove(&from.path()).await?;
    }
    Ok(())
}

/// The machine tools, in upstream's order (`list`, `copy`, `move`).
pub fn machine_tools(machines: Arc<oc_machine::Machines>) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(MachineListTool { machines }), Arc::new(MachineTransferTool { remove: false }), Arc::new(MachineTransferTool { remove: true })]
}

/// Whether a tool is one of the machine tools (`opencode.tool.machine`).
pub fn is_machine_tool(tool: &dyn Tool) -> bool {
    tool.options().namespace.as_deref() == Some(NAMESPACE)
}
