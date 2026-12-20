//! Directory-based configuration produced from `Directory` entries: Markdown agents
//! (`config/plugin/agent.ts`), Markdown commands (`config/plugin/command.ts`), skills
//! (`config/plugin/skill.ts`, `skill-file.ts`, `compatibility.ts`) and plugin directories
//! (`plugin/source-directory.ts`, `config/plugin/source.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::decode::Decode;
use crate::discovery::contains;
use crate::legacy;
use crate::markdown;
use crate::schema::{AGENT_FIELDS, Agent, Command, Entry, Info, Plugin};

// ---------------------------------------------------------------------------------------------
// File scanning
// ---------------------------------------------------------------------------------------------

/// `FSUtil.ignoredDirectories`: skipped at any depth by scans that pass `ignore: FSUtil.ignoreGlobs`.
pub const IGNORED_DIRECTORIES: [&str; 5] = ["node_modules", ".git", ".venv", "venv", "__pycache__"];

/// Files (following symlinks) ending in `suffix` directly in `dir` or, when `recursive`, below it, skipping
/// directories named in `ignore`.
fn scan(
    dir: &Path,
    recursive: bool,
    accept: &dyn Fn(&Path) -> bool,
    ignore: &[&str],
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
) {
    let Ok(canonical) = oc_util::fs::canonicalize(dir) else { return };
    if !seen.insert(canonical) {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.is_dir() {
            if recursive && !ignore.iter().any(|name| entry.file_name() == *name) {
                scan(&path, true, accept, ignore, out, seen);
            }
        } else if meta.is_file() && accept(&path) {
            out.push(path);
        }
    }
}

fn md(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "md")
}

/// `{<names>}/**/*.md` (or `/*.md` when not recursive) under `root`, sorted.
pub fn scan_markdown(root: &Path, names: &[&str], recursive: bool) -> Vec<PathBuf> {
    scan_markdown_ignoring(root, names, recursive, &[])
}

/// [`scan_markdown`] skipping directories named in `ignore` at any depth.
pub fn scan_markdown_ignoring(root: &Path, names: &[&str], recursive: bool, ignore: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in names {
        scan(&root.join(name), recursive, &md, ignore, &mut out, &mut HashSet::new());
    }
    out.sort();
    out.dedup();
    out
}

fn relative_name(directory: &Path, file: &Path, prefixes: &[&str]) -> String {
    let rel = file.strip_prefix(directory).unwrap_or(file).to_string_lossy().replace('\\', "/");
    let mut name = rel.as_str();
    for p in prefixes {
        if let Some(rest) = name.strip_prefix(&format!("{p}/")) {
            name = rest;
            break;
        }
    }
    name.strip_suffix(".md").unwrap_or(name).to_string()
}

// ---------------------------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------------------------

/// Directories (relative to a config root) holding Markdown agents.
pub const AGENT_SOURCE_DIRECTORIES: [&str; 4] = ["agent", "agents", "mode", "modes"];

/// Whether a changed path is an agent source (`isAgentSource`).
pub fn is_agent_source(entries: &[Entry], file: &Path) -> bool {
    is_source(entries, file, &AGENT_SOURCE_DIRECTORIES)
}

/// Whether a changed path is a command source (`isCommandSource`).
pub fn is_command_source(entries: &[Entry], file: &Path) -> bool {
    is_source(entries, file, &COMMAND_SOURCE_DIRECTORIES)
}

/// Whether a changed path is under a plugin directory (`isPluginSource`).
pub fn is_plugin_source(entries: &[Entry], file: &Path) -> bool {
    is_source(entries, file, &PLUGIN_DIRECTORIES)
}

fn is_source(entries: &[Entry], file: &Path, names: &[&str]) -> bool {
    entries
        .iter()
        .filter_map(Entry::directory)
        .any(|dir| names.iter().any(|name| contains(&dir.join(name), file)))
}

