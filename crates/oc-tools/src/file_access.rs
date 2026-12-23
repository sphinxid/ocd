//! External-directory approval and target resolution (`core/src/file-access.ts`).

use std::path::{Path, PathBuf};

use oc_schema::Metadata;

use crate::environment::{Environments, Failed, LOCAL, MachineEnv, Place, Rules};
use crate::host::PermissionError;
use crate::tool::{ToolContext, ToolError};
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalDirectory {
    /// Lexical directory used as the approval boundary.
    pub directory: PathBuf,
    pub resource: String,
    pub save: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub absolute: PathBuf,
    /// Location-relative for internal paths, absolute for external paths.
    pub resource: String,
    pub external_directory: Option<ExternalDirectory>,
    /// The machine the file is on, when it is not on this server (`machines` on). `absolute` is then that machine's
    /// own path, by its own rules.
    pub machine: Option<MachineEnv>,
}

impl Target {
    /// The absolute path as text, by the rules of the machine it is on.
    pub fn path(&self) -> String {
        self.absolute.to_string_lossy().into_owned()
    }

    /// The environment it is in (`local` on this server).
    pub fn environment(&self) -> &str {
        self.machine.as_ref().map_or(LOCAL, |m| m.id.as_str())
    }

    /// Its path rules: the machine's, or this server's.
    pub fn rules(&self) -> Rules {
        self.machine.as_ref().map_or(Rules { windows: cfg!(windows) }, |m| m.rules())
    }
}

/// `FSUtil.windowsPath`.
pub fn windows_path(input: &str) -> String {
    if !cfg!(windows) {
        return input.to_string();
    }
    let re = [
        regex::Regex::new(r"^/([a-zA-Z]):(?:[\\/]|$)").unwrap(),
        regex::Regex::new(r"^/([a-zA-Z])(?:/|$)").unwrap(),
        regex::Regex::new(r"^/cygdrive/([a-zA-Z])(?:/|$)").unwrap(),
        regex::Regex::new(r"^/mnt/([a-zA-Z])(?:/|$)").unwrap(),
    ];
    let mut value = input.to_string();
    for r in &re {
        value = r.replace(&value, |c: &regex::Captures| format!("{}:/", c[1].to_uppercase())).into_owned();
    }
    value
}

/// `FileAccess.resolvePath(directory, input)`: `~` expansion + lexical resolution.
pub fn resolve_path(directory: &Path, input: &str, home: &Path) -> PathBuf {
    let normalized = windows_path(input);
    if normalized == "~" {
        return util::normalize(home);
    }
    if normalized.starts_with("~/") || (cfg!(windows) && normalized.starts_with("~\\")) {
        return util::normalize(&home.join(&normalized[2..]));
    }
    util::resolve(directory, &normalized)
}

