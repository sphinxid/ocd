//! Bucket rules of the context usage routes (`core/session/context-usage-classify.ts`, 2.4.6 #68429).

use oc_schema::Message;
use serde_json::Value;

/// The global locations an instruction file can come from (`Global.Service`'s `home` and `config`).
#[derive(Debug, Clone, Default)]
pub struct GlobalPaths {
    pub home: String,
    pub config: String,
}

const FILE_INNER: &[&str] = &["read", "edit", "write", "grep", "glob", "ls"];
const SHELL_TOOLS: &[&str] = &["shell", "bash"];

/// JavaScript's `\s` (and what `String.prototype.trim` removes).
pub(crate) fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// The UTF-16 length of a string (`String.prototype.length`).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, max)` over UTF-16 units. A surrogate pair the cut would split is left out.
pub(crate) fn js_slice(s: &str, max: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &s[..i];
        }
    }
    s
}

/// `s.replace(/\s+/g, " ").trim().slice(0, max)`.
pub(crate) fn compact(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if js_space(c) {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    js_slice(&out, max).to_string()
}

/// `estimateTokens`: chars over chars-per-token, rounded (4.0 for prose; 3.5 for dense code, schemas or tool I/O).
pub fn estimate_tokens(chars: usize, cpt: f64) -> i64 {
    if chars == 0 {
        return 0;
    }
    js_round(chars as f64 / cpt)
}

/// `Math.round`: halves round up.
pub(crate) fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// `promptCharsPerToken`
pub fn prompt_chars_per_token(source: &str) -> f64 {
    if source == "core/codemode" || source.starts_with("tool/") || source.starts_with("api/") {
        3.5
    } else {
        4.0
    }
}

fn norm(s: &str) -> String {
    s.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// `isGlobalAgentsPath`: a file under the global config directory, or under a dot directory of the home directory.
pub fn is_global_agents_path(path: &str, paths: &GlobalPaths) -> bool {
    let n = norm(path);
    let cfg = norm(&paths.config);
    if !cfg.is_empty() && n.starts_with(&format!("{cfg}/")) {
        return true;
    }
    let home = norm(&paths.home);
    !home.is_empty() && n.starts_with(&format!("{home}/."))
}

/// `bucketForSource` (`SOURCE_BUCKET`, else `baseline`).
pub fn bucket_for_source(key: &str) -> &'static str {
    match key {
        "core/codemode" | "core/codemode-agents" => "cm_catalog",
        "core/mcp-guidance" => "mcp",
        "core/skill-guidance" => "skills",
        "core/instructions" | "core/cwd-instructions" => "agents_local",
        _ => "baseline",
    }
}

fn str_of<'a>(v: Option<&'a Value>) -> &'a str {
    v.and_then(Value::as_str).unwrap_or("")
}

/// A tool call's bucket and label (`classifyToolCall`). `is_cm` marks Code Mode work, whose calls and results are
/// counted separately.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolClass {
    pub cat: &'static str,
    pub label: String,
    pub is_cm: bool,
}