/// Agent fields only V2 understands (`nativeKeys` in `config/plugin/agent.ts`).
const NATIVE_AGENT_KEYS: [&str; 4] = ["permissions", "request", "system", "disabled"];

/// Decode one Markdown agent file into a `Document` (`decode` in `config/plugin/agent.ts`); a file that fails logs
/// `agent file skipped` with its path and reason (2.2.7).
pub fn decode_agent_file(directory: &Path, file: &Path, primary: bool, content: &str) -> Option<Entry> {
    let Some(markdown) = markdown::parse_option(content) else {
        tracing::warn!(filepath = %file.display(), reason = "markdown", "agent file skipped");
        return None;
    };
    let decoded = decode_agent_markdown(directory, file, primary, markdown);
    if decoded.is_none() {
        tracing::warn!(filepath = %file.display(), reason = "frontmatter", issue = "invalid agent frontmatter", "agent file skipped");
    }
    decoded
}

fn decode_agent_markdown(directory: &Path, file: &Path, primary: bool, markdown: markdown::Markdown) -> Option<Entry> {
    // 2.4.3 (#67051): a `name` in the frontmatter names the agent instead of its path.
    let name = match markdown.data.get("name") {
        Some(Value::String(name)) => name.clone(),
        _ => relative_name(directory, file, &AGENT_SOURCE_DIRECTORIES),
    };
    let body = crate::schema::js_trim(&markdown.content).to_string();
    let data = markdown.data;
    let unsupported: Vec<&String> = data
        .keys()
        .filter(|k| !["name", "variant"].contains(&k.as_str()) && !AGENT_FIELDS.contains(&k.as_str()))
        .collect();
    // Fields only V2 understands. A file that uses any of them is read as V2, whatever else it contains.
    let is_legacy = !unsupported.is_empty() && !data.keys().any(|k| NATIVE_AGENT_KEYS.contains(&k.as_str()));
    if !is_legacy && !unsupported.is_empty() {
        tracing::warn!(path = %file.display(), fields = ?unsupported, "ignored unsupported agent fields");
    }
    let agent: Value = if is_legacy {
        let mut input = Map::new();
        input.insert("name".into(), Value::String(name.clone()));
        for (k, v) in &data {
            input.insert(k.clone(), v.clone());
        }
        input.insert("prompt".into(), Value::String(body));
        let decoded = legacy::decode_agent(&Value::Object(input))?;
        legacy::migrate_agent(&decoded)
    } else {
        // Native files join a legacy model + variant without sending request/permissions through migration.
        let mut input = markdown::join_legacy_variant(data.clone());
        input.insert("system".into(), Value::String(body));
        crate::decode::encode(&Agent::decode(&Value::Object(input))?)
    };
    let mut agent = agent;
    // Native rules may still name the media tools by their old experimental names.
    if let Value::Object(a) = &mut agent
        && let Some(renamed) = legacy::rename_tools(a.get("permissions"))
    {
        a.insert("permissions".into(), renamed);
    }
    if primary && let Value::Object(a) = &mut agent {
        a.insert("mode".into(), Value::String("primary".into()));
    }
    let info = Info::decode(&serde_json::json!({ "agents": { name: agent } }))?;
    Some(Entry::Document { path: Some(file.to_path_buf()), info, integration: None, wellknown: None })
}

/// Markdown agent documents for one config root (`{agent,agents}/**/*.md`, then `{mode,modes}/*.md`).
pub fn markdown_agents(directory: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    for (names, recursive, primary) in [(&["agent", "agents"], true, false), (&["mode", "modes"], false, true)] {
        // `ignore: FSUtil.ignoreGlobs` (2.2.7): dependency and VCS directories under an agent folder are not agents.
        for file in scan_markdown_ignoring(directory, names, recursive, &IGNORED_DIRECTORIES) {
            let Ok(Some(content)) = crate::load::read_safe(&file) else { continue };
            if content.is_empty() {
                continue;
            }
            if let Some(entry) = decode_agent_file(directory, &file, primary, &content) {
                out.push(entry);
            }
        }
    }
    out
}

