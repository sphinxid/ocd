//! Config source discovery (`core/src/config/discovery.ts`) and the watch plan
//! (`core/src/config/watch.ts`).

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

/// Config file names, lowest priority first within one directory.
pub const NAMES: [&str; 2] = ["opencode.json", "opencode.jsonc"];

/// The managed system configuration directory option (`Config.Options.system`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum System {
    /// `system: false`. The `Default` here so tests and embedders never read the host's managed
    /// config by accident; the server process sets [`System::Platform`] (upstream's default).
    #[default]
    Off,
    /// The platform directory ([`system_directory`]) plus, on macOS, MDM managed preferences and, on Windows, the
    /// Group Policy registry key.
    Platform,
    /// A custom directory (`system: "<path>"`); it replaces platform discovery and skips MDM preferences and Group
    /// Policy.
    Path(PathBuf),
}

/// `Config.Options`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// `Some(false)` skips the upward project walk entirely.
    pub project: Option<bool>,
    /// `Some(false)` skips the system and global config dirs, `~/.claude` and `~/.agents`.
    pub global: Option<bool>,
    /// Managed system configuration.
    pub system: System,
    /// `Some(false)` skips `~/.claude` and project `.claude` dirs.
    pub claude: Option<bool>,
    /// Explicit config file (`OPENCODE_CONFIG`), resolved against the process cwd.
    pub file: Option<String>,
    /// Inline JSONC (`OPENCODE_CONFIG_CONTENT`).
    pub content: Option<String>,
}

fn truthy(v: Option<String>) -> bool {
    v.is_some_and(|v| v == "1" || v.to_lowercase() == "true")
}

impl Options {
    /// Server-process wiring from the environment (`server-process.ts:121-130`).
    pub fn from_env() -> Options {
        let project_disable = std::env::var("OPENCODE_CONFIG_PROJECT_DISABLE")
            .ok()
            .or_else(|| std::env::var("OPENCODE_DISABLE_PROJECT_CONFIG").ok());
        Options {
            project: Some(!truthy(project_disable)),
            global: None,
            system: System::Platform,
            // .claude is only read for skills, so both flags gate the same roots.
            claude: Some(!claude_disabled()),
            file: std::env::var("OPENCODE_CONFIG").ok(),
            content: std::env::var("OPENCODE_CONFIG_CONTENT").ok(),
        }
    }
}

/// `instructions.claude` (`server-process.ts`, 2.3.1 #64474/#64533): CLAUDE.md stands in where no AGENTS.md exists,
/// and `~/.claude/CLAUDE.md` for a missing global AGENTS.md, unless `OPENCODE_DISABLE_CLAUDE_CODE` or
/// `OPENCODE_DISABLE_CLAUDE_CODE_PROMPT` is truthy.
pub fn instructions_claude() -> bool {
    !(truthy(std::env::var("OPENCODE_DISABLE_CLAUDE_CODE").ok()) || truthy(std::env::var("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT").ok()))
}

/// `OPENCODE_DISABLE_CLAUDE_CODE` or `OPENCODE_DISABLE_CLAUDE_CODE_SKILLS` truthy.
pub fn claude_disabled() -> bool {
    truthy(std::env::var("OPENCODE_DISABLE_CLAUDE_CODE").ok())
        || truthy(std::env::var("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS").ok())
}

/// Platform system configuration directory (`/Library/Application Support/opencode`,
/// `/etc/opencode`, `C:\ProgramData\opencode`), `ConfigDiscovery.systemDirectory`.
///
/// On Windows it is `ProgramData` on the drive Windows runs from (`windows_directory`, read from the kernel), never
/// `%ProgramData%`: whoever launches ocd sets its environment, and managed policy must not follow it (2.5.1 #69132).
pub fn system_directory(platform: &str, windows_directory: impl FnOnce() -> String) -> PathBuf {
    match platform {
        "darwin" | "macos" => PathBuf::from("/Library/Application Support/opencode"),
        "win32" | "windows" => {
            let root = win32_root(&windows_directory());
            PathBuf::from(win32_join(&[&root, "ProgramData", "opencode"]))
        }
        _ => PathBuf::from("/etc/opencode"),
    }
}

/// `path.win32.parse(p).root`: `C:\`, `C:`, `\\server\share\`, `\` or nothing.
fn win32_root(p: &str) -> String {
    let sep = |c: char| c == '\\' || c == '/';
    let chars: Vec<char> = p.chars().collect();
    if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        return if chars.len() >= 3 && sep(chars[2]) { format!("{}:\\", chars[0]) } else { format!("{}:", chars[0]) };
    }
    if chars.len() >= 2 && sep(chars[0]) && sep(chars[1]) {
        // UNC: `\\server\share\`.
        let rest: String = chars[2..].iter().collect();
        let mut parts = rest.splitn(3, sep);
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            if !server.is_empty() && !share.is_empty() {
                return format!("\\\\{server}\\{share}\\");
            }
        }
        return "\\".into();
    }
    if chars.first().is_some_and(|c| sep(*c)) {
        return "\\".into();
    }
    String::new()
}