pub fn classify_tool_call(name: &str, input: Option<&Value>, metadata: Option<&Value>) -> ToolClass {
    let inp = input.and_then(Value::as_object);
    if name == "execute" {
        let calls: &[Value] = metadata
            .and_then(Value::as_object)
            .and_then(|m| m.get("toolCalls"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (mut files, mut shell, mut other) = (false, false, false);
        let (mut path, mut cmd, mut tool) = (String::new(), String::new(), String::new());
        for c in calls {
            let Some(c) = c.as_object() else { continue };
            let inner = str_of(c.get("tool"));
            if tool.is_empty() && !inner.is_empty() {
                tool = inner.to_string();
            }
            let ci = c.get("input").and_then(Value::as_object);
            if path.is_empty() {
                path = str_of(ci.and_then(|i| i.get("path"))).to_string();
            }
            if cmd.is_empty() {
                cmd = str_of(ci.and_then(|i| i.get("command"))).to_string();
            }
            if FILE_INNER.contains(&inner) {
                files = true;
            } else if SHELL_TOOLS.contains(&inner) {
                shell = true;
            } else {
                other = true;
            }
        }
        let kinds = [files, shell, other].iter().filter(|k| **k).count();
        if kinds == 1 && files {
            return ToolClass { cat: "files", label: if path.is_empty() { "execute".into() } else { path }, is_cm: false };
        }
        if kinds == 1 && shell {
            let label = compact(&cmd, 48);
            return ToolClass { cat: "shell", label: if label.is_empty() { "shell".into() } else { label }, is_cm: false };
        }
        let label = if tool.is_empty() { "execute".to_string() } else { format!("execute ({tool})") };
        return ToolClass { cat: "codemode", label, is_cm: true };
    }
    let field = |key: &str| str_of(inp.and_then(|i| i.get(key)));
    if name == "skill" {
        let id = field("id");
        return ToolClass { cat: "skills", label: if id.is_empty() { "skill".into() } else { id.into() }, is_cm: false };
    }
    if name == "subagent" || name == "task" {
        let label = compact(field("description"), 48);
        return ToolClass { cat: "agents", label: if label.is_empty() { name.into() } else { label }, is_cm: false };
    }
    if FILE_INNER.contains(&name) || name == "list" {
        let label = [field("path"), field("filePath"), field("pattern")].into_iter().find(|s| !s.is_empty()).unwrap_or(name);
        return ToolClass { cat: "files", label: label.into(), is_cm: false };
    }
    if SHELL_TOOLS.contains(&name) {
        let label = compact(field("command"), 48);
        return ToolClass { cat: "shell", label: if label.is_empty() { "shell".into() } else { label }, is_cm: false };
    }
    ToolClass { cat: "codemode", label: name.into(), is_cm: true }
}

/// One counted slice of a stored message.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    pub cat: &'static str,
    pub label: String,
    pub chars: usize,
    pub est: i64,
    /// For a system update: the instruction source it came from ("" when none).
    pub source: String,
}

/// Splits `text` before each `\n\nInstructions from: ` (`text.split(/\n\n(?=Instructions from: )/)`).
pub(crate) fn split_instruction_blocks(text: &str) -> Vec<&str> {
    const SEP: &str = "\n\nInstructions from: ";
    let mut out = Vec::new();
    let mut start = 0;
    let mut from = 0;
    while let Some(i) = text[from..].find(SEP) {
        let at = from + i;
        out.push(&text[start..at]);
        start = at + 2;
        from = start;
    }
    out.push(&text[start..]);
    out
}

/// `classifySynthetic`: instruction files a read loaded go to `agents_global` or `agents_local` by path; other
/// synthetic messages by their `metadata.source`.
pub fn classify_synthetic(message: &Message, paths: &GlobalPaths) -> Vec<Slice> {
    let Message::Synthetic { text, description, metadata, .. } = message else { return vec![] };
    let instr = metadata.as_ref().and_then(|m| m.get("instruction")).and_then(Value::as_object);
    let files: Vec<&str> = instr
        .and_then(|i| i.get("paths"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let len = js_len(text);
    if !files.is_empty() {
        let blocks = if files.len() > 1 { split_instruction_blocks(text) } else { vec![text.as_str()] };
        let share = 1.max(js_round(len as f64 / files.len() as f64)) as usize;
        return files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                let cat = if is_global_agents_path(file, paths) { "agents_global" } else { "agents_local" };
                let chars = if blocks.len() == files.len() { js_len(blocks[i]) } else { share };
                Slice { cat, label: file.to_string(), chars, est: 1.max(estimate_tokens(chars, 4.0)), source: String::new() }
            })
            .collect();
    }
    let src = str_of(metadata.as_ref().and_then(|m| m.get("source")));
    let hit: Option<(&'static str, f64)> = match src {
        "subagent" => Some(("agents", 4.0)),
        "codemode" => Some(("codemode", 3.5)),
        "shell" => Some(("shell", 3.5)),
        _ => None,
    };
    let cat = hit.map_or("notices", |h| h.0);
    let label = match description.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => d.to_string(),
        None if hit.is_some() => src.to_string(),
        None if !src.is_empty() => format!("{src} notice"),
        None => "notice".to_string(),
    };
    vec![Slice { cat, label, chars: len, est: estimate_tokens(len, hit.map_or(4.0, |h| h.1)), source: String::new() }]
}