/// The agent plugin's document list: documents unchanged, each `Directory` replaced by its
/// Markdown agent documents.
pub fn agent_documents(entries: &[Entry]) -> Vec<Entry> {
    entries
        .iter()
        .flat_map(|entry| match entry {
            Entry::Document { .. } => vec![entry.clone()],
            Entry::Directory { path } => markdown_agents(path),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

pub const COMMAND_SOURCE_DIRECTORIES: [&str; 2] = ["command", "commands"];

/// Decode one Markdown command file (`template = content.trim()`); a file that fails logs `command file skipped`
/// with its path and reason (2.2.7).
pub fn decode_command_file(directory: &Path, file: &Path, content: &str) -> Option<(String, Command)> {
    let Some(markdown) = markdown::parse_option(content) else {
        tracing::warn!(filepath = %file.display(), reason = "markdown", "command file skipped");
        return None;
    };
    let mut input = markdown::join_legacy_variant(markdown.data);
    input.insert("template".into(), Value::String(crate::schema::js_trim(&markdown.content).to_string()));
    let Some(command) = Command::decode(&Value::Object(input)) else {
        tracing::warn!(filepath = %file.display(), reason = "frontmatter", issue = "invalid command frontmatter", "command file skipped");
        return None;
    };
    Some((relative_name(directory, file, &COMMAND_SOURCE_DIRECTORIES), command))
}

/// Markdown commands of one config root, sorted by path.
pub fn markdown_commands(directory: &Path) -> Vec<(String, Command)> {
    scan_markdown(directory, &COMMAND_SOURCE_DIRECTORIES, true)
        .into_iter()
        .filter_map(|file| {
            let content = crate::load::read_safe(&file).ok()??;
            decode_command_file(directory, &file, &content)
        })
        .collect()
}

/// Effective commands: per name, later definitions replace earlier ones entirely; Markdown
/// commands occupy their Directory's slot.
pub fn commands(entries: &[Entry]) -> IndexMap<String, Command> {
    let mut out = IndexMap::new();
    for entry in entries {
        match entry {
            Entry::Document { info, .. } => {
                for (name, command) in info.commands.iter().flatten() {
                    out.insert(name.clone(), command.clone());
                }
            }
            Entry::Directory { path } => {
                for (name, command) in markdown_commands(path) {
                    out.insert(name, command);
                }
            }
        }
    }
    out
}

/// Prefix text for commands run as subagents.
pub const SUBAGENT_PREFIX: &str = "You are a subagent spawned by another session.";

// ---------------------------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------------------------

/// Parsed skill file (`Skill.Info`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autoinvoke: Option<bool>,
    pub path: PathBuf,
    pub content: String,
    /// The other files of an in-memory (`skill://`) skill by path from its root, sorted, without `SKILL.md`
    /// (`Skill.files`). Only the Console plugin attaches them; they are not part of `Skill.Info`.
    #[serde(skip)]
    pub files: Vec<(String, String)>,
    /// Where a skill that didn't come from this machine came from (`Skill.Origin`): the MCP server that serves it
    /// (`mcp_skills`). Its content and files load on demand; `files` then holds only their paths.
    #[serde(skip)]
    pub origin: Option<SkillOrigin>,
}

/// `Skill.Origin`: the MCP server a skill comes from, and its version, which changes whenever any of its files does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillOrigin {
    pub server: String,
    pub version: String,
}

/// Why a skill file was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillSkip {
    Markdown,
    Frontmatter,
}

