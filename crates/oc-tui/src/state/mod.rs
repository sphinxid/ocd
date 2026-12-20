//! TUI-local persistent state, file-compatible with upstream (spec §7.3):
//! `<state>/model.json`, `session.json`, `prompt-history.jsonl`, `prompt-stash.jsonl`,
//! `frecency.jsonl`, and the keyed store `<state>/<channel>/tui/<key>.json`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

pub mod prompt_media;

pub const MAX_HISTORY: usize = 50;
pub const MAX_STASH: usize = 50;
pub const MAX_FRECENCY: usize = 1000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PastedSource {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PastedText {
    pub text: String,
    pub source: PastedSource,
}

/// `expandPastedTextPlaceholders` (`src/prompt/part.ts`): put each pasted text back in place of its
/// `[Pasted ~N lines]` placeholder, in document order, matching literally from where the previous one ended.
pub fn expand_pasted_text_placeholders(text: &str, pasted: &[PastedText]) -> String {
    let mut parts: Vec<&PastedText> = pasted.iter().collect();
    // `toSorted` is stable.
    parts.sort_by(|a, b| a.source.start.partial_cmp(&b.source.start).unwrap_or(std::cmp::Ordering::Equal));
    let mut cursor = 0;
    let mut result = String::new();
    for part in parts {
        let Some(found) = text[cursor..].find(&part.source.text) else { continue };
        let index = cursor + found;
        result.push_str(&text[cursor..index]);
        result.push_str(&part.text);
        cursor = index + part.source.text.len();
    }
    result.push_str(&text[cursor..]);
    result
}

/// `PromptInfo` (`src/prompt/history.tsx`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptInfo {
    pub text: String,
    #[serde(default)]
    pub files: Vec<Value>,
    #[serde(default)]
    pub agents: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<Value>>,
    pub pasted: Vec<PastedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl PromptInfo {
    pub fn empty() -> PromptInfo {
        PromptInfo { skills: Some(vec![]), ..Default::default() }
    }
    pub fn parse(v: &Value) -> Option<PromptInfo> {
        if !v.get("text").is_some_and(|t| t.is_string()) || !v.get("pasted").is_some_and(|p| p.is_array()) {
            return None;
        }
        let mut prompt: PromptInfo = serde_json::from_value(v.clone()).ok()?;
        // Every TUI on this machine shares these files, whatever server it talks to, so a server's file keeps where it
        // came from, unknown ("") for an entry written before that was recorded (2.4.6).
        for f in prompt.files.iter_mut().filter(|f| is_server_file(f)) {
            if f.get("server").is_none_or(|s| s.is_null()) {
                f["server"] = json!("");
            }
        }
        Some(prompt)
    }

    /// `persistablePrompt`: a server's own file keeps the server it came from, `server` unless it was recalled from
    /// another, and an image given as bytes is kept as a file under `state` (2.5.1, [`prompt_media`]).
    pub fn persistable(mut self, state: Option<&Path>, server: &str) -> PromptInfo {
        self.files = prompt_media::persistable_files(std::mem::take(&mut self.files), state, server);
        self
    }
}

/// `isServerFile`: a `file:` uri without a local path or an `@` mention, a file the server read from its own machine.
pub fn is_server_file(file: &Value) -> bool {
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(_) => true,
    };
    file.get("uri").and_then(|u| u.as_str()).is_some_and(|u| u.starts_with("file:"))
        && !truthy(file.get("path"))
        && !file.pointer("/mention/text").and_then(|t| t.as_str()).is_some_and(|t| t.starts_with('@'))
}

