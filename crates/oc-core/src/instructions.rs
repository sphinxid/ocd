//! Instruction sources (`core/instructions/index.ts`, `builtins.ts`, `instruction-discovery.ts`,
//! `skill/instructions.ts`, `session/instruction-entry.ts`).

use std::cmp::Ordering;

use serde_json::{Map, Value};
use sha2::Digest;

pub const REMOVED: &str = "removed";

pub enum Read {
    Value(Value),
    Unavailable,
    Removed,
}

type R1 = Box<dyn Fn(&Value) -> Option<String> + Send + Sync>;
type R2 = Box<dyn Fn(&Value, &Value) -> Option<String> + Send + Sync>;

pub struct Source {
    pub key: String,
    pub read: Read,
    pub initial: R1,
    pub changed: R2,
    pub removed: R1,
}

impl Source {
    pub fn new(
        key: impl Into<String>,
        read: Read,
        initial: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
        changed: impl Fn(&Value, &Value) -> Option<String> + Send + Sync + 'static,
        removed: Option<String>,
    ) -> Source {
        Source {
            key: key.into(),
            read,
            initial: Box::new(initial),
            changed: Box::new(changed),
            removed: Box::new(move |_| removed.clone()),
        }
    }
}

/// JavaScript `a.localeCompare(b)` (see [`oc_schema::collate`]).
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    oc_schema::collate::locale_compare(a, b)
}

fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// JS `JSON.stringify` for a number.
pub fn js_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if !f.is_finite() {
        return "null".into();
    }
    if f == f.trunc() && f.abs() < 1e21 {
        return format!("{}", f as i128);
    }
    let s = format!("{f}");
    // Rust prints e.g. "1e-7" as "0.0000001"; JS uses exponent form below 1e-6.
    if f.abs() < 1e-6 || f.abs() >= 1e21 {
        let e = format!("{f:e}");
        return if e.contains("e-") { e } else { e.replace('e', "e+") };
    }
    s
}

/// Canonical JSON (keys sorted by UTF-16 code units).
pub fn canonical(v: &Value) -> String {
    match v {
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        Value::Object(o) => {
            let mut entries: Vec<(&String, &Value)> = o.iter().collect();
            entries.sort_by(|a, b| utf16_cmp(a.0, b.0));
            format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap(), canonical(v)))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Number(n) => js_number(n),
        other => serde_json::to_string(other).unwrap(),
    }
}

pub fn hash(v: &Value) -> String {
    hex::encode(sha2::Sha256::digest(canonical(v).as_bytes()))
}

pub struct Admission {
    pub delta: Map<String, Value>,
    pub blobs: Vec<(String, Value)>,
}

pub fn diff(sources: &[Source], previous: Option<&Map<String, Value>>) -> Result<Admission, String> {
    if previous.is_none() {
        let blocked: Vec<&str> =
            sources.iter().filter(|s| matches!(s.read, Read::Unavailable)).map(|s| s.key.as_str()).collect();
        if !blocked.is_empty() {
            return Err(format!("Instruction initialization blocked by unavailable sources: {}", blocked.join(", ")));
        }
    }
    let mut delta = Map::new();
    let mut blobs = Vec::new();
    for s in sources {
        match &s.read {
            Read::Unavailable => {}
            Read::Removed => {
                if previous.is_some_and(|p| p.contains_key(&s.key)) {
                    delta.insert(s.key.clone(), Value::String(REMOVED.into()));
                }
            }
            Read::Value(v) => {
                let h = hash(v);
                if previous.and_then(|p| p.get(&s.key)).and_then(Value::as_str) == Some(h.as_str()) {
                    continue;
                }
                delta.insert(s.key.clone(), Value::String(h.clone()));
                blobs.push((h, v.clone()));
            }
        }
    }
    Ok(Admission { delta, blobs })
}

pub fn render_initial(sources: &[Source], values: &Map<String, Value>) -> String {
    join(&render_initial_keyed(sources, values))
}

/// `renderInitial`: each source's rendered text, keyed so consumers can tell the sources apart
/// (`Instructions.Rendered`).
pub fn render_initial_keyed(sources: &[Source], values: &Map<String, Value>) -> Vec<(String, String)> {
    sources.iter().filter_map(|s| values.get(&s.key).and_then(|v| (s.initial)(v)).map(|text| (s.key.clone(), text))).collect()
}

/// `Instructions.join`: the text models see for rendered sources.
pub fn join(rendered: &[(String, String)]) -> String {
    rendered.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("\n\n")
}