fn boolean_value(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `SkillFile.parse(directory, filepath, content)`.
pub fn parse_skill(directory: &Path, file: &Path, content: &str) -> Result<Skill, SkillSkip> {
    let markdown = markdown::parse_option(content).ok_or(SkillSkip::Markdown)?;
    let fm = &markdown.data;
    let string_field = |key: &str| -> Result<Option<String>, SkillSkip> {
        match fm.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(SkillSkip::Frontmatter),
        }
    };
    let name = string_field("name")?;
    let description = string_field("description")?;
    let basename = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let parent = file.parent().unwrap_or(Path::new("/"));
    let id = if parent == directory && basename != "SKILL.md" {
        basename.strip_suffix(".md").unwrap_or(&basename).to_string()
    } else {
        parent.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    };
    let metadata = fm.get("metadata").and_then(Value::as_object);
    let autoinvoke = metadata
        .and_then(|m| boolean_value(m.get("opencode/autoinvoke")))
        .or_else(|| (boolean_value(fm.get("disable-model-invocation")) == Some(true)).then_some(false));
    Ok(Skill {
        name: name.unwrap_or_else(|| id.clone()),
        id,
        description,
        autoinvoke,
        path: file.to_path_buf(),
        content: markdown.content,
        files: Vec::new(),
        origin: None,
    })
}

/// Maximum directory depth of the skill scan (`SkillScan`).
const SKILL_SCAN_MAX_DEPTH: usize = 6;

/// `SkillScan.scan`: a breadth-first scan to depth 6 that stops descending at a directory holding a
/// `SKILL.md` (that file is the directory's skill). Top-level `*.md` files are skills too. Dot
/// directories and files, `node_modules`, `.git`, `.venv`, `venv` and `__pycache__` are skipped.
/// Symlinks are followed. Sorted.
pub fn scan_skill_files(directory: &Path) -> Vec<PathBuf> {
    #[derive(PartialEq)]
    enum Kind {
        Directory,
        File,
        Other,
    }
    let mut files = Vec::new();
    let mut queue: std::collections::VecDeque<(PathBuf, usize)> = std::collections::VecDeque::from([(directory.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        let children: Vec<(String, PathBuf, Kind)> = read
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || crate::discovery::IGNORED_DIRECTORIES.contains(&name.as_str()) {
                    return None;
                }
                let path = entry.path();
                let kind = match entry.file_type() {
                    Ok(t) if t.is_symlink() => match std::fs::metadata(&path) {
                        Ok(m) if m.is_dir() => Kind::Directory,
                        Ok(m) if m.is_file() => Kind::File,
                        _ => Kind::Other,
                    },
                    Ok(t) if t.is_dir() => Kind::Directory,
                    Ok(t) if t.is_file() => Kind::File,
                    _ => Kind::Other,
                };
                Some((name, path, kind))
            })
            .collect();
        if let Some((_, skill, _)) = children.iter().find(|(name, _, kind)| *kind == Kind::File && name == "SKILL.md") {
            files.push(skill.clone());
            continue;
        }
        if depth == 0 {
            files.extend(children.iter().filter(|(name, _, kind)| *kind == Kind::File && name.ends_with(".md")).map(|(_, p, _)| p.clone()));
        }
        if depth < SKILL_SCAN_MAX_DEPTH {
            queue.extend(children.into_iter().filter(|(_, _, kind)| *kind == Kind::Directory).map(|(_, p, _)| (p, depth + 1)));
        }
    }
    files.sort();
    files
}

/// Parse every skill in a directory (later ids replace earlier ones, keeping first position).
pub fn scan_skills(directory: &Path) -> Vec<Skill> {
    let mut out: IndexMap<String, Skill> = IndexMap::new();
    for file in scan_skill_files(directory) {
        let Ok(Some(content)) = crate::load::read_safe(&file) else { continue };
        if content.is_empty() {
            continue;
        }
        match parse_skill(directory, &file, &content) {
            Ok(skill) => {
                out.insert(skill.id.clone(), skill);
            }
            Err(reason) => tracing::debug!(filepath = %file.display(), reason = ?reason, "skill file skipped"),
        }
    }
    out.into_values().collect()
}

/// A skill source (`Skill.DirectorySource | Skill.UrlSource`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SkillSource {
    Directory { path: PathBuf },
    Url { url: String },
}