/// `Project.root`: nearest ancestor containing `.git` or `.hg`.
pub fn project_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        for marker in [".git", ".hg"] {
            if current.join(marker).exists() {
                return Some(current);
            }
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

fn is_fs_root(path: &Path) -> bool {
    path.parent().is_none()
}

/// `EnvironmentPath.local(relative, {reservedOnly: true})` (2.4.5, #67211): with `machines` off, a project-relative
/// resource that reads as a reserved environment path (`local:/x`, `wrk_…:/x`) is kept local by a leading `./`, so a
/// rule saved now never names another environment once the flag turns on.
fn escape_reserved(relative: String) -> String {
    let Some(colon) = relative.find(':').filter(|colon| *colon > 1) else { return relative };
    let (prefix, rest) = (&relative[..colon], &relative[colon + 1..]);
    let workspace = prefix
        .strip_prefix("wrk_")
        .is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    let local = prefix == "local";
    let b = rest.as_bytes();
    let windows_rooted = cfg!(windows)
        && (rest.starts_with("\\\\") || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')));
    let rooted = rest.starts_with('/') || rest.starts_with('~') || (local && windows_rooted);
    if (local || workspace) && !rest.starts_with("//") && rooted {
        return format!("./{relative}");
    }
    relative
}

/// `FileAccess.resolve({path, kind?})`.
pub fn resolve(ctx: &ToolContext, path: &str, kind: Option<Kind>) -> Target {
    resolve_in(&ctx.directory, &ctx.worktree, &ctx.global.home, path, kind)
}

pub fn resolve_in(directory: &Path, worktree: &Path, home: &Path, path: &str, kind: Option<Kind>) -> Target {
    let absolute = resolve_path(directory, path, home);
    let worktree = util::normalize(worktree);
    let internal = util::contains(directory, &absolute) || (!is_fs_root(&worktree) && util::contains(&worktree, &absolute));
    if internal {
        let rel = util::relative(directory, &absolute);
        return Target {
            resource: escape_reserved(util::slash(if rel.is_empty() { "." } else { &rel })),
            absolute,
            external_directory: None,
            machine: None,
        };
    }
    external(absolute, kind)
}

/// An external target on this server: approved at its directory, saved at its repository.
fn external(absolute: PathBuf, kind: Option<Kind>) -> Target {
    let is_dir = match kind {
        Some(Kind::Directory) => true,
        Some(Kind::File) => false,
        None => std::fs::metadata(&absolute).map(|m| m.is_dir()).unwrap_or(false),
    };
    let boundary = if is_dir { absolute.clone() } else { util::dirname(&absolute) };
    let save_root = project_root(&boundary).unwrap_or_else(|| boundary.clone());
    Target {
        resource: util::slash(&absolute.to_string_lossy()),
        external_directory: Some(ExternalDirectory {
            resource: util::slash(&boundary.join("*").to_string_lossy()),
            save: util::slash(&save_root.join("*").to_string_lossy()),
            directory: boundary,
        }),
        absolute,
        machine: None,
    }
}

/// Why a file target could not be had: its placement failed, or a permission was refused.
#[derive(Debug, Clone, PartialEq)]
pub enum AccessError {
    Failed(Failed),
    Permission(PermissionError),
}

impl AccessError {
    pub fn into_tool_error(self, leaf: impl Into<String>) -> ToolError {
        match self {
            AccessError::Failed(failed) => failed.into_tool_error(leaf),
            AccessError::Permission(error) => error.into_tool_error(leaf),
        }
    }
}

impl From<Failed> for AccessError {
    fn from(failed: Failed) -> Self {
        AccessError::Failed(failed)
    }
}

impl From<PermissionError> for AccessError {
    fn from(error: PermissionError) -> Self {
        AccessError::Permission(error)
    }
}

/// `FileAccess.always`: what "always" saves for a file action: every file on the target's machine.
pub fn always(target: &Target) -> String {
    match &target.machine {
        Some(machine) => oc_machine::path::format(&machine.id, "*"),
        None => "*".into(),
    }
}

/// `FileAccess.parent`: the parent directory of a target, for resolving sibling paths in the same environment.
pub fn parent(target: &Target) -> Place {
    let rules = target.rules();
    Place { absolute: rules.dirname(&target.path()), environment: target.environment().into() }
}

/// Where typed text points (`place`), with what it resolved against.
struct Placed {
    place: Place,
    /// The machine, for a place on one this server knows.
    target: Option<MachineEnv>,
}

/// The working directory a session's paths resolve against: its cwd, or the Location's directory.
fn working_directory(ctx: &ToolContext, envs: &Environments) -> Place {
    envs.cwd.clone().unwrap_or_else(|| Place::local(ctx.directory.to_string_lossy()))
}

/// `FileAccess.locate`'s placement with `machines` on (the server's own Location). Only text the model typed can address
/// another environment; text derived from a target (`base`) is a plain path in that target's environment.
fn place(ctx: &ToolContext, envs: &Environments, text: &str, base: Option<&Place>, working: &Place) -> Result<Placed, Failed> {
    place_in(&ctx.directory, &ctx.global.home, ctx.workspace_id.is_none(), envs, text, base, working)
}

/// [`place`] from a Location's directory and home: `cross` when it is this server's own Location.
fn place_in(directory: &Path, home_dir: &Path, cross: bool, envs: &Environments, text: &str, base: Option<&Place>, working: &Place) -> Result<Placed, Failed> {
    let parsed = if base.is_none() && cross {
        match oc_machine::path::typed(text, |id| envs.has(id)) {
            Ok(parsed) => parsed,
            Err(oc_machine::path::Typed::NotAbsolute { machine, .. }) => {
                let windows = envs.rules_of(&machine).windows;
                return Err(Failed::machine(oc_machine::path::Typed::NotAbsolute { machine, windows }.to_string()));
            }
            Err(error) => return Err(Failed::machine(error.to_string())),
        }
    } else {
        None
    };
    let from = base.unwrap_or(working);
    let id = parsed.as_ref().map_or(from.environment.as_str(), |p| p.environment.as_str()).to_string();
    let same = id == LOCAL;
    let written = parsed.as_ref().map_or(text, |p| p.path.as_str());
    let origin = if same && parsed.is_some() { directory.to_string_lossy().into_owned() } else { from.absolute.clone() };
    if same {
        let absolute = resolve_path(std::path::Path::new(&origin), written, home_dir);
        return Ok(Placed { place: Place::local(absolute.to_string_lossy()), target: None });
    }
    // Other environments follow their own path rules (POSIX when unknown), never this host's home or path rules.
    let is_home = written == "~" || written.starts_with("~/") || written.starts_with("~\\");
    let target = if cross {
        match envs.lookup(&id) {
            Ok(machine) => Some(machine),
            Err(failed) if is_home => return Err(failed),
            Err(_) => None,
        }
    } else {
        None
    };
    // Nothing on an offline machine is resolved: its path rules wait on the worker's next hello.
    if target.is_some() {
        envs.reachable(&id)?;
    }
    let rules = target.as_ref().map_or(Rules { windows: false }, |t| t.rules());
    let windows = rules.windows;
    let home = match &target {
        Some(machine) if cross && is_home && (windows || !written.starts_with("~\\")) => Some(machine.home().map_err(Failed::machine)?),
        _ => None,
    };
    let rooted = match &home {
        Some(home) => rules.join(home, &written[1..]),
        None => written.to_string(),
    };
    // A prefixed path must be absolute by its machine's own rules; on Windows only a drive with its root or a whole
    // share is, and a bare drive (`C:sub`) is relative to that drive's own directory.
    let win_root = if windows { rules.root_len(&rooted) } else { 0 };
    let absolute = if windows { win_root > 2 } else { rules.is_absolute(&rooted) };
    if rooted.starts_with('~') || (parsed.is_some() && !absolute) || win_root == 2 {
        return Err(Failed::machine(oc_machine::path::Typed::NotAbsolute { machine: id, windows }.to_string()));
    }
    Ok(Placed { place: Place { absolute: rules.resolve(&origin, &rooted), environment: id }, target })
}

/// `FileAccess.resolve({path, kind: "directory"})` outside a session (`/api/shell`): a directory in the Location's
/// own directory's environment, or on the machine its text names, which must be reachable. The machine comes with it.
pub fn locate_directory(envs: &Environments, directory: &Path, home: &Path, text: &str) -> Result<(Place, Option<MachineEnv>), Failed> {
    let working = Place::local(directory.to_string_lossy());
    let placed = place_in(directory, home, true, envs, text, None, &working)?;
    if placed.place.is_local() {
        return Ok((placed.place, None));
    }
    let machine = match placed.target {
        Some(machine) => machine,
        None => envs.lookup(&placed.place.environment)?,
    };
    envs.reachable(&machine.id)?;
    Ok((placed.place, Some(machine)))
}

/// `FileAccess.locate`: where typed text points, from the text alone; this server's path with `machines` off.
pub fn locate(ctx: &ToolContext, text: &str, base: Option<&Place>) -> Result<Place, Failed> {
    match ctx.host.environments() {
        None => Ok(Place::local(resolve_path(&ctx.directory, text, &ctx.global.home).to_string_lossy())),
        Some(envs) => {
            let working = working_directory(ctx, &envs);
            Ok(place(ctx, &envs, text, base, &working)?.place)
        }
    }
}

/// `FileAccess.resolve({path, kind?, base?})`: with `machines` off, exactly [`resolve`]; with it on, the path may name a
/// machine (`gpu:/work/a`), or resolve against a session cwd on one.
pub async fn resolve_at(ctx: &ToolContext, path: &str, kind: Option<Kind>, base: Option<&Place>) -> Result<Target, Failed> {
    let Some(envs) = ctx.host.environments() else { return Ok(resolve(ctx, path, kind)) };
    let working = working_directory(ctx, &envs);
    let located = place(ctx, &envs, path, base, &working)?;
    if located.place.environment != LOCAL {
        let inside = located.place.environment == working.environment
            && envs.rules_of(&working.environment).contains(&working.absolute, &located.place.absolute);
        return machine_target(&envs, located, kind, inside).await;
    }
    let absolute = PathBuf::from(&located.place.absolute);
    let worktree = util::normalize(&ctx.worktree);
    let in_working = working.is_local() && util::contains(std::path::Path::new(&working.absolute), &absolute);
    if in_working || (!is_fs_root(&worktree) && util::contains(&worktree, &absolute)) {
        // The resource stays relative to the directory the path was written in; a cwd on another machine cannot name one.
        let base = if working.is_local() { PathBuf::from(&working.absolute) } else { ctx.directory.clone() };
        let rel = util::relative(&base, &absolute);
        // Local folders named like environment paths stay distinct from cross-environment resources.
        let resource = oc_machine::path::local(&util::slash(if rel.is_empty() { "." } else { &rel }), false);
        return Ok(Target { absolute, resource, external_directory: None, machine: None });
    }
    Ok(external(absolute, kind))
}

/// `machineTarget`: a machine path carries the machine's name in its resources, so its rules never settle a local
/// path's. It is external unless it is inside the session's own cwd there; its type is asked of the machine, and what
/// "always" saves is the directory's own glob.
async fn machine_target(envs: &Environments, located: Placed, kind: Option<Kind>, inside: bool) -> Result<Target, Failed> {
    let id = located.place.environment.clone();
    let machine = match located.target {
        Some(machine) => machine,
        None => envs.lookup(&id)?,
    };
    let rules = machine.rules();
    let absolute = located.place.absolute.clone();
    let resource = |value: &str| oc_machine::path::resource(&id, value, rules);
    if inside {
        return Ok(Target { absolute: PathBuf::from(&absolute), resource: resource(&absolute), external_directory: None, machine: Some(machine) });
    }
    envs.reachable(&id)?;
    let directory = match kind {
        Some(Kind::Directory) => true,
        Some(Kind::File) => false,
        None => match machine.type_following(&absolute).await {
            Ok(kind) => kind == Some(oc_machine::wire::FileType::Directory),
            Err(error) => return Err(Failed::file(&error)),
        },
    };
    let boundary = if directory { absolute.clone() } else { rules.dirname(&absolute) };
    let contents = resource(&rules.join(&boundary, "*"));
    Ok(Target {
        absolute: PathBuf::from(&absolute),
        resource: resource(&absolute),
        external_directory: Some(ExternalDirectory { directory: PathBuf::from(&boundary), resource: contents.clone(), save: contents }),
        machine: Some(machine),
    })
}

/// [`authorize_read`] with `machines` on: a machine's recovered sibling resolves against the sibling's directory, and
/// what "always" saves names the machine.
pub async fn authorize_read_at(ctx: &ToolContext, file: &str, sibling_of: Option<&Target>) -> Result<Target, AccessError> {
    if ctx.host.environments().is_none() {
        return Ok(authorize_read(ctx, file, sibling_of).await?);
    }
    let base = sibling_of.filter(|s| s.machine.is_some()).map(parent);
    let target = resolve_at(ctx, file, sibling_of.map(|_| Kind::File), base.as_ref()).await?;
    let sibling = sibling_of.is_some_and(|s| {
        s.environment() == target.environment() && target.rules().dirname(&target.path()) == s.rules().dirname(&s.path())
    });
    if !sibling {
        authorize_external(ctx, &[&target], None).await?;
    }
    ctx.host.ask_permission(ctx.permission("read", vec![target.resource.clone()], Some(vec![always(&target)]), None)).await?;
    Ok(target)
}

/// `authorizeExternal(targets, ctx, metadata?)`.
pub async fn authorize_external(ctx: &ToolContext, targets: &[&Target], metadata: Option<Metadata>) -> Result<(), PermissionError> {
    let mut external: Vec<&ExternalDirectory> = Vec::new();
    for target in targets {
        if let Some(dir) = &target.external_directory {
            if !external.iter().any(|e| e.resource == dir.resource) {
                external.push(dir);
            }
        }
    }
    if external.is_empty() {
        return Ok(());
    }
    let request = ctx.permission(
        "external_directory",
        external.iter().map(|e| e.resource.clone()).collect(),
        Some(external.iter().map(|e| e.save.clone()).collect()),
        metadata,
    );
    ctx.host.ask_permission(request).await
}

/// `authorizeRead(file, ctx, {siblingOf}?)`.
pub async fn authorize_read(ctx: &ToolContext, file: &str, sibling_of: Option<&Target>) -> Result<Target, PermissionError> {
    let target = resolve(ctx, file, sibling_of.map(|_| Kind::File));
    let sibling = sibling_of.is_some_and(|s| util::dirname(&target.absolute) == util::dirname(&s.absolute));
    if !sibling {
        authorize_external(ctx, &[&target], None).await?;
    }
    ctx.host
        .ask_permission(ctx.permission("read", vec![target.resource.clone()], Some(vec!["*".into()]), None))
        .await?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environments of a home that knows the machine `gpu`, which never connected.
    async fn offline_gpu() -> Environments {
        let identity = oc_machine::identity::Identity::fixed(&[7u8; 32]);
        let machines = oc_machine::Machines::new(oc_storage::Database::memory().unwrap(), std::sync::Arc::new(identity)).unwrap();
        machines.add("gpu").await.unwrap();
        Environments { machines, cwd: None }
    }

    fn placed(envs: &Environments, cross: bool, text: &str, base: Option<&Place>) -> Result<Place, Failed> {
        let directory = Path::new("/work/app");
        let working = Place::local("/work/app");
        place_in(directory, Path::new("/home/me"), cross, envs, text, base, &working).map(|placed| placed.place)
    }

    /// A deliberate difference from 2.6.4: a failure on a machine says why after the tool's own message, while the type
    /// (and the model message of Code Mode, which unwraps the cause) is still the cause's. Any other failure keeps the
    /// tool's message alone.
    #[test]
    fn a_machine_failure_says_why_after_the_tool_message() {
        let error = Failed::machine("gpu is offline, command not sent").into_tool_error("Unable to read gpu:/x");
        assert_eq!(error.message, "Unable to read gpu:/x: gpu is offline, command not sent");
        let session = error.to_session_error();
        assert_eq!((session.kind.as_str(), session.message.as_str()), ("tool.execution", "gpu is offline, command not sent"));
        let refused = Failed { message: "EACCES".into(), machine: false }.into_tool_error("Unable to read gpu:/x");
        assert_eq!(refused.message, "Unable to read gpu:/x");
        assert_eq!(crate::environment::with_reason("", "why"), "why");
        assert_eq!(crate::environment::with_reason("Unable to read x", ""), "Unable to read x");
    }

    /// `machine-path.test.ts`: only text the model typed, on this server's own Location, can name an environment.
    #[cfg(unix)]
    #[tokio::test]
    async fn typed_text_names_an_environment() {
        let envs = offline_gpu().await;
        assert_eq!(placed(&envs, true, "src/a.ts", None).unwrap(), Place::local("/work/app/src/a.ts"));
        assert_eq!(placed(&envs, true, "local:/etc/hosts", None).unwrap(), Place::local("/etc/hosts"));
        assert_eq!(placed(&envs, true, "local:~/notes", None).unwrap(), Place::local("/home/me/notes"));
        // A name no machine has is placed there (resolving it says there is no such machine), and a known machine's
        // path must be absolute.
        assert_eq!(placed(&envs, true, "ghost:/x", None).unwrap(), Place { absolute: "/x".into(), environment: "ghost".into() });
        assert_eq!(envs.lookup("ghost").unwrap_err(), Failed::machine("No machine named \"ghost\"."));
        assert_eq!(placed(&envs, true, "ghost:~/x", None), Err(Failed::machine("No machine named \"ghost\".")));
        assert_eq!(
            placed(&envs, true, "gpu:src", None),
            Err(Failed::machine("Machine paths are absolute or start with ~/: write gpu:/… or gpu:~/… (for a local folder with that name, start with ./)"))
        );
        // Nothing on an offline machine is placed.
        let offline = placed(&envs, true, "gpu:/work", None).unwrap_err();
        assert!(offline.machine && offline.message.contains("gpu"), "{offline:?}");
        // Text derived from a target, and any text on another Location, is a plain path.
        let base = Place::local("/work/app/sub");
        assert_eq!(placed(&envs, true, "gpu:/x", Some(&base)).unwrap(), Place::local("/work/app/sub/gpu:/x"));
        assert_eq!(placed(&envs, false, "gpu:/x", None).unwrap(), Place::local("/work/app/gpu:/x"));
        // A UNC path is never a machine path.
        assert!(placed(&envs, true, "gpu://share/x", None).unwrap().is_local());
    }

    /// `/api/shell`'s directory: on this server, or on a machine that must be connected.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_directory_on_a_machine_must_be_reachable() {
        let envs = offline_gpu().await;
        let (place, machine) = locate_directory(&envs, Path::new("/work/app"), Path::new("/home/me"), "sub").unwrap();
        assert_eq!(place, Place::local("/work/app/sub"));
        assert!(machine.is_none());
        let offline = locate_directory(&envs, Path::new("/work/app"), Path::new("/home/me"), "gpu:/work").unwrap_err();
        assert!(offline.machine, "{offline:?}");
    }

    #[test]
    fn internal_and_external() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let home = dir.path().join("home");
        let t = resolve_in(&root, &root, &home, "src/a.ts", None);
        assert_eq!(t.resource, "src/a.ts");
        assert!(t.external_directory.is_none());
        let t = resolve_in(&root, &root, &home, ".", None);
        assert_eq!(t.resource, ".");
        let outside = dir.path().join("other");
        std::fs::create_dir_all(outside.join(".git")).unwrap();
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        let t = resolve_in(&root, &root, &home, &outside.join("deep/file.txt").to_string_lossy(), Some(Kind::File));
        let ext = t.external_directory.unwrap();
        // Permission resources always use `/`.
        let outside_slash = outside.to_string_lossy().replace('\\', "/");
        assert_eq!(ext.resource, format!("{outside_slash}/deep/*"));
        assert_eq!(ext.save, format!("{outside_slash}/*"));
        let t = resolve_in(&root, &root, &home, &outside.join("deep").to_string_lossy(), None);
        assert_eq!(t.external_directory.unwrap().resource, format!("{outside_slash}/deep/*"));
        let t = resolve_in(&root, &root, &home, "~/x", None);
        assert_eq!(t.absolute, home.join("x"));
    }

    #[test]
    fn reserved_environment_paths_stay_local() {
        assert_eq!(escape_reserved("local:/x".into()), "./local:/x");
        assert_eq!(escape_reserved("wrk_other:/x".into()), "./wrk_other:/x");
        assert_eq!(escape_reserved("local:~/x".into()), "./local:~/x");
        // Machine-shaped names stay as written while `machines` is off; so do relative rests and URLs.
        assert_eq!(escape_reserved("gpu:/x".into()), "gpu:/x");
        assert_eq!(escape_reserved("local:x".into()), "local:x");
        assert_eq!(escape_reserved("local://x".into()), "local://x");
        assert_eq!(escape_reserved("src/a.ts".into()), "src/a.ts");
    }

    #[cfg(unix)]
    #[test]
    fn resolves_reserved_prefixes_as_escaped_local_resources() {
        let root = Path::new("/repo");
        let t = resolve_in(root, root, Path::new("/home"), "local:/x", Some(Kind::File));
        assert_eq!(t.absolute, Path::new("/repo/local:/x"));
        assert_eq!(t.resource, "./local:/x");
        let t = resolve_in(root, root, Path::new("/home"), "wrk_other:/x", Some(Kind::File));
        assert_eq!(t.resource, "./wrk_other:/x");
    }

    #[test]
    fn worktree_internal() {
        let root = Path::new("/repo/sub");
        let t = resolve_in(root, Path::new("/repo"), Path::new("/home"), "../other/file", Some(Kind::File));
        assert_eq!(t.resource, "../other/file");
        assert!(t.external_directory.is_none());
        let t = resolve_in(root, Path::new("/"), Path::new("/home"), "/etc/x", Some(Kind::File));
        assert!(t.external_directory.is_some());
    }
}