/// `path.win32.join` for a root and plain segments.
fn win32_join(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts.iter().filter(|p| !p.is_empty()) {
        if !out.is_empty() && !out.ends_with(['\\', '/']) && !out.ends_with(':') {
            out.push('\\');
        }
        out.push_str(part);
    }
    out.replace('/', "\\")
}

/// The current platform's system configuration directory.
pub fn platform_system_directory() -> PathBuf {
    system_directory(std::env::consts::OS, crate::host::windows_directory)
}

/// macOS MDM managed preferences plists, most specific first; the first one present wins. Anything but one path
/// segment could point the per-user plist outside Managed Preferences, so such a name checks the machine one only.
pub fn preference_paths(user: &str) -> Vec<PathBuf> {
    let machine = PathBuf::from("/Library/Managed Preferences/ai.opencode.managed.plist");
    if user.is_empty() || user == "." || user == ".." || user.contains(['/', '\0']) {
        return vec![machine];
    }
    // Posix separators whatever the build (#69173).
    vec![PathBuf::from(format!("/Library/Managed Preferences/{user}/ai.opencode.managed.plist")), machine]
}

/// Keys macOS and MDM profiles inject into managed preferences that are not OpenCode config.
const PREFERENCE_METADATA: [&str; 6] =
    ["PayloadDisplayName", "PayloadIdentifier", "PayloadType", "PayloadUUID", "PayloadVersion", "_manualProfile"];

/// Removes MDM payload metadata from `plutil -convert json` output (`stripPreferenceMetadata`).
pub fn strip_preference_metadata(json: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(mut o)) => {
            o.retain(|k, _| !PREFERENCE_METADATA.contains(&k.as_str()));
            serde_json::Value::Object(o).to_string()
        }
        _ => json.to_string(),
    }
}

/// `OPENCODE_FILEWATCHER_DISABLE` / `OPENCODE_DISABLE_FILEWATCHER` truthy → watcher disabled.
pub fn filewatcher_disabled() -> bool {
    truthy(
        std::env::var("OPENCODE_FILEWATCHER_DISABLE")
            .ok()
            .or_else(|| std::env::var("OPENCODE_DISABLE_FILEWATCHER").ok()),
    )
}

/// A `.opencode` candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectRoot {
    pub path: PathBuf,
    pub present: bool,
}

/// Eligible sources in priority order (farthest → nearest), including paths that may appear later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    /// The managed system configuration directory (absent when disabled or `global: false`).
    pub system: Option<ProjectRoot>,
    /// macOS MDM managed preferences plist (`ai.opencode.managed`), when one is deployed.
    pub preferences: Option<PathBuf>,
    /// Read the Windows Group Policy registry key (`HKLM\SOFTWARE\Policies\opencode`, 2.6.4).
    pub registry: bool,
    pub global: Option<PathBuf>,
    pub explicit: Option<PathBuf>,
    pub direct: Vec<PathBuf>,
    pub project: Vec<ProjectRoot>,
    pub claude: Vec<PathBuf>,
    pub agents: Vec<PathBuf>,
}

/// `path.resolve` (lexical, against the process cwd).
pub fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    lexical(&joined)
}

/// Lexical normalization (`.`/`..` removal).
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from("/") } else { out }
}

/// `FSUtil.resolve`: `path.resolve` then `realpath`, falling back to the unresolved path.
pub fn resolve(path: &Path) -> PathBuf {
    let resolved = absolute(path);
    oc_util::fs::canonicalize(&resolved).unwrap_or(resolved)
}

/// `FSUtil.contains(parent, child)` (lexical).
pub fn contains(parent: &Path, child: &Path) -> bool {
    lexical(child).starts_with(lexical(parent))
}