/// Skill sources: `<dir>/skill`, `<dir>/skills` per Directory, then configured items
/// (`http(s)` URL, `~/` → home, absolute, else joined to the location directory); deduplicated.
pub fn skill_sources(entries: &[Entry], home: &Path, location: &Path) -> Vec<SkillSource> {
    let mut out: Vec<SkillSource> = Vec::new();
    let mut add = |s: SkillSource| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    for dir in entries.iter().filter_map(Entry::directory) {
        add(SkillSource::Directory { path: dir.join("skill") });
        add(SkillSource::Directory { path: dir.join("skills") });
    }
    for item in entries.iter().filter_map(Entry::info).flat_map(|i| i.skills.iter().flatten()) {
        if let Ok(url) = url::Url::parse(item)
            && (url.scheme() == "http" || url.scheme() == "https")
        {
            add(SkillSource::Url { url: item.clone() });
            continue;
        }
        let expanded = match item.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(item),
        };
        let path = if expanded.is_absolute() { expanded } else { crate::discovery::lexical(&location.join(expanded)) };
        add(SkillSource::Directory { path });
    }
    out
}

/// Skills from compatibility roots (`<root>/skills`, realpath-resolved; later ids win).
pub fn compatibility_skills(claude: &[PathBuf], agents: &[PathBuf]) -> Vec<Skill> {
    let mut out: IndexMap<String, Skill> = IndexMap::new();
    for root in claude.iter().chain(agents) {
        let Ok(resolved) = oc_util::fs::canonicalize(root.join("skills")) else { continue };
        for skill in scan_skills(&resolved) {
            out.insert(skill.id.clone(), skill);
        }
    }
    out.into_values().collect()
}

// ---------------------------------------------------------------------------------------------
// Plugins
// ---------------------------------------------------------------------------------------------

pub const PLUGIN_DIRECTORIES: [&str; 2] = ["plugin", "plugins"];

/// `PluginSourceDirectory.discover`: children of `plugin/` and `plugins/` (sorted by path) that
/// are `.ts`/`.js` files, directories, or symlinks to either.
pub fn discover_plugin_directory(directory: &Path) -> Vec<PathBuf> {
    let mut children: Vec<(PathBuf, std::fs::FileType)> = Vec::new();
    for name in PLUGIN_DIRECTORIES {
        let Ok(read) = std::fs::read_dir(directory.join(name)) else { continue };
        for entry in read.flatten() {
            if let Ok(ft) = entry.file_type() {
                children.push((entry.path(), ft));
            }
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    children
        .into_iter()
        .filter(|(target, ft)| {
            let s = target.to_string_lossy();
            let source = s.ends_with(".ts") || s.ends_with(".js");
            if ft.is_file() {
                return source;
            }
            if ft.is_dir() {
                return true;
            }
            if !ft.is_symlink() {
                return false;
            }
            let meta = std::fs::metadata(target);
            (source && meta.as_ref().is_ok_and(|m| m.is_file())) || meta.is_ok_and(|m| m.is_dir())
        })
        .map(|(t, _)| t)
        .collect()
}

/// A plugin enablement operation.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PluginOperation {
    Add { target: String, options: Map<String, Value> },
    Remove { target: String },
}

/// Parse one configured plugin item.
pub fn parse_plugin(input: &Plugin) -> Result<PluginOperation, String> {
    match input {
        Plugin::Entry(e) => Ok(PluginOperation::Add {
            target: e.package.clone(),
            options: e.options.clone().map(|o| o.into_iter().collect()).unwrap_or_default(),
        }),
        Plugin::Spec(s) if !s.starts_with('-') => Ok(PluginOperation::Add { target: s.clone(), options: Map::new() }),
        Plugin::Spec(s) if s.len() == 1 => Err("Plugin remove operation requires a target".into()),
        Plugin::Spec(s) => Ok(PluginOperation::Remove { target: s[1..].to_string() }),
    }
}

/// Plugin operations: auto-discovered directory plugins first, then configured items from all
/// documents in order (`file://` → path, `./`/`../` → resolved against the declaring document's
/// directory or the location directory). Absolute targets that are files are skipped with
/// `"configured plugin path must be a directory"`. Entrypoint/mtime resolution is left to core.
pub fn plugin_operations(entries: &[Entry], location: &Path) -> Result<Vec<PluginOperation>, String> {
    plugin_operations_in(entries, location, None)
}

/// A Git worktree's own directory and its canonical checkout (`location.project.directory` and `.canonical`).
#[derive(Debug, Clone, Copy)]
pub struct GitWorktree<'a> {
    pub canonical: &'a Path,
    pub directory: &'a Path,
}