/// `delta` maps key → `Some(current)` or `None` (removed).
pub fn render_update(sources: &[Source], previous: &Map<String, Value>, delta: &[(String, Option<Value>)]) -> String {
    sources
        .iter()
        .filter_map(|s| {
            let (_, cur) = delta.iter().find(|(k, _)| k == &s.key)?;
            match cur {
                None => previous.get(&s.key).and_then(|p| (s.removed)(p)),
                Some(c) => match previous.get(&s.key) {
                    Some(p) => (s.changed)(p, c),
                    None => (s.initial)(c),
                },
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `diffByKey`
pub fn diff_by_key<'a, A>(
    previous: &'a [A],
    current: &'a [A],
    key: impl Fn(&A) -> String,
    changed: impl Fn(&A, &A) -> bool,
) -> (Vec<&'a A>, Vec<&'a A>, Vec<(&'a A, &'a A)>) {
    let added = current.iter().filter(|c| !previous.iter().any(|p| key(p) == key(c))).collect();
    let removed = previous.iter().filter(|p| !current.iter().any(|c| key(c) == key(p))).collect();
    let ch = current
        .iter()
        .filter_map(|c| previous.iter().find(|p| key(p) == key(c)).filter(|p| changed(p, c)).map(|p| (p, c)))
        .collect();
    (added, removed, ch)
}

// ---------- built-in sources ----------

pub fn js_date_string(now: chrono::DateTime<chrono::Local>) -> String {
    now.format("%a %b %d %Y").to_string()
}

pub fn date_source() -> Source {
    date_source_at(oc_schema::id::now_ms() as i64)
}

/// `core/date` read on the session clock at `now` (epoch milliseconds): `DateTime.nowAsDate` reads the runtime's
/// `Clock`, which tests move ([`crate::compaction::Idle::advance`]).
pub fn date_source_at(now: i64) -> Source {
    let date = chrono::DateTime::from_timestamp_millis(now).map(|t| t.with_timezone(&chrono::Local)).unwrap_or_else(chrono::Local::now);
    Source::new(
        "core/date",
        Read::Value(Value::String(js_date_string(date))),
        |v| Some(format!("Today's date: {}", v.as_str()?)),
        |_, v| Some(format!("Today's date is now: {}", v.as_str()?)),
        None,
    )
}

pub fn js_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

pub fn environment_source(directory: &str, project_directory: &str, is_git: bool) -> Source {
    environment_source_at(None, directory, project_directory, is_git)
}

fn prefer_temporary(path: &str) -> String {
    format!("Prefer {path} over generic system temporary directories such as /tmp; it is pre-created and approved for external access.")
}

/// `core/temp-dir` (2.6.4, #72317): the server's temporary directory, out of the environment block so a session
/// whose cwd moves to a paired machine is told it no longer applies.
pub fn temp_dir_source(cwd: Option<&Cwd>, tmp: &str) -> Source {
    let read = if cwd.is_some_and(|c| c.machine.is_some()) { Read::Removed } else { Read::Value(Value::String(tmp.to_string())) };
    Source {
        key: "core/temp-dir".into(),
        read,
        initial: Box::new(|v| Some(prefer_temporary(v.as_str()?))),
        changed: Box::new(|_, v| Some(prefer_temporary(v.as_str()?))),
        removed: Box::new(|p| {
            Some(format!("The server temporary directory {} no longer applies while running on another machine.", p.as_str()?))
        }),
    }
}

/// A session's working directory as the model writes it (`InstructionBuiltIns.Cwd`): a path here, or `machine:/path`
/// with the machine holding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cwd {
    pub path: String,
    pub machine: Option<String>,
}

/// [`environment_source`] with the session's working directory, when it set one (2.4.5): a cwd on a paired machine
/// is a different computer, so this server's workspace, repository and platform are left out rather than claimed
/// for it.
pub fn environment_source_at(cwd: Option<&Cwd>, directory: &str, project_directory: &str, is_git: bool) -> Source {
    let lines: Vec<String> = match cwd {
        Some(Cwd { path, machine: Some(machine) }) => vec![
            format!("  Working directory: {path}"),
            format!("  Machine: {machine}"),
            format!("  Commands and relative paths run on {machine}, not on this server."),
        ],
        Some(Cwd { path, machine: None }) if path != directory => {
            vec![format!("  Working directory: {path}"), format!("  Platform: {}", js_platform())]
        }
        _ => vec![
            format!("  Working directory: {directory}"),
            format!("  Workspace root folder: {project_directory}"),
            format!("  Is directory a git repo: {}", if is_git { "yes" } else { "no" }),
            format!("  Platform: {}", js_platform()),
        ],
    };
    let env = std::iter::once("<env>".to_string()).chain(lines).chain(std::iter::once("</env>".to_string())).collect::<Vec<_>>().join("\n");
    Source::new(
        "core/environment",
        Read::Value(Value::String(env)),
        |v| Some(format!("Here is some useful information about the environment you are running in:\n{}", v.as_str()?)),
        |_, v| Some(format!("The environment you are running in is now:\n{}", v.as_str()?)),
        None,
    )
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct File {
    pub path: String,
    pub content: String,
}

fn render_files(files: &[File]) -> String {
    files.iter().map(|f| format!("Instructions from: {}\n{}", f.path, f.content)).collect::<Vec<_>>().join("\n\n")
}

/// jsdiff `createPatch(...)` body from the first `@@`, trailing whitespace trimmed.
pub fn unified_hunks(before: &str, after: &str) -> String {
    let diff = similar::TextDiff::from_lines(before, after);
    let mut out = String::new();
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        out.push_str(&hunk.to_string());
    }
    out.trim_end().to_string()
}

/// AGENTS.md discovery source; `files = None` → unavailable.
pub fn discovery_source(files: Option<Vec<File>>) -> Source {
    let read = match files {
        None => Read::Unavailable,
        Some(f) if f.is_empty() => Read::Removed,
        Some(f) => Read::Value(serde_json::to_value(f).unwrap()),
    };
    let decode = |v: &Value| serde_json::from_value::<Vec<File>>(v.clone()).ok();
    Source {
        key: "core/instructions".into(),
        read,
        initial: Box::new(move |v| decode(v).map(|f| render_files(&f))),
        changed: Box::new(move |p, c| {
            let after = decode(c)?;
            let Some(before) = decode(p) else { return Some(render_files(&after)) };
            let (added, removed, changed) =
                diff_by_key(&before, &after, |f| f.path.clone(), |a, b| a.content != b.content);
            let mut parts: Vec<String> = removed.iter().map(|f| format!("The instructions from {} no longer apply.", f.path)).collect();
            parts.extend(added.iter().map(|f| format!("New instructions apply from:\n{}", render_files(&[(*f).clone()]))));
            parts.extend(changed.iter().map(|(b, a)| {
                let diff = ["The instructions from ".to_string() + &a.path + " changed. Here's the diff:", "```diff".into(), unified_hunks(&b.content, &a.content), "```".into()].join("\n");
                let replacement = format!("The instructions changed:\n{}", render_files(&[(*a).clone()]));
                if diff.encode_utf16().count() < replacement.encode_utf16().count() { diff } else { replacement }
            }));
            // An update that renders nothing is no update (2.2.7).
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }),
        removed: Box::new(|_| Some("Previously loaded instructions no longer apply.".into())),
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
}

fn skill_entries(skills: &[&SkillSummary]) -> Vec<String> {
    skills
        .iter()
        .flat_map(|s| {
            [
                "  <skill>".to_string(),
                format!("    <id>{}</id>", s.id),
                format!("    <name>{}</name>", s.name),
                format!("    <description>{}</description>", s.description),
                "  </skill>".to_string(),
            ]
        })
        .collect()
}

fn render_skills(skills: &[SkillSummary]) -> String {
    let mut lines = vec![
        "Skills provide specialized instructions and workflows for specific tasks.".to_string(),
        "Use the skill tool to load a skill when a task matches its description.".to_string(),
        "The user may also invoke a skill directly. When that happens, its instructions appear in the conversation as a <skill_content> block, the same shape the skill tool returns. A skill that is already present this way does not need to be invoked again.".to_string(),
    ];
    if skills.is_empty() {
        lines.push("No skills are currently available.".into());
    } else {
        lines.push("<available_skills>".into());
        lines.extend(skill_entries(&skills.iter().collect::<Vec<_>>()));
        lines.push("</available_skills>".into());
    }
    lines.join("\n")
}

/// `skills` must already be filtered (not denied, has description, autoinvoke != false).
pub fn skill_source(mut skills: Vec<SkillSummary>) -> Source {
    skills.sort_by(|a, b| locale_compare(&a.id, &b.id));
    let read = if skills.is_empty() { Read::Removed } else { Read::Value(serde_json::to_value(&skills).unwrap()) };
    let decode = |v: &Value| serde_json::from_value::<Vec<SkillSummary>>(v.clone()).ok();
    Source {
        key: "core/skill-guidance".into(),
        read,
        initial: Box::new(move |v| decode(v).map(|s| render_skills(&s))),
        changed: Box::new(move |p, c| {
            let current = decode(c)?;
            let Some(previous) = decode(p) else { return Some(render_skills(&current)) };
            let (added, removed, changed) = diff_by_key(
                &previous,
                &current,
                |s| s.id.clone(),
                |a, b| a.name != b.name || a.description != b.description,
            );
            // Added, changed, and removed skills render as deltas; the full list is restated only when no entry differs.
            if added.is_empty() && changed.is_empty() && removed.is_empty() {
                return Some(format!(
                    "The available skills have changed. This list supersedes the previous available skills list.\n{}",
                    render_skills(&current)
                ));
            }
            let mut lines = Vec::new();
            if !added.is_empty() {
                lines.push("New skills are available in addition to those previously listed:".to_string());
                lines.extend(skill_entries(&added));
            }
            if !changed.is_empty() {
                lines.push(
                    "The following skills have changed. Each entry replaces the previously listed skill with the same ID:"
                        .to_string(),
                );
                lines.extend(skill_entries(&changed.iter().map(|(_, c)| *c).collect::<Vec<_>>()));
            }
            if !removed.is_empty() {
                lines.push(format!(
                    "The following skill IDs are no longer available and must not be used: {}.",
                    removed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ")
                ));
            }
            Some(lines.join("\n"))
        }),
        removed: Box::new(|_| Some("Skill guidance is no longer available. Do not use any previously listed skill.".into())),
    }
}

/// One machine in the list a tool path can name (`MachineInstructions.Entry`): `usable` (online or offline: a call says
/// when it is offline), or `needs-you` (not yet joined, or refused).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MachineEntry {
    pub name: String,
    pub availability: String,
}

const NEEDS_YOU: &str = "can't be used until someone acts on that machine or this server";
const MACHINES_REPLACED: &str = "The available machines have changed. This list supersedes the previous available machines list.";

/// `MachineInstructions` (2.4.5 `machine/instructions.ts`): the machines a tool path can name, while `machines` is on
/// and the session is on this server's own Location (`entries` sorted by name; empty otherwise, which reads
/// `removed`). Key `core/machines/v2`: the stored value went from names to entries.
pub fn machine_source(entries: Vec<MachineEntry>) -> Source {
    fn named(entries: &[MachineEntry], availability: &str) -> Vec<String> {
        entries.iter().filter(|e| e.availability == availability).map(|e| e.name.clone()).collect()
    }
    fn render(entries: &[MachineEntry]) -> String {
        let usable = named(entries, "usable");
        let blocked = named(entries, "needs-you");
        let mut lines = Vec::new();
        if !usable.is_empty() {
            lines.push(format!("Other machines are available: {}.", usable.join(", ")));
            lines.push(format!(
                "Name one in a path, as in {}:/work/file, for the read, write, edit and patch tools, and as the shell tool's workdir to run a command there. Only these listed machines can be named in paths; use the shell tool (such as ssh) for any other host. A machine path is absolute or starts with ~/ for that machine's home. grep and glob cannot search another machine; run a search command there with the shell tool instead. A machine may be offline; the tool says so when it is.",
                usable[0]
            ));
        }
        if !blocked.is_empty() {
            lines.push(format!("These machines {NEEDS_YOU}: {}.", blocked.join(", ")));
        }
        lines.join("\n")
    }
    fn entries_text(entries: &[&MachineEntry]) -> Vec<String> {
        entries.iter().map(|e| if e.availability == "usable" { e.name.clone() } else { format!("{} ({NEEDS_YOU})", e.name) }).collect()
    }
    // `Instructions.listUpdate`, except that a session that had no usable machine was never told how to name one in
    // a path, so the first usable machine restates the whole list.
    fn update(previous: &[MachineEntry], current: &[MachineEntry]) -> String {
        if named(previous, "usable").is_empty() && !named(current, "usable").is_empty() {
            return format!("{MACHINES_REPLACED}\n{}", render(current));
        }
        let (added, removed, changed) =
            diff_by_key(previous, current, |e| e.name.clone(), |a, b| a.availability != b.availability);
        if added.is_empty() && changed.is_empty() && removed.is_empty() {
            return format!("{MACHINES_REPLACED}\n{}", render(current));
        }
        let mut lines = Vec::new();
        if !added.is_empty() {
            lines.push("New machines are available in addition to those previously listed:".to_string());
            lines.extend(entries_text(&added));
        }
        if !changed.is_empty() {
            lines.push("The following machines have changed. Each entry replaces the previously listed machine with the same name:".to_string());
            lines.extend(entries_text(&changed.iter().map(|(_, c)| *c).collect::<Vec<_>>()));
        }
        if !removed.is_empty() {
            lines.push(format!(
                "The following machines are no longer available and must not be used: {}.",
                removed.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        lines.join("\n")
    }
    let decode = |v: &Value| serde_json::from_value::<Vec<MachineEntry>>(v.clone()).ok();
    let read = if entries.is_empty() { Read::Removed } else { Read::Value(serde_json::to_value(&entries).unwrap()) };
    Source {
        key: "core/machines/v2".into(),
        read,
        initial: Box::new(move |v| decode(v).map(|entries| render(&entries))),
        changed: Box::new(move |p, c| Some(update(&decode(p)?, &decode(c)?))),
        removed: Box::new(|_| Some("Other machines are no longer available. Do not use any previously listed machine.".into())),
    }
}

/// The machine entries of the machines service's list (`machines.list()`), sorted by name.
pub fn machine_entries(list: &[Value]) -> Vec<MachineEntry> {
    let mut entries: Vec<MachineEntry> = list
        .iter()
        .filter_map(|m| {
            let name = m["id"].as_str()?.to_string();
            let status = m["status"]["type"].as_str().unwrap_or_default();
            let availability = if status == "unpaired" || status == "incompatible" { "needs-you" } else { "usable" };
            Some(MachineEntry { name, availability: availability.into() })
        })
        .collect();
    entries.sort_by(|a, b| locale_compare(&a.name, &b.name));
    entries
}

/// `SessionCwdInstructions` (2.4.5 `session/cwd-instructions.ts`): the working directory's own instruction files
/// (AGENTS.md, or the CLAUDE.md that stands in for it), one or several, while a session's cwd is set and not
/// already covered by discovery. `files = None` when the directory's environment could not be read and something
/// was loaded before (`unavailable`).
pub fn cwd_source(files: Option<Vec<File>>) -> Source {
    let read = match files {
        None => Read::Unavailable,
        Some(f) if f.is_empty() => Read::Removed,
        Some(f) if f.len() == 1 => Read::Value(serde_json::to_value(&f[0]).unwrap()),
        Some(f) => Read::Value(serde_json::to_value(f).unwrap()),
    };
    fn decode(v: &Value) -> Option<Vec<File>> {
        match v {
            Value::Array(_) => serde_json::from_value(v.clone()).ok(),
            other => serde_json::from_value::<File>(other.clone()).ok().map(|f| vec![f]),
        }
    }
    Source {
        key: "core/cwd-instructions".into(),
        read,
        initial: Box::new(|v| decode(v).map(|f| render_files(&f))),
        changed: Box::new(|_, c| decode(c).map(|f| render_files(&f))),
        removed: Box::new(|_| Some("The previous working directory instructions no longer apply.".into())),
    }
}

/// `core/agent` (2.4.3 `instructions/agent.ts`): the selected agent's instructions, last so switching agents leaves the
/// sources above cached. One key for every agent, so switching between two agents with instructions is one update. Both
/// texts are stored with the value, so the unselected text can still be sent after the agent is edited or removed.
pub fn agent_source(agent: &crate::agent::Agent) -> Source {
    use crate::agent::Instructions;
    let read = match &agent.instructions {
        None => Read::Removed,
        Some(Instructions::Texts { selected, unselected }) => Read::Value(serde_json::json!({
            "id": agent.id,
            "active": selected,
            "inactive": unselected,
            "changed": selected,
        })),
        // A plugin's text often doesn't name its agent, so both texts do: models only reliably drop the right
        // instructions on leaving when they were introduced under the agent's name. The leave note says what still
        // applies, or models also drop constraints the user added while the agent was selected.
        Some(Instructions::Text(text)) => {
            let name = &agent.name;
            Read::Value(serde_json::json!({
                "id": agent.id,
                "active": format!("You are the {name} agent. Follow these instructions while you are the {name} agent:\n\n{text}"),
                "inactive": format!("You are no longer the {name} agent. Stop following the instructions you were given as the {name} agent. Keep following anything the user asked for."),
                "changed": format!("Your instructions as the {name} agent changed. These replace the previous ones:\n\n{text}"),
            }))
        }
    };
    let field = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let agent_id = agent.id.to_string();
    Source {
        key: "core/agent".into(),
        read,
        initial: Box::new(move |v| field(v, "active")),
        changed: Box::new(move |p, c| {
            if field(p, "id") != field(c, "id") {
                return Some(format!("{}\n\n{}", field(p, "inactive")?, field(c, "active")?));
            }
            if field(p, "active") == field(c, "active") {
                return None;
            }
            field(c, "changed")
        }),
        // An agent can lose its instructions while still selected, such as when config defines it without the plugin
        // that adds them. It hasn't been left, so the model isn't told it has (2.6.4, #69617).
        removed: Box::new(move |p| if field(p, "id").as_deref() == Some(agent_id.as_str()) { None } else { field(p, "inactive") }),
    }
}

fn js_stringify_pretty(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap(),
    }
}

/// Session context entry source `api/{key}`; `value = None` is a tombstone.
pub fn entry_source(key: &str, value: Option<Value>) -> Source {
    let k = key.to_string();
    let (k1, k2, k3) = (k.clone(), k.clone(), k.clone());
    Source {
        key: format!("api/{key}"),
        read: match value {
            Some(v) => Read::Value(v),
            None => Read::Removed,
        },
        initial: Box::new(move |v| Some(format!("<context key=\"{k1}\">\n{}\n</context>", js_stringify_pretty(v)))),
        changed: Box::new(move |_, v| {
            Some(format!(
                "The context under \"{k2}\" changed and supersedes the previous value:\n<context key=\"{k2}\">\n{}\n</context>",
                js_stringify_pretty(v)
            ))
        }),
        removed: Box::new(move |_| Some(format!("The context under \"{k3}\" no longer applies. Disregard it."))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_sorted() {
        let v = serde_json::json!({"b": 1, "a": [true, null, "x"], "B": 2.5});
        assert_eq!(canonical(&v), r#"{"B":2.5,"a":[true,null,"x"],"b":1}"#);
    }
    /// 2.2.7 `renderUpdate`: an AGENTS.md update that renders nothing (same files and contents) is no update.
    #[test]
    fn an_instruction_update_that_renders_nothing_is_none() {
        let files = vec![File { path: "/p/AGENTS.md".into(), content: "Be nice.".into() }];
        let source = discovery_source(Some(files.clone()));
        let value = serde_json::to_value(&files).unwrap();
        assert_eq!((source.changed)(&value, &value), None);
        let changed = serde_json::to_value(vec![File { path: "/p/AGENTS.md".into(), content: "Be kind.".into() }]).unwrap();
        assert!((source.changed)(&value, &changed).is_some());
    }

    // skill/instructions.test.ts "renders only the changed skill when a description changes"
    #[test]
    fn renders_only_the_changed_skill_when_a_description_changes() {
        let skill = |description: &str| SkillSummary { id: "effect".into(), name: "Effect".into(), description: description.into() };
        let value = |d: &str| serde_json::to_value(vec![skill(d)]).unwrap();
        let source = skill_source(vec![skill("Build applications with Effect")]);
        assert_eq!(
            (source.changed)(&value("Build applications with Effect"), &value("Build applications with Effect v4")).unwrap(),
            [
                "The following skills have changed. Each entry replaces the previously listed skill with the same ID:",
                "  <skill>",
                "    <id>effect</id>",
                "    <name>Effect</name>",
                "    <description>Build applications with Effect v4</description>",
                "  </skill>",
            ]
            .join("\n")
        );
    }
    const NAME_ONE: &str = "Name one in a path, as in {}:/work/file, for the read, write, edit and patch tools, and as the shell tool's workdir to run a command there. Only these listed machines can be named in paths; use the shell tool (such as ssh) for any other host. A machine path is absolute or starts with ~/ for that machine's home. grep and glob cannot search another machine; run a search command there with the shell tool instead. A machine may be offline; the tool says so when it is.";

    fn machine_list(entries: &[(&str, &str)]) -> Vec<MachineEntry> {
        let list: Vec<Value> = entries.iter().map(|(id, status)| serde_json::json!({ "id": id, "status": { "type": status } })).collect();
        machine_entries(&list)
    }

    fn rendered(source: &Source) -> Option<(Value, String)> {
        let Read::Value(value) = &source.read else { return None };
        Some((value.clone(), (source.initial)(value).unwrap()))
    }

    // machine-instructions.test.ts (2.4.5): nothing while the flag is off or there are no machines (the source reads
    // `removed`), the machines sorted with the first in the example path, deltas as they come and go, and the first
    // usable machine restating the list.
    #[test]
    fn machine_instructions_name_the_machines_and_announce_changes() {
        use serde_json::json;
        let off = machine_source(Vec::new());
        assert_eq!(off.key, "core/machines/v2");
        assert!(matches!(off.read, Read::Removed));
        let fresh = diff(&[machine_source(Vec::new())], None).unwrap();
        assert!(fresh.delta.is_empty() && fresh.blobs.is_empty());

        let (value, text) = rendered(&machine_source(machine_list(&[("pro", "offline"), ("box", "online")]))).unwrap();
        assert_eq!(value, json!([{ "name": "box", "availability": "usable" }, { "name": "pro", "availability": "usable" }]));
        assert_eq!(text, format!("Other machines are available: box, pro.\n{}", NAME_ONE.replace("{}", "box")));

        let gpu = rendered(&machine_source(machine_list(&[("gpu", "offline")]))).unwrap().0;
        let both = rendered(&machine_source(machine_list(&[("gpu", "offline"), ("pro", "offline")]))).unwrap().0;
        let source = machine_source(Vec::new());
        assert_eq!((source.changed)(&gpu, &both).unwrap(), "New machines are available in addition to those previously listed:\npro");
        let pro = rendered(&machine_source(machine_list(&[("pro", "offline")]))).unwrap().0;
        assert_eq!((source.changed)(&both, &pro).unwrap(), "The following machines are no longer available and must not be used: gpu.");
        let stored: Map<String, Value> = [("core/machines/v2".to_string(), pro.clone())].into_iter().collect();
        assert_eq!(
            render_update(&[source], &stored, &[("core/machines/v2".to_string(), None)]),
            "Other machines are no longer available. Do not use any previously listed machine."
        );

        // Waiting machines need someone; the first usable one restates the list.
        let (waiting, text) = rendered(&machine_source(machine_list(&[("pro", "unpaired"), ("gpu", "incompatible")]))).unwrap();
        assert_eq!(text, "These machines can't be used until someone acts on that machine or this server: gpu, pro.");
        let joined = rendered(&machine_source(machine_list(&[("pro", "unpaired"), ("gpu", "online")]))).unwrap().0;
        let source = machine_source(Vec::new());
        assert_eq!(
            (source.changed)(&waiting, &joined).unwrap(),
            [
                "The available machines have changed. This list supersedes the previous available machines list.",
                "Other machines are available: gpu.",
                &NAME_ONE.replace("{}", "gpu"),
                "These machines can't be used until someone acts on that machine or this server: pro.",
            ]
            .join("\n")
        );
        // An online machine going offline is the same entry: the value does not change.
        let offline = rendered(&machine_source(machine_list(&[("pro", "unpaired"), ("gpu", "offline")]))).unwrap().0;
        assert_eq!(hash(&joined), hash(&offline));
        // A machine that starts to need someone is a changed entry.
        let refused = rendered(&machine_source(machine_list(&[("pro", "unpaired"), ("gpu", "incompatible"), ("box", "online")]))).unwrap().0;
        let before = rendered(&machine_source(machine_list(&[("pro", "unpaired"), ("gpu", "online"), ("box", "online")]))).unwrap().0;
        assert_eq!(
            (source.changed)(&before, &refused).unwrap(),
            "The following machines have changed. Each entry replaces the previously listed machine with the same name:\ngpu (can't be used until someone acts on that machine or this server)"
        );
    }

    // session-cwd-instructions.test.ts: one file is stored as itself, several as a list; the removal text.
    #[test]
    fn cwd_instructions_render_the_directory_files() {
        let file = |path: &str, content: &str| File { path: path.into(), content: content.into() };
        let one = cwd_source(Some(vec![file("gpu:/work/AGENTS.md", "Remote")]));
        assert_eq!(one.key, "core/cwd-instructions");
        let (value, text) = rendered(&one).unwrap();
        assert_eq!(value, serde_json::json!({ "path": "gpu:/work/AGENTS.md", "content": "Remote" }));
        assert_eq!(text, "Instructions from: gpu:/work/AGENTS.md\nRemote");
        let two = cwd_source(Some(vec![file("/a/AGENTS.md", "A"), file("/AGENTS.md", "B")]));
        let (value, text) = rendered(&two).unwrap();
        assert!(value.is_array());
        assert_eq!(text, "Instructions from: /a/AGENTS.md\nA\n\nInstructions from: /AGENTS.md\nB");
        assert_eq!((two.changed)(&Value::Null, &value).unwrap(), text);
        assert!(matches!(cwd_source(Some(Vec::new())).read, Read::Removed));
        assert!(matches!(cwd_source(None).read, Read::Unavailable));
        assert_eq!((one.removed)(&Value::Null).unwrap(), "The previous working directory instructions no longer apply.");
    }

    // builtins.test.ts (2.4.5, 2.6.4): the environment block for a cwd on this server and on a paired machine; the
    // temporary directory is its own source (#72317).
    #[test]
    fn the_environment_block_follows_the_session_cwd() {
        let block = |cwd: Option<Cwd>| {
            let source = environment_source_at(cwd.as_ref(), "/work", "/work", true);
            rendered(&source).unwrap().1
        };
        let full = block(None);
        assert_eq!(
            full,
            format!("Here is some useful information about the environment you are running in:\n<env>\n  Working directory: /work\n  Workspace root folder: /work\n  Is directory a git repo: yes\n  Platform: {}\n</env>", js_platform())
        );
        assert_eq!(block(Some(Cwd { path: "/work".into(), machine: None })), full);
        assert_eq!(
            block(Some(Cwd { path: "/elsewhere".into(), machine: None })),
            format!("Here is some useful information about the environment you are running in:\n<env>\n  Working directory: /elsewhere\n  Platform: {}\n</env>", js_platform())
        );
        assert_eq!(
            block(Some(Cwd { path: "gpu:/srv".into(), machine: Some("gpu".into()) })),
            "Here is some useful information about the environment you are running in:\n<env>\n  Working directory: gpu:/srv\n  Machine: gpu\n  Commands and relative paths run on gpu, not on this server.\n</env>"
        );
        let local = temp_dir_source(None, "/tmp/oc");
        let (value, text) = rendered(&local).unwrap();
        assert_eq!(value, Value::String("/tmp/oc".into()));
        assert_eq!(
            text,
            "Prefer /tmp/oc over generic system temporary directories such as /tmp; it is pre-created and approved for external access."
        );
        let elsewhere = Cwd { path: "/elsewhere".into(), machine: None };
        assert!(rendered(&temp_dir_source(Some(&elsewhere), "/tmp/oc")).is_some());
    }

    // builtins.test.ts (2.6.4) "omits and removes the server temporary directory when running on a paired machine".
    #[test]
    fn the_temporary_directory_is_removed_on_a_paired_machine() {
        let gpu = Cwd { path: "gpu:/work/app".into(), machine: Some("gpu".into()) };
        let remote = temp_dir_source(Some(&gpu), "/tmp/oc");
        assert!(matches!(remote.read, Read::Removed));
        assert!(diff(&[temp_dir_source(Some(&gpu), "/tmp/oc")], None).unwrap().delta.is_empty());
        let local = temp_dir_source(None, "/tmp/oc");
        let value = Value::String("/tmp/oc".into());
        assert_eq!(
            (remote.removed)(&value).unwrap(),
            "The server temporary directory /tmp/oc no longer applies while running on another machine."
        );
        let stored: Map<String, Value> = [("core/temp-dir".to_string(), value.clone())].into_iter().collect();
        assert_eq!(
            render_update(&[remote], &stored, &[("core/temp-dir".to_string(), None)]),
            "The server temporary directory /tmp/oc no longer applies while running on another machine."
        );
        assert_eq!(
            render_update(&[local], &Map::new(), &[("core/temp-dir".to_string(), Some(value))]),
            "Prefer /tmp/oc over generic system temporary directories such as /tmp; it is pre-created and approved for external access."
        );
    }

    // mcp-instructions.test.ts "lists Code Mode servers as direct tools when the agent cannot use execute".
    #[test]
    fn mcp_servers_are_direct_when_execute_is_denied() {
        let tool = |server: &str, name: &str| oc_mcp::types::Tool {
            server: server.into(),
            name: name.into(),
            description: None,
            input_schema: None,
            output_schema: None,
            codemode: None,
            raw: Map::new(),
        };
        let tools = vec![tool("alpha", "lookup")];
        let instructions = vec![("alpha".to_string(), "Alpha instructions".to_string())];
        let deny = |action: &str| oc_schema::PermissionRule {
            action: action.into(),
            resource: "*".into(),
            effect: oc_schema::Effect::Deny,
        };
        let allowed = mcp_summaries(instructions.clone(), &tools, &[]);
        assert!(allowed[0].codemode);
        let direct = mcp_summaries(instructions.clone(), &tools, &[deny("execute")]);
        assert_eq!(direct.len(), 1);
        assert!(!direct[0].codemode);
        let source = mcp_source(direct);
        let Read::Value(value) = &source.read else { panic!("expected instructions") };
        assert_eq!(
            (source.initial)(value).unwrap(),
            ["<mcp_instructions>", "  <server name=\"alpha\">", "    Alpha instructions", "  </server>", "</mcp_instructions>"]
                .join("\n")
        );
        let hidden = tools[0].prefixed_name();
        assert!(mcp_summaries(instructions, &tools, &[deny("execute"), deny(&hidden)]).is_empty());
    }
    /// session-runner.test.ts "agent instructions" (2.4.3, #63669): the `core/agent` source's texts.
    #[test]
    fn agent_instructions_render_by_selection() {
        use crate::agent::{Agent, Instructions};
        let agent = |id: &str, name: &str, instructions: Option<Instructions>| Agent {
            name: name.into(),
            instructions,
            ..Agent::default_for(id)
        };
        let value = |a: &Agent| match agent_source(a).read {
            Read::Value(v) => v,
            _ => panic!("expected a value"),
        };
        let plan = agent("plan", "Plan", Some(Instructions::Text("Plan rules".into())));
        let source = agent_source(&plan);
        assert_eq!(source.key, "core/agent");
        let entered = "You are the Plan agent. Follow these instructions while you are the Plan agent:\n\nPlan rules";
        let left = "You are no longer the Plan agent. Stop following the instructions you were given as the Plan agent. Keep following anything the user asked for.";
        assert_eq!((source.initial)(&value(&plan)).unwrap(), entered);
        let build = agent_source(&agent("build", "Build", None));
        assert!(matches!(build.read, Read::Removed));
        assert_eq!((build.removed)(&value(&plan)).unwrap(), left);
        // session-runner.test.ts (2.6.4, #69617) "does not tell the model it left an agent that is still selected":
        // the plan agent losing its instructions while selected sends nothing.
        let bare_plan = agent_source(&agent("plan", "Plan", None));
        assert!(matches!(bare_plan.read, Read::Removed));
        assert_eq!((bare_plan.removed)(&value(&plan)), None);
        // The same agent's text unchanged is no update; a changed one replaces it.
        assert_eq!((source.changed)(&value(&plan), &value(&plan)), None);
        let edited = agent("plan", "Plan", Some(Instructions::Text("New plan rules".into())));
        assert_eq!(
            (source.changed)(&value(&plan), &value(&edited)).unwrap(),
            "Your instructions as the Plan agent changed. These replace the previous ones:\n\nNew plan rules"
        );
        // Switching between two agents with instructions is one update.
        let orchestrator = agent("orchestrator", "Orchestrator", Some(Instructions::Text("Orchestrator rules".into())));
        let switched = (source.changed)(&value(&plan), &value(&orchestrator)).unwrap();
        assert!(switched.starts_with(&format!("{left}\n\nYou are the Orchestrator agent.")) && switched.ends_with("Orchestrator rules"));
        // An agent's own texts are sent as written; editing only the unselected one sends nothing.
        let own = |unselected: &str| {
            agent("plan", "Plan", Some(Instructions::Texts { selected: "Plan rules".into(), unselected: unselected.into() }))
        };
        assert_eq!((source.initial)(&value(&own("Left Plan mode"))).unwrap(), "Plan rules");
        assert_eq!((source.changed)(&value(&own("Left Plan mode")), &value(&own("You have left Plan mode"))), None);
        assert_eq!((build.removed)(&value(&own("You have left Plan mode"))).unwrap(), "You have left Plan mode");
    }

    #[test]
    fn date_format() {
        use chrono::TimeZone;
        let d = chrono::Local.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap();
        assert_eq!(js_date_string(d), "Mon Oct 05 2026");
    }
}

/// The MCP servers whose instructions this session sees (`McpInstructions.load`): a server is listed when the
/// session can reach at least one of its tools. Without `execute`, Code Mode server tools are exposed directly, so
/// such a server is listed as a direct one.
pub fn mcp_summaries(
    instructions: Vec<(String, String)>,
    tools: &[oc_mcp::types::Tool],
    permissions: &[oc_schema::PermissionRule],
) -> Vec<oc_mcp::naming::InstructionSummary> {
    use oc_tools::policy::is_action_denied;
    let can_execute = !is_action_denied("execute", permissions);
    instructions
        .into_iter()
        .filter_map(|(server, text)| {
            let owned: Vec<_> = tools.iter().filter(|t| t.server == server).collect();
            let codemode = can_execute && owned.first().is_none_or(|t| t.codemode != Some(false));
            let visible = owned.iter().any(|t| !is_action_denied(&t.prefixed_name(), permissions));
            visible.then_some(oc_mcp::naming::InstructionSummary { server, instructions: text, codemode })
        })
        .collect()
}

/// `core/mcp-guidance` (`core/mcp/instructions.ts`).
pub fn mcp_source(mut servers: Vec<oc_mcp::naming::InstructionSummary>) -> Source {
    servers.sort_by(|a, b| locale_compare(&a.server, &b.server));
    #[derive(serde::Serialize, serde::Deserialize)]
    struct S {
        server: String,
        instructions: String,
        codemode: bool,
    }
    let to = |v: &Value| -> Option<Vec<oc_mcp::naming::InstructionSummary>> {
        let items: Vec<S> = serde_json::from_value(v.clone()).ok()?;
        Some(items.into_iter().map(|s| oc_mcp::naming::InstructionSummary { server: s.server, instructions: s.instructions, codemode: s.codemode }).collect())
    };
    let read = if servers.is_empty() {
        Read::Removed
    } else {
        Read::Value(serde_json::to_value(servers.iter().map(|s| S { server: s.server.clone(), instructions: s.instructions.clone(), codemode: s.codemode }).collect::<Vec<_>>()).unwrap())
    };
    Source {
        key: "core/mcp-guidance".into(),
        read,
        initial: Box::new(move |v| to(v).map(|s| oc_mcp::naming::render_instructions(&s))),
        changed: Box::new(move |p, c| {
            let cur = to(c)?;
            Some(match to(p) {
                Some(prev) => oc_mcp::naming::render_instructions_update(&prev, &cur),
                None => oc_mcp::naming::render_instructions(&cur),
            })
        }),
        removed: Box::new(|_| Some("MCP server instructions are no longer available.".into())),
    }
}