/// `promptServer`: the identity history and the stash record a server's files under, its URL's origin, or "" when
/// it has none.
pub fn prompt_server(url: &str) -> String {
    url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// Where history and the stash keep the images (and, with `rich_media`, videos) they were given as bytes
/// (`promptMediaDirectory`).
pub fn prompt_media_directory(state: &Path) -> PathBuf {
    state.join("prompt-media")
}

fn read_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .split('\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Writes to one path run one at a time, in call order: an append made during a rewrite would otherwise go to the
/// file the rename replaces, and be lost (`serialized` in `util/persistence.ts`).
fn serialized<R>(path: &Path, write: impl FnOnce() -> R) -> R {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(path.to_path_buf()).or_default().clone()
    };
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    write()
}

/// `writeText`: written to a temporary file and renamed into place, so a reader sees the old or the new content,
/// never part of it.
pub fn write_text(path: &Path, content: &str) -> std::io::Result<()> {
    serialized(path, || {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{}.{}.tmp", std::process::id(), uuid_like()));
        let temporary = PathBuf::from(name);
        let result = std::fs::write(&temporary, content).and_then(|_| replace(&temporary, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    })
}

/// A random UUID-shaped name part, as `crypto.randomUUID()` gives.
fn uuid_like() -> String {
    let b: [u8; 16] = rand::random();
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Windows refuses to rename onto a file that is open, as it briefly is while another TUI reloads it: retry a few
/// times (`replace` in `util/persistence.ts`).
fn replace(source: &Path, target: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(source, target) {
            Err(e) if attempt < 20 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

fn write_lines<T: Serialize>(path: &Path, items: &[T]) {
    let mut text = String::new();
    for i in items {
        text.push_str(&serde_json::to_string(i).unwrap_or_default());
        text.push('\n');
    }
    let _ = write_text(path, &text);
}

/// `appendText`: serialized with the rewrites of the same path.
pub fn append_text(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    serialized(path, || {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(content.as_bytes())
    })
}

fn append_line<T: Serialize>(path: &Path, item: &T) {
    let _ = append_text(path, &format!("{}\n", serde_json::to_string(item).unwrap_or_default()));
}

/// Prompt history (`prompt-history.jsonl`) and this prompt's place in it. 2.3.0 (#63262): browsing keeps the
/// live draft, so Down past the newest entry brings it back.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub path: Option<PathBuf>,
    /// The origin of the server this TUI talks to (`promptServer(client.url)`), recorded on its files.
    pub server: String,
    pub entries: Vec<PromptInfo>,
    pub index: isize,
    /// The prompt as it was when browsing started (text, mode, pastes, files).
    pub draft: Option<PromptInfo>,
}

impl History {
    pub fn load(path: PathBuf) -> History {
        let mut entries: Vec<PromptInfo> = read_lines(&path).iter().filter_map(PromptInfo::parse).collect();
        if entries.len() > MAX_HISTORY {
            entries = entries.split_off(entries.len() - MAX_HISTORY);
        }
        if !entries.is_empty() {
            write_lines(&path, &entries);
        }
        History { path: Some(path), server: String::new(), entries, index: 0, draft: None }
    }

    /// Leave the history: the prompt was replaced or cleared.
    pub fn reset(&mut self) {
        self.index = 0;
        self.draft = None;
    }

    /// `move(direction, input)`; `None` when navigation is refused. `current` is the live prompt, saved as the
    /// draft when browsing starts.
    pub fn step(&mut self, direction: isize, input: &str, current: impl FnOnce() -> PromptInfo) -> Option<PromptInfo> {
        let len = self.entries.len() as isize;
        let at = |i: isize| -> Option<&PromptInfo> {
            let idx = if i >= 0 { i } else { len + i };
            if idx < 0 || idx >= len { None } else { self.entries.get(idx as usize) }
        };
        let next = self.index + direction;
        if next < -len || next > 0 {
            return None;
        }
        // An edited entry stays put.
        if self.index < 0 && !input.is_empty() && at(self.index).map(|e| e.text.as_str()) != Some(input) {
            return None;
        }
        if self.index == 0 {
            self.draft = Some(PromptInfo { text: input.to_string(), ..current() });
        }
        self.index = next;
        if next != 0 {
            let mut entry = at(next).cloned()?;
            // `{ ...emptyPrompt(), ...entry }`.
            entry.skills.get_or_insert_default();
            return Some(entry);
        }
        self.draft.take()
    }

    /// The directory history and the stash keep their files in: the one their file is in.
    pub fn state_dir(&self) -> Option<&Path> {
        self.path.as_deref().and_then(|p| p.parent())
    }

    /// Writes the entry; a rewrite that trims the oldest one prunes the kept images it no longer names.
    pub fn append(&mut self, entry: PromptInfo) {
        self.reset();
        let entry = entry.persistable(self.state_dir(), &self.server);
        if self.entries.last() == Some(&entry) {
            return;
        }
        self.entries.push(entry.clone());
        if self.entries.len() > MAX_HISTORY {
            self.entries = self.entries.split_off(self.entries.len() - MAX_HISTORY);
            if let Some(p) = &self.path {
                write_lines(p, &self.entries);
            }
            if let Some(state) = self.state_dir() {
                prompt_media::prune_prompt_media(state);
            }
            return;
        }
        if let Some(p) = &self.path {
            append_line(p, &entry);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StashEntry {
    pub prompt: PromptInfo,
    pub timestamp: i64,
}

/// Prompt stash (`prompt-stash.jsonl`), shared by every terminal on this machine (2.6.4, #70886): each change
/// re-reads and rewrites the file under its lock (`<state>/locks`, keyed by the file's path like upstream's TUIs), and
/// `entries` is only this terminal's copy of the last read, never written back.
#[derive(Clone, Debug, Default)]
pub struct Stash {
    pub path: Option<PathBuf>,
    /// As [`History::server`].
    pub server: String,
    pub entries: Vec<StashEntry>,
    /// The file as last seen (modification time and length), for the once-a-second reload (`safeWatch`).
    pub seen: Option<(Option<std::time::SystemTime>, u64)>,
}

/// `parsePromptStash`: the valid lines, the last 50.
pub fn parse_prompt_stash(text: &str) -> Vec<StashEntry> {
    let mut entries: Vec<StashEntry> = text
        .split('\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let prompt = PromptInfo::parse(v.get("prompt")?)?;
            let timestamp = v.get("timestamp")?.as_f64()? as i64;
            Some(StashEntry { prompt, timestamp })
        })
        .collect();
    if entries.len() > MAX_STASH {
        entries = entries.split_off(entries.len() - MAX_STASH);
    }
    entries
}

impl Stash {
    pub fn load(path: PathBuf) -> Stash {
        let mut stash = Stash { path: Some(path), ..Default::default() };
        let _ = stash.update(|_| ());
        stash
    }
    /// As [`History::state_dir`].
    pub fn state_dir(&self) -> Option<&Path> {
        self.path.as_deref().and_then(|p| p.parent())
    }

    /// `update`: under the file's lock, read it, apply `edit` to what it holds, keep the last 50 and write it back if
    /// that changed anything. This terminal's list becomes what the file now holds. A stash without a file (tests)
    /// edits its own list.
    pub fn update<T>(&mut self, edit: impl FnOnce(&mut Vec<StashEntry>) -> T) -> anyhow::Result<T> {
        let Some(path) = self.path.clone() else {
            let value = edit(&mut self.entries);
            if self.entries.len() > MAX_STASH {
                self.entries = self.entries.split_off(self.entries.len() - MAX_STASH);
            }
            return Ok(value);
        };
        let locks = path.parent().map(|p| p.join("locks")).unwrap_or_else(|| PathBuf::from("locks"));
        let _lease = oc_util::flock::acquire_blocking(&locks, &path.to_string_lossy(), Default::default())?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let mut entries = parse_prompt_stash(&text);
        let value = edit(&mut entries);
        if entries.len() > MAX_STASH {
            entries = entries.split_off(entries.len() - MAX_STASH);
        }
        let mut next = String::new();
        for e in &entries {
            next.push_str(&serde_json::to_string(e).unwrap_or_default());
            next.push('\n');
        }
        if next != text {
            write_text(&path, &next)?;
        }
        // Compare selections with what JSONL retains, including omitted optional fields.
        self.entries = parse_prompt_stash(&next);
        self.seen = Self::stat(&path);
        Ok(value)
    }

    fn stat(path: &Path) -> Option<(Option<std::time::SystemTime>, u64)> {
        std::fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len()))
    }

    /// The watcher: another terminal changed the file since this one last saw it, so its list is read again. True
    /// when the list changed.
    pub fn reload_if_changed(&mut self) -> bool {
        let Some(path) = self.path.clone() else { return false };
        let seen = Self::stat(&path);
        if seen == self.seen {
            return false;
        }
        self.seen = seen;
        let next = parse_prompt_stash(&std::fs::read_to_string(&path).unwrap_or_default());
        if next == self.entries {
            return false;
        }
        self.entries = next;
        true
    }

    /// Stashes the prompt; a change that trims the oldest entry prunes the kept images it no longer names.
    pub fn push(&mut self, prompt: PromptInfo) -> anyhow::Result<()> {
        let e = StashEntry { prompt: prompt.persistable(self.state_dir(), &self.server), timestamp: crate::util::locale::now_ms() };
        let trimmed = self.update(|entries| {
            entries.push(e);
            entries.len() > MAX_STASH
        })?;
        if trimmed && let Some(state) = self.state_dir() {
            prompt_media::prune_prompt_media(state);
        }
        Ok(())
    }

    /// Takes the newest entry, whichever terminal stashed it.
    pub fn pop(&mut self) -> anyhow::Result<Option<PromptInfo>> {
        Ok(self.update(|entries| entries.pop())?.map(|e| e.prompt))
    }

    /// Takes this entry out. Another terminal may have moved or removed it since the list was shown: the last equal
    /// entry goes, or nothing.
    pub fn remove(&mut self, entry: &StashEntry) -> anyhow::Result<Option<StashEntry>> {
        self.update(|entries| entries.iter().rposition(|e| e == entry).map(|i| entries.remove(i)))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelKey {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "modelID")]
    pub model_id: String,
}

/// `model.json` (`src/model-preference.ts`): recent (≤10 MRU), favorite, variant; unknown keys kept.
#[derive(Clone, Debug, Default)]
pub struct ModelPrefs {
    pub path: Option<PathBuf>,
    pub recent: Vec<ModelKey>,
    pub favorite: Vec<ModelKey>,
    pub variant: Map<String, Value>,
}

fn models_of(v: Option<&Value>) -> Vec<ModelKey> {
    v.and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|i| {
                    let p = i.get("providerID")?.as_str().filter(|s| !s.is_empty())?;
                    let m = i.get("modelID")?.as_str().filter(|s| !s.is_empty())?;
                    Some(ModelKey { provider_id: p.into(), model_id: m.into() })
                })
                .collect()
        })
        .unwrap_or_default()
}

impl ModelPrefs {
    pub fn load(path: PathBuf) -> ModelPrefs {
        let v: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        let variant = v
            .get("variant")
            .and_then(|x| x.as_object())
            .map(|o| o.iter().filter(|(k, v)| !k.is_empty() && v.as_str().is_some_and(|s| !s.is_empty())).map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        ModelPrefs { recent: models_of(v.get("recent")), favorite: models_of(v.get("favorite")), variant, path: Some(path) }
    }

    fn update(&self, patch: Value) {
        let Some(path) = &self.path else { return };
        let mut current: Value = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        if !current.is_object() {
            current = json!({});
        }
        for (k, v) in patch.as_object().unwrap() {
            current[k] = v.clone();
        }
        let _ = crate::util::paths::write_atomic(path, serde_json::to_string_pretty(&current).unwrap_or_default().as_bytes());
    }

    pub fn add_recent(&mut self, provider: &str, model: &str) {
        let key = ModelKey { provider_id: provider.into(), model_id: model.into() };
        let mut next = vec![key.clone()];
        for r in &self.recent {
            if next.len() >= 10 {
                break;
            }
            if !next.contains(r) {
                next.push(r.clone());
            }
        }
        self.recent = next;
        self.update(json!({ "recent": self.recent }));
    }

    pub fn set_favorite(&mut self, provider: &str, model: &str, enabled: bool) {
        let key = ModelKey { provider_id: provider.into(), model_id: model.into() };
        self.favorite.retain(|k| *k != key);
        if enabled {
            self.favorite.insert(0, key);
        }
        self.update(json!({ "favorite": self.favorite }));
    }

    pub fn is_favorite(&self, provider: &str, model: &str) -> bool {
        self.favorite.iter().any(|k| k.provider_id == provider && k.model_id == model)
    }

    pub fn set_variant(&mut self, key: &str, variant: Option<&str>) {
        match variant {
            Some(v) => {
                self.variant.insert(key.into(), Value::String(v.into()));
            }
            None => {
                self.variant.remove(key);
            }
        }
        self.update(json!({ "variant": self.variant }));
    }

    pub fn variant(&self, key: &str) -> Option<String> {
        self.variant.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
    }
}

/// `cycleModelVariant`.
pub fn cycle_variant(current: Option<&str>, variants: &[String]) -> Option<String> {
    let named: Vec<&String> = variants.iter().filter(|v| *v != "default").collect();
    if named.is_empty() {
        return None;
    }
    let value = current.filter(|c| *c != "default");
    match value {
        None => Some(named[0].clone()),
        Some(v) => match named.iter().position(|n| *n == v) {
            Some(i) if i + 1 < named.len() => Some(named[i + 1].clone()),
            _ => None,
        },
    }
}

/// `session.json` `{pinned: string[]}`.
#[derive(Clone, Debug, Default)]
pub struct SessionPins {
    pub path: Option<PathBuf>,
    pub pinned: Vec<String>,
}

impl SessionPins {
    pub fn load(path: PathBuf) -> SessionPins {
        let pinned = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("pinned").and_then(|p| p.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()))
            .unwrap_or_default();
        SessionPins { path: Some(path), pinned }
    }
    pub fn toggle(&mut self, id: &str) {
        if let Some(i) = self.pinned.iter().position(|p| p == id) {
            self.pinned.remove(i);
        } else {
            self.pinned.push(id.into());
        }
        if let Some(p) = &self.path {
            let _ = crate::util::paths::write_atomic(p, serde_json::to_string_pretty(&json!({ "pinned": self.pinned })).unwrap_or_default().as_bytes());
        }
    }
}

/// Keyed JSON store at `<state>/<channel>/tui/<key>.json`.
#[derive(Clone, Debug)]
pub struct KeyedStore {
    pub dir: PathBuf,
}

impl KeyedStore {
    pub fn new(state: &Path, channel: &str) -> KeyedStore {
        KeyedStore { dir: state.join(channel).join("tui") }
    }
    fn valid(key: &str) -> bool {
        regex::Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._-]*$").unwrap().is_match(key)
    }
    pub fn get(&self, key: &str) -> Option<Value> {
        if !Self::valid(key) {
            return None;
        }
        std::fs::read_to_string(self.dir.join(format!("{key}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok())
    }
    pub fn update(&self, key: &str, f: impl FnOnce(&mut Value)) {
        if !Self::valid(key) {
            return;
        }
        let mut v = self.get(key).unwrap_or(json!({}));
        f(&mut v);
        let _ = crate::util::paths::write_atomic(&self.dir.join(format!("{key}.json")), serde_json::to_string(&v).unwrap_or_default().as_bytes());
    }
}

/// `frecency.jsonl`: `{path, frequency, lastOpen}` lines, ≤1000.
pub fn frecency_touch(path: &Path, file: &str) {
    let mut entries = read_lines(path);
    let now = crate::util::locale::now_ms();
    let mut found = false;
    for e in entries.iter_mut() {
        if e.get("path").and_then(|p| p.as_str()) == Some(file) {
            let f = e.get("frequency").and_then(|f| f.as_f64()).unwrap_or(0.0) + 1.0;
            e["frequency"] = json!(f);
            e["lastOpen"] = json!(now);
            found = true;
        }
    }
    if !found {
        entries.push(json!({ "path": file, "frequency": 1, "lastOpen": now }));
    }
    if entries.len() > MAX_FRECENCY {
        entries = entries.split_off(entries.len() - MAX_FRECENCY);
    }
    write_lines(path, &entries);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oc-tui-test-{}-{}", std::process::id(), crate::util::id_body(false)));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn p(text: &str) -> PromptInfo {
        PromptInfo { text: text.into(), ..PromptInfo::empty() }
    }

    #[test]
    fn history_navigation() {
        let path = tmp("prompt-history.jsonl");
        let mut h = History::load(path.clone());
        let none = PromptInfo::empty;
        h.append(p("one"));
        h.append(p("two"));
        h.append(p("two"));
        assert_eq!(h.entries.len(), 2);
        // 2.3.0: Up from the live prompt always works and keeps it as the draft.
        assert_eq!(h.step(-1, "typed", none).unwrap().text, "two");
        assert_eq!(h.step(-1, "two", none).unwrap().text, "one");
        assert!(h.step(-1, "one", none).is_none());
        // An edited entry does not move.
        assert!(h.step(1, "one edited", none).is_none());
        assert_eq!(h.step(1, "one", none).unwrap().text, "two");
        assert_eq!(h.step(1, "two", none).unwrap().text, "typed");
        assert!(h.step(1, "typed", none).is_none());
        let reloaded = History::load(path);
        assert_eq!(reloaded.entries.len(), 2);
    }

    /// `history-provider.test.tsx`.
    #[test]
    fn history_provider_cases() {
        let none = PromptInfo::empty;
        // "down rejects at the newest history item with an empty prompt"
        let mut h = History::default();
        h.append(p("previous"));
        assert!(h.step(1, "", none).is_none());
        assert_eq!(h.step(-1, "", none).unwrap().text, "previous");
        assert_eq!(h.step(1, "previous", none).unwrap().text, "");
        // "shares prompt history across sessions and the home composer"
        let mut h = History::default();
        for t in ["a-one", "b-one", "a-two"] {
            h.append(p(t));
        }
        assert_eq!(h.step(-1, "", none).unwrap().text, "a-two");
        assert_eq!(h.step(-1, "a-two", none).unwrap().text, "b-one");
        assert_eq!(h.step(-1, "b-one", none).unwrap().text, "a-one");
        // "reset clears browsing position and live draft, and move returns a deep copy"
        let mut h = History::default();
        let pasted = PastedText { text: "a\nb\nc".into(), source: PastedSource { start: 0.0, end: 17.0, text: "[Pasted ~3 lines]".into() } };
        h.append(PromptInfo { text: "[Pasted ~3 lines] ".into(), pasted: vec![pasted.clone()], ..PromptInfo::default() });
        let mut recalled = h.step(-1, "unsent draft", none).unwrap();
        assert_eq!(recalled.text, "[Pasted ~3 lines] ");
        recalled.pasted[0].source.start = 99.0;
        recalled.pasted.push(PastedText { text: "extra".into(), source: PastedSource { start: 0.0, end: 5.0, text: "extra".into() } });
        h.reset();
        assert!(h.step(1, "", none).is_none());
        let again = h.step(-1, "fresh draft", none).unwrap();
        assert_eq!(again.pasted, vec![pasted]);
        assert_eq!(h.step(1, "[Pasted ~3 lines] ", none).unwrap().text, "fresh draft");
        // The draft keeps the prompt's mode and pastes, with the text as typed.
        let mut h = History::default();
        h.append(p("previous"));
        let live = || PromptInfo { text: "stale".into(), mode: Some("shell".into()), ..PromptInfo::empty() };
        h.step(-1, "echo pen", live).unwrap();
        let back = h.step(1, "previous", none).unwrap();
        assert_eq!((back.text.as_str(), back.mode.as_deref()), ("echo pen", Some("shell")));
    }

    #[test]
    fn stash_and_models() {
        let mut s = Stash::load(tmp("prompt-stash.jsonl"));
        s.push(p("a")).unwrap();
        s.push(p("b")).unwrap();
        assert_eq!(s.pop().unwrap().unwrap().text, "b");
        assert_eq!(Stash::load(s.path.clone().unwrap()).entries.len(), 1);
        let path = tmp("model.json");
        std::fs::write(&path, r#"{"keep": 1}"#).unwrap();
        let mut m = ModelPrefs::load(path.clone());
        for i in 0..12 {
            m.add_recent("p", &format!("m{i}"));
        }
        m.add_recent("p", "m5");
        assert_eq!(m.recent.len(), 10);
        assert_eq!(m.recent[0].model_id, "m5");
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["keep"], 1);
        assert_eq!(raw["recent"][0]["providerID"], "p");
        assert_eq!(cycle_variant(None, &["default".into(), "low".into(), "high".into()]), Some("low".into()));
        assert_eq!(cycle_variant(Some("high"), &["low".into(), "high".into()]), None);
    }
    /// `persistence.test.ts` "concurrent writes and appends to a file land in call order, and one that fails leaves
    /// no partial file": random batches of rewrites and appends over three files, some blocked by a directory in
    /// their place (which a rewrite fails to rename over after writing its temporary file, and an append fails to
    /// open).
    #[test]
    fn writes_and_appends_land_in_call_order_and_a_failed_one_leaves_no_partial_file() {
        use rand::{Rng, SeedableRng};
        let root = tmp("persistence");
        let mut rng = rand::rngs::StdRng::seed_from_u64(68_630_563);
        for run in 0..100 {
            let directory = root.join(format!("run-{run}"));
            std::fs::create_dir_all(&directory).unwrap();
            let files: Vec<PathBuf> = (0..3).map(|i| directory.join(format!("{i}.jsonl"))).collect();
            let mut model: Vec<Option<String>> = vec![None; 3];
            let mut blocked = [false; 3];
            for _ in 0..rng.random_range(1..=4) {
                let next: [bool; 3] = std::array::from_fn(|_| !cfg!(windows) && rng.random_range(0..3) == 2);
                for (i, file) in files.iter().enumerate() {
                    if next[i] == blocked[i] {
                        continue;
                    }
                    model[i] = None;
                    let _ = std::fs::remove_dir_all(file);
                    let _ = std::fs::remove_file(file);
                    if next[i] {
                        std::fs::create_dir_all(file.join("entry")).unwrap();
                    }
                }
                blocked = next;
                for _ in 0..rng.random_range(0..=12) {
                    let (i, append) = (rng.random_range(0..3usize), rng.random_bool(0.5));
                    let text: String = (0..rng.random_range(0..=4)).map(|_| rng.random_range('a'..='z')).collect();
                    let result = if append { append_text(&files[i], &text) } else { write_text(&files[i], &text) };
                    assert_eq!(result.is_err(), blocked[i]);
                    if !blocked[i] {
                        model[i] = Some(if append { model[i].clone().unwrap_or_default() } else { String::new() } + &text);
                    }
                }
                let read: Vec<Option<String>> = files.iter().map(|f| std::fs::read_to_string(f).ok()).collect();
                assert_eq!(read, model);
                let tmp_files = std::fs::read_dir(&directory).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count();
                assert_eq!(tmp_files, 0);
            }
        }
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// Writes to one path from several threads are serialized: each rewrite and append lands whole, a reader never
    /// sees part of a rewrite, and no temporary file is left behind.
    #[test]
    fn concurrent_rewrites_and_appends_land_whole() {
        let path = tmp("prompt-history.jsonl");
        let full: String = (0..200).map(|i| format!("rewrite-{i}\n")).collect();
        write_text(&path, &full).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..4)
            .map(|t| {
                let (path, full) = (path.clone(), full.clone());
                std::thread::spawn(move || {
                    for i in 0..40 {
                        if i % 10 == 0 {
                            write_text(&path, &full).unwrap();
                        } else {
                            append_text(&path, &format!("{t}-{i}\n")).unwrap();
                        }
                    }
                })
            })
            .collect();
        let reader = {
            let (path, done) = (path.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(text.starts_with(&full_prefix()), "a reader saw part of a rewrite");
                }
            })
        };
        fn full_prefix() -> String {
            (0..200).map(|i| format!("rewrite-{i}\n")).collect()
        }
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        reader.join().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let rest = text.strip_prefix(&full).expect("the last rewrite is whole");
        assert!(rest.lines().all(|l| l.split_once('-').is_some_and(|(t, i)| t.parse::<u8>().is_ok() && i.parse::<u8>().is_ok())), "{rest}");
        let dir = path.parent().unwrap();
        assert_eq!(std::fs::read_dir(dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    const SERVER: &str = "https://devbox.example:4096";

    /// The prompt files `history.test.ts` draws from, without the videos (`rich_media` is not ported): a pasted
    /// image's bytes, a file the server read from its own machine (maybe recalled from an entry that recorded which
    /// server), and an @ mention.
    fn prompt_files() -> Vec<Value> {
        let mut v = vec![
            json!({ "uri": "data:image/png;base64,AAAA", "path": "/tmp/shot.png", "name": "shot.png" }),
            json!({ "uri": "file:///srv/shot.png", "mention": { "start": 0, "end": 9, "text": "[Image 1]" } }),
            json!({ "uri": "file:///srv/a.ts", "mention": { "start": 0, "end": 5, "text": "@a.ts" } }),
            json!({ "uri": "file:///tmp/clip.mov", "path": "/tmp/clip.mov" }),
        ];
        for server in ["", SERVER, "https://other.example"] {
            v.push(json!({ "uri": "file:///srv/shot.png", "server": server }));
        }
        v
    }

    fn entry(files: Vec<Value>) -> PromptInfo {
        PromptInfo { text: "media".into(), files, agents: vec![], skills: None, pasted: vec![], mode: None }
    }

    fn load(prompt: &PromptInfo) -> PromptInfo {
        PromptInfo::parse(&serde_json::to_value(prompt).unwrap()).unwrap()
    }

    /// `history.test.ts` "keeps a video as its file and every other file as it was, and loads back what it saved",
    /// for the files a release build has: a server's file records the server, any other file stays as it was, and an
    /// entry written before servers were recorded loads with its server files' server unknown.
    #[test]
    fn saves_a_server_file_with_its_server_and_loads_back_what_it_saved() {
        let all = prompt_files();
        for server in ["", SERVER] {
            // Every subset of up to three files, in order.
            for a in 0..all.len() {
                for b in a..all.len() {
                    for c in b..all.len() {
                        let files = vec![all[a].clone(), all[b].clone(), all[c].clone()];
                        let saved = entry(files.clone()).persistable(None, server);
                        let expected: Vec<Value> = files
                            .iter()
                            .map(|f| {
                                let mut f = f.clone();
                                if is_server_file(&f) && f.get("server").is_none() {
                                    f["server"] = json!(server);
                                }
                                f
                            })
                            .collect();
                        assert_eq!(saved.files, expected);
                        assert_eq!(load(&saved), saved);
                        assert_eq!(saved.clone().persistable(None, server), saved);
                        let legacy: Vec<Value> = files
                            .iter()
                            .map(|f| {
                                let mut f = f.clone();
                                if is_server_file(&f) && f.get("server").is_none() {
                                    f["server"] = json!("");
                                }
                                f
                            })
                            .collect();
                        assert_eq!(load(&entry(files)).files, legacy);
                    }
                }
            }
        }
    }

    /// `history-provider.test.tsx` "history and the stash save each entry for the client's server", without the
    /// videos: each entry history or the stash writes is the persistable prompt for the client's origin.
    #[test]
    fn history_and_the_stash_save_each_entry_for_the_clients_server() {
        let server = prompt_server(&format!("{SERVER}/base/"));
        assert_eq!(server, SERVER);
        let state = tmp("state");
        let mut history = History { server: server.clone(), ..History::load(state.join("prompt-history.jsonl")) };
        let mut stash = Stash { server: server.clone(), ..Stash::load(state.join("prompt-stash.jsonl")) };
        let read = |name: &str| -> Value {
            let text = std::fs::read_to_string(state.join(format!("prompt-{name}.jsonl"))).unwrap();
            serde_json::from_str(text.trim_end().split('\n').last().unwrap()).unwrap()
        };
        for (i, to_stash) in [false, true, true, false, true].into_iter().enumerate() {
            let prompt = PromptInfo { text: format!("p{i}"), ..entry(vec![json!({ "uri": "data:image/png;base64,AAAA", "name": "x.png" }), json!({ "uri": "file:///srv/a" })]) };
            let want = serde_json::to_value(prompt.clone().persistable(Some(&state), SERVER)).unwrap();
            // 2.5.1: the image is kept as a file, the server's file records the server.
            assert!(want["files"][0]["uri"].as_str().unwrap().starts_with("file://"), "{want}");
            assert_eq!(want["files"][1]["server"], SERVER);
            if to_stash {
                stash.push(prompt).unwrap();
                assert_eq!(read("stash")["prompt"], want);
            } else {
                history.append(prompt);
                assert_eq!(read("history"), want);
            }
        }
        // Loading back gives the same entries; a recalled server file keeps the server it came from.
        let reloaded = History { server: "http://127.0.0.1:4096".into(), ..History::load(state.join("prompt-history.jsonl")) };
        assert_eq!(reloaded.entries, history.entries);
        let mut again = reloaded;
        again.append(PromptInfo { text: "again".into(), ..history.entries[0].clone() });
        assert_eq!(again.entries.last().unwrap().files[1]["server"], SERVER);
        assert_eq!(Stash::load(state.join("prompt-stash.jsonl")).entries, stash.entries);
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
    }

    /// `promptServer`: the client URL's origin, "" without one.
    #[test]
    fn prompt_server_is_the_client_urls_origin() {
        assert_eq!(prompt_server("https://devbox.example:4096/base/"), "https://devbox.example:4096");
        assert_eq!(prompt_server("http://127.0.0.1:4096"), "http://127.0.0.1:4096");
        assert_eq!(prompt_server("https://Example.COM:443/x"), "https://example.com");
        assert_eq!(prompt_server("http://[::1]:80/"), "http://[::1]");
        assert_eq!(prompt_server(""), "");
        assert_eq!(prompt_server("not a url"), "");
    }
}