/// [`plugin_operations`] for a location in a Git worktree: a worktree nested inside its canonical checkout inherits
/// the canonical `.opencode` root as an ancestor, so a canonical directory plugin shadowed at the same relative path
/// by an eligible plugin of the worktree's own `.opencode` is dropped (2.6.4, #71382).
pub fn plugin_operations_in(entries: &[Entry], location: &Path, worktree: Option<GitWorktree>) -> Result<Vec<PluginOperation>, String> {
    let discovered: Vec<(PathBuf, PathBuf)> = entries
        .iter()
        .filter_map(Entry::directory)
        .flat_map(|d| discover_plugin_directory(d).into_iter().map(move |t| (d.to_path_buf(), t)))
        .collect();
    let discovered = match worktree {
        Some(worktree) => shadow_nested_worktree(discovered, worktree),
        None => discovered,
    };
    let mut out: Vec<PluginOperation> = discovered
        .into_iter()
        .map(|(_, t)| PluginOperation::Add { target: t.to_string_lossy().to_string(), options: Map::new() })
        .collect();
    for entry in entries {
        let Entry::Document { path, info, .. } = entry else { continue };
        let directory = path.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or(location.to_path_buf());
        for item in info.plugins.iter().flatten() {
            let operation = match parse_plugin(item)? {
                PluginOperation::Add { target, options } => {
                    let target = if let Some(url) = target.strip_prefix("file://").map(|_| &target) {
                        url::Url::parse(url)
                            .ok()
                            .and_then(|u| u.to_file_path().ok())
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or(target.clone())
                    } else if target.starts_with("./") || target.starts_with("../") {
                        crate::discovery::lexical(&directory.join(&target)).to_string_lossy().to_string()
                    } else {
                        target
                    };
                    PluginOperation::Add { target, options }
                }
                remove => remove,
            };
            if let PluginOperation::Add { target, .. } = &operation
                && Path::new(target).has_root()
                && Path::new(target).is_file()
            {
                tracing::warn!(target = %target, "configured plugin path must be a directory");
                continue;
            }
            out.push(operation);
        }
    }
    Ok(out)
}

/// `comparablePathKey`: forward slashes and no trailing slash, Windows drive and UNC paths without case.
fn comparable_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let windows = raw.as_bytes().get(1) == Some(&b':') || raw.starts_with("\\\\");
    let value = if windows { raw.replace('\\', "/") } else { raw.into_owned() };
    let trimmed = value.trim_end_matches('/');
    let key = if trimmed.is_empty() && value.starts_with('/') {
        "/".to_string()
    } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        format!("{trimmed}/")
    } else {
        trimmed.to_string()
    };
    let drive = key.len() >= 3 && key.as_bytes()[0].is_ascii_alphabetic() && &key[1..3] == ":/";
    if drive || key.starts_with("//") { key.to_lowercase() } else { key }
}

/// `containsDirectory`: `child` is `parent` or inside it.
fn contains_directory(parent: &Path, child: &Path) -> bool {
    let root = comparable_path_key(parent);
    let target = comparable_path_key(child);
    target == root || target.starts_with(&if root.ends_with('/') { root.clone() } else { format!("{root}/") })
}