fn is_dir(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// `fs.up({ targets: ["."], start })`: every existing directory from `start` to the root.
pub fn walk_up(start: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut current = absolute(start);
    loop {
        if current.exists() {
            out.push(current.clone());
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => break,
        }
    }
    out
}

fn dedupe(items: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// `ConfigDiscovery.discover`.
///
/// * `global_config` — global config dir `G` (honors `OPENCODE_CONFIG_DIR`);
/// * `home` — `Global.home` (honors `OPENCODE_TEST_HOME`);
/// * `directory` — the location's working directory `D`.
pub fn discover(global_config: &Path, home: &Path, directory: &Path, options: &Options) -> Sources {
    let system = match &options.system {
        System::Off => None,
        System::Path(path) => Some(absolute(path)),
        System::Platform => Some(platform_system_directory()),
    };
    let global_directory = global_config.to_path_buf();
    let global_agents = home.join(".agents");
    let global_claude = home.join(".claude");
    let config_directories: Vec<PathBuf> = system.iter().cloned().chain([global_directory.clone()]).collect();
    let global_roots: Vec<PathBuf> =
        config_directories.iter().chain([&global_claude, &global_agents]).map(|p| resolve(p)).collect();
    let current = resolve(directory);
    // The global config dir is also the server's base configuration location, so it reads its own nested project
    // entries but never its ancestors' (2.4.5, #68342).
    let directories = if options.project == Some(false) {
        vec![]
    } else if global_roots[..config_directories.len()].contains(&current) {
        vec![directory.to_path_buf()]
    } else {
        walk_up(directory)
    };
    let mut discovered: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in &directories {
        // Resolve the parent too: missing children must honor symlinked global roots.
        let parent = resolve(dir);
        for name in [".claude", ".agents", ".opencode", NAMES[1], NAMES[0]] {
            discovered.push((dir.join(name), resolve(&parent.join(name))));
        }
    }
    let global_enabled = options.global != Some(false);
    let global_files: Vec<PathBuf> =
        config_directories.iter().flat_map(|dir| NAMES.iter().map(move |n| resolve(&dir.join(n)))).collect();
    // Global sources must not re-enter through the project walk.
    let visible: Vec<PathBuf> = discovered
        .into_iter()
        .filter(|(_, resolved)| {
            if global_enabled {
                !global_roots.contains(resolved) && !global_files.contains(resolved)
            } else {
                !global_roots.iter().any(|root| resolved == root || resolved.starts_with(root))
            }
        })
        .map(|(item, _)| item)
        .collect();
    let basename = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let named = |name: &str| -> Vec<PathBuf> {
        let mut items: Vec<PathBuf> = visible.iter().filter(|i| basename(i) == name).cloned().collect();
        items.reverse();
        items
    };
    let mut direct: Vec<PathBuf> =
        visible.iter().filter(|i| ![".agents", ".claude", ".opencode"].contains(&basename(i).as_str())).cloned().collect();
    direct.reverse();
    let project = named(".opencode").into_iter().map(|path| ProjectRoot { present: is_dir(&path), path }).collect();
    let mut claude = if global_enabled { vec![global_claude] } else { vec![] };
    claude.extend(named(".claude"));
    if options.claude == Some(false) {
        claude.clear();
    }
    // A custom system directory replaces platform discovery, so it also skips host MDM preferences and Group Policy.
    let platform_managed = global_enabled && options.system == System::Platform;
    let preferences = if platform_managed && cfg!(target_os = "macos") {
        preference_paths(&crate::host::user_name()).into_iter().find(|p| p.is_file())
    } else {
        None
    };
    let mut agents = if global_enabled { vec![global_agents] } else { vec![] };
    agents.extend(named(".agents"));
    Sources {
        system: system
            .filter(|_| global_enabled)
            .map(|path| ProjectRoot { present: is_dir(&path), path }),
        preferences,
        registry: platform_managed && cfg!(windows),
        global: global_enabled.then_some(global_directory),
        explicit: options.file.as_deref().filter(|f| !f.is_empty()).map(|f| absolute(Path::new(f))),
        direct,
        project,
        claude: dedupe(claude),
        agents: dedupe(agents),
    }
}

impl Sources {
    /// `Config.compatibility()`: compatibility roots filtered to existing directories.
    pub fn compatibility(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        (
            self.claude.iter().filter(|p| is_dir(p)).cloned().collect(),
            self.agents.iter().filter(|p| is_dir(p)).cloned().collect(),
        )
    }

    /// `ConfigWatch.plan`.
    pub fn watch_plan(&self) -> Vec<WatchTarget> {
        plan(self)
    }
}

/// `ConfigWatch.inputs`: paths whose content or presence feeds the loaded config (2.4.1, #62158); other writes
/// under watched roots do not reload it. Compared without case everywhere: macOS volumes usually are too, and a
/// false match only costs a reload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inputs(std::collections::HashSet<String>);

fn input_key(file: &Path) -> String {
    lexical(file).to_string_lossy().to_lowercase()
}

impl Inputs {
    pub fn contains(&self, file: &Path) -> bool {
        self.0.contains(&input_key(file))
    }
}

/// The roots (system, global, project), their config file names, the direct, compatibility and explicit files, and
/// every file the load read with each one's real path.
pub fn inputs(sources: &Sources, references: &std::collections::BTreeSet<PathBuf>) -> Inputs {
    let roots: Vec<&Path> = sources
        .system
        .iter()
        .map(|s| s.path.as_path())
        .chain(sources.global.as_deref())
        .chain(sources.project.iter().map(|r| r.path.as_path()))
        .collect();
    let real = references.iter().map(|file| oc_util::fs::canonicalize(file).unwrap_or_else(|_| file.clone()));
    let paths: Vec<PathBuf> = roots
        .iter()
        .map(|root| root.to_path_buf())
        .chain(roots.iter().flat_map(|root| NAMES.iter().map(move |name| root.join(name))))
        .chain(sources.direct.iter().cloned())
        .chain(sources.claude.iter().cloned())
        .chain(sources.agents.iter().cloned())
        .chain(sources.explicit.iter().cloned())
        .chain(references.iter().cloned())
        .chain(real)
        .collect();
    Inputs(paths.iter().map(|p| input_key(p)).collect())
}

/// Directories never descended into by scans and recursive watches (`FSUtil.ignoredDirectories`).
pub const IGNORED_DIRECTORIES: [&str; 5] = ["node_modules", ".git", ".venv", "venv", "__pycache__"];

/// Ignore globs for recursive directory watches (`FSUtil.ignoreGlobs`).
pub const WATCH_IGNORE: [&str; 6] =
    ["node_modules", ".git", ".venv", "venv", "__pycache__", "**/{node_modules,.git,.venv,venv,__pycache__}/**"];

/// Debounce applied to reload requests and to domain plugin rebuilds.
pub const DEBOUNCE_MS: u64 = 100;

/// Wellknown refresh period when any wellknown source exists.
pub const WELLKNOWN_REFRESH_MS: u64 = 10 * 60 * 1000;

/// One watch the core should maintain (`Watcher.WatchInput`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum WatchTarget {
    /// Recursive watch of a config root.
    Directory {
        path: PathBuf,
        #[serde(rename = "type")]
        kind: DirectoryKind,
        ignore: Vec<String>,
    },
    /// Non-recursive watch of `path` reporting only the listed child names.
    Entries {
        path: PathBuf,
        #[serde(rename = "type")]
        kind: EntriesKind,
        names: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DirectoryKind {
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EntriesKind {
    Entries,
}

impl WatchTarget {
    /// Reconciliation key (`JSON.stringify(target)`).
    pub fn key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    pub fn path(&self) -> &Path {
        match self {
            WatchTarget::Directory { path, .. } | WatchTarget::Entries { path, .. } => path,
        }
    }
}

/// `ConfigWatch.plan`: recursive watches on the global dir and present `.opencode` dirs, plus a
/// parent `entries` watch for every other candidate not inside a watched directory.
pub fn plan(sources: &Sources) -> Vec<WatchTarget> {
    let mut directories: Vec<PathBuf> =
        sources.system.iter().filter(|r| r.present).map(|r| r.path.clone()).collect();
    directories.extend(sources.global.iter().cloned());
    directories.extend(sources.project.iter().filter(|r| r.present).map(|r| r.path.clone()));
    let mut files: Vec<PathBuf> = sources.system.iter().map(|r| r.path.clone()).collect();
    files.extend(sources.direct.iter().cloned());
    files.extend(sources.project.iter().map(|r| r.path.clone()));
    files.extend(sources.claude.iter().cloned());
    files.extend(sources.agents.iter().cloned());
    files.extend(sources.explicit.iter().cloned());
    let mut parents: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for file in files {
        if directories.iter().any(|d| &file != d && contains(d, &file)) {
            continue;
        }
        let parent = file.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match parents.iter_mut().find(|(p, _)| p == &parent) {
            Some((_, names)) => names.push(name),
            None => parents.push((parent, vec![name])),
        }
    }
    let mut out: Vec<WatchTarget> = directories
        .into_iter()
        .map(|path| WatchTarget::Directory {
            path,
            kind: DirectoryKind::Directory,
            ignore: WATCH_IGNORE.iter().map(|s| s.to_string()).collect(),
        })
        .collect();
    for (path, names) in parents {
        let mut names = dedupe(names.into_iter().map(PathBuf::from).collect())
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        names.sort();
        out.push(WatchTarget::Entries { path, kind: EntriesKind::Entries, names });
    }
    // Map semantics: later duplicates replace earlier ones under the same key.
    let mut unique: Vec<WatchTarget> = Vec::new();
    for target in out {
        if let Some(i) = unique.iter().position(|t| t.key() == target.key()) {
            unique[i] = target;
        } else {
            unique.push(target);
        }
    }
    unique
}