/// `routeSystemUpdate`: a durable `<system-update>` notice goes to the bucket of its first
/// `metadata.instructionSources` entry, else `notices`.
pub fn route_system_update(message: &Message) -> Vec<Slice> {
    let Message::System { text, metadata, .. } = message else { return vec![] };
    if text.is_empty() {
        return vec![];
    }
    let source = metadata
        .as_ref()
        .and_then(|m| m.get("instructionSources"))
        .and_then(Value::as_array)
        .and_then(|a| a.iter().filter_map(Value::as_str).find(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();
    let cat = if source.is_empty() { "notices" } else { bucket_for_source(&source) };
    let chars = js_len(text);
    let est = 1.max(estimate_tokens(chars, prompt_chars_per_token(&source)));
    vec![Slice { cat, label: String::new(), chars, est, source }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rounds_like_javascript() {
        assert_eq!(estimate_tokens(0, 4.0), 0);
        assert_eq!(estimate_tokens(2, 4.0), 1);
        assert_eq!(estimate_tokens(6, 4.0), 2);
        assert_eq!(estimate_tokens(7, 3.5), 2);
        assert_eq!(estimate_tokens(10, 4.0), 3);
    }

    #[test]
    fn compacts_whitespace_and_slices_utf16() {
        assert_eq!(compact("  a \n\t b  ", 56), "a b");
        assert_eq!(compact("😀😀", 3), "😀");
        assert_eq!(js_slice("ab😀", 3), "ab");
    }

    #[test]
    fn global_agents_paths() {
        let p = GlobalPaths { home: "/home/dev".into(), config: "/home/dev/.config/opencode".into() };
        assert!(is_global_agents_path("/home/dev/.config/opencode/AGENTS.md", &p));
        assert!(is_global_agents_path("/home/dev/.claude/CLAUDE.md", &p));
        assert!(!is_global_agents_path("/project/AGENTS.md", &p));
        assert!(!is_global_agents_path("/home/dev/project/AGENTS.md", &p));
        assert!(is_global_agents_path("C:\\Users\\Dev\\.config\\opencode\\AGENTS.md", &GlobalPaths { home: "C:\\Users\\dev".into(), config: "C:\\Users\\dev\\.config\\opencode".into() }));
    }

    #[test]
    fn classifies_tool_calls() {
        let meta = json!({"toolCalls": [{"tool": "read", "input": {"path": "a.ts"}}, {"tool": "grep", "input": {}}]});
        assert_eq!(classify_tool_call("execute", None, Some(&meta)), ToolClass { cat: "files", label: "a.ts".into(), is_cm: false });
        let meta = json!({"toolCalls": [{"tool": "shell", "input": {"command": "ls   -la"}}]});
        assert_eq!(classify_tool_call("execute", None, Some(&meta)), ToolClass { cat: "shell", label: "ls -la".into(), is_cm: false });
        let meta = json!({"toolCalls": [{"tool": "custom.ping", "input": {}}, {"tool": "read"}]});
        assert_eq!(classify_tool_call("execute", None, Some(&meta)), ToolClass { cat: "codemode", label: "execute (custom.ping)".into(), is_cm: true });
        assert_eq!(classify_tool_call("execute", None, None).label, "execute");
        assert_eq!(classify_tool_call("skill", Some(&json!({"id": "audit"})), None).cat, "skills");
        assert_eq!(classify_tool_call("task", Some(&json!({})), None).label, "task");
        assert_eq!(classify_tool_call("list", Some(&json!({"pattern": "*.rs"})), None).label, "*.rs");
        assert_eq!(classify_tool_call("bash", Some(&json!({"command": "echo hi"})), None).cat, "shell");
        assert_eq!(classify_tool_call("websearch", None, None), ToolClass { cat: "codemode", label: "websearch".into(), is_cm: true });
    }

    #[test]
    fn splits_instruction_blocks() {
        let text = "Instructions from: /a\nA\n\nInstructions from: /b\nB\n\nmore";
        assert_eq!(split_instruction_blocks(text), vec!["Instructions from: /a\nA", "Instructions from: /b\nB\n\nmore"]);
    }

    #[test]
    fn routes_system_updates_by_first_source() {
        let m = Message::System {
            id: "msg_sys1".into(),
            metadata: json!({"instructionSources": ["core/mcp-guidance"]}).as_object().cloned(),
            time: Default::default(),
            text: "<system-update>x</system-update>".into(),
            description: None,
        };
        let spans = route_system_update(&m);
        assert_eq!(spans[0].cat, "mcp");
        assert_eq!(spans[0].source, "core/mcp-guidance");
    }
}