fn same_directory(a: &Path, b: &Path) -> bool {
    contains_directory(a, b) && contains_directory(b, a)
}

fn real(path: &Path) -> PathBuf {
    oc_util::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `ConfigPluginSource.shadowNestedWorktree` over the discovered `(root, target)` pairs.
fn shadow_nested_worktree(items: Vec<(PathBuf, PathBuf)>, worktree: GitWorktree) -> Vec<(PathBuf, PathBuf)> {
    if worktree.canonical == worktree.directory {
        return items;
    }
    let canonical = real(worktree.canonical);
    let directory = real(worktree.directory);
    if same_directory(&canonical, &directory) || !contains_directory(&canonical, &directory) {
        return items;
    }
    let mut roots: HashMap<PathBuf, PathBuf> = HashMap::new();
    for (root, _) in &items {
        if root.file_name().is_some_and(|n| n == ".opencode") && !roots.contains_key(root) {
            roots.insert(root.clone(), real(root.parent().unwrap_or(root)));
        }
    }
    let relative = |root: &Path, target: &Path| target.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| target.to_path_buf());
    // Only a plugin the worktree would load shadows the canonical copy: an empty directory or a package with no
    // server or GUI part does not.
    let shadowed: HashSet<PathBuf> = items
        .iter()
        .filter(|(root, target)| roots.get(root).is_some_and(|parent| same_directory(parent, &directory)) && eligible_plugin(target))
        .map(|(root, target)| relative(root, target))
        .collect();
    items
        .into_iter()
        .filter(|(root, target)| match roots.get(root) {
            Some(parent) => !same_directory(parent, &canonical) || !shadowed.contains(&relative(root, target)),
            None => true,
        })
        .collect()
}

const MODULE_EXTENSIONS: [&str; 8] = ["tsx", "ts", "jsx", "js", "mjs", "cjs", "mts", "cts"];

/// Whether a module specifier at `base` resolves: the file, the file with a module extension, or a directory's
/// `package.json` `main` or `index` file.
fn module_resolves(base: &Path) -> bool {
    if base.is_file() {
        return true;
    }
    let name = base.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if MODULE_EXTENSIONS.iter().any(|ext| base.with_file_name(format!("{name}.{ext}")).is_file()) {
        return true;
    }
    if !base.is_dir() {
        return false;
    }
    let main = std::fs::read_to_string(base.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.get("main").and_then(Value::as_str).map(str::to_string));
    if main.is_some_and(|main| base.join(&main).is_file() || MODULE_EXTENSIONS.iter().any(|ext| base.join(format!("{main}.{ext}")).is_file())) {
        return true;
    }
    MODULE_EXTENSIONS.iter().any(|ext| base.join(format!("index.{ext}")).is_file())
}

/// Whether a discovered plugin has a server or GUI part (`Host.resolve` as the scan uses it): a source file, a
/// package whose `exports` name `.`, `./server` or `./gui-experimental`, or a local directory with a root `server`
/// or `index` module, `plugin.toml` or a `gui-experimental` bundle. A missing target is kept as is.
fn eligible_plugin(target: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(target) else { return true };
    if !meta.is_dir() {
        return true;
    }
    let manifest = std::fs::read_to_string(target.join("package.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(manifest) = manifest.as_ref().filter(|m| m.get("name").is_some_and(Value::is_string))
        && let Some(exports) = manifest.get("exports")
    {
        return match exports {
            Value::Object(map) if map.keys().any(|k| k.starts_with('.')) => {
                [".", "./server", "./gui-experimental"].iter().any(|k| map.get(*k).is_some_and(|v| !v.is_null()))
            }
            Value::Null => false,
            _ => true,
        };
    }
    module_resolves(&target.join("server"))
        || module_resolves(&target.join("index"))
        || target.join("plugin.toml").exists()
        || ["gui-experimental.cjs", "gui-experimental.js"].iter().any(|f| target.join(f).is_file())
}
