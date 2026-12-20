//! `opencode.mcp.skill` (`core/src/plugin/mcp-skill.ts`; on in every build since 2.6.4 dropped the `mcp_skills` flag):
//! the skills connected MCP servers list through MCP Skills, registered as `<server>:<name>`, and `<server>:<SKILL.md
//! uri>` resolved to a skill the server confirms through `skills/get` without listing it. Nothing is read until a skill
//! or one of its files is used, and every file read is checked against the listed size and digest. Verified files are
//! kept in memory by server, skill and digest, so a skill whose SKILL.md was loaded once lists its content.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use oc_config::sources::{Skill, SkillOrigin};
use oc_mcp::McpManager;
use oc_mcp::skills::{self as mcp, SkillEntry, SkillFile};

/// `Skill.manifest`.
pub const MANIFEST: &str = "SKILL.md";

/// Why a skill or one of its files couldn't be loaded (`Skill.LoadReason`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadReason {
    /// The server failed or couldn't be reached.
    Unavailable { file: String, detail: String },
    /// The file the server served doesn't match what it listed.
    Mismatch { file: String, check: String, detail: String },
    /// The server didn't confirm a skill named by address.
    NotConfirmed { server: String, uri: String, detail: String },
}

/// `Skill.LoadError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError {
    pub skill: String,
    pub reason: LoadReason,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            LoadReason::Unavailable { file, detail } | LoadReason::Mismatch { file, detail, .. } => {
                write!(f, "Failed to load {file} of skill {}: {detail}", self.skill)
            }
            LoadReason::NotConfirmed { server, uri, detail } => write!(f, "MCP server \"{server}\" did not confirm {uri}: {detail}"),
        }
    }
}

/// Why reading a skill's file failed (`Skill.read`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    NotFound,
    FileNotFound,
    Load(LoadError),
}

/// A skill a server serves, parsed from its entry (`Served`).
#[derive(Debug, Clone, PartialEq)]
pub struct Served {
    pub server: String,
    /// The entry as listed, which every file read is checked against.
    pub entry: SkillEntry,
    pub name: String,
    pub description: String,
    /// The digest of its SKILL.md.
    pub manifest: String,
    /// Its other files by path, with their digests.
    pub files: Vec<(String, String)>,
    /// `sha256:` over the server, the skill's URI and every listed file's URI and digest.
    pub version: String,
}

impl Served {
    fn uri(&self) -> &str {
        mcp::entry_uri(&self.entry)
    }
}

/// Why an entry isn't registered: `dynamic` lists no files to check, and a skill needs a listed `SKILL.md`.
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Served(Served),
    Rejected { server: String, uri: String, reason: &'static str },
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// `parseEntry`: one listed entry as a skill whose files are known by path and digest. Files outside the skill's
/// folder, or with paths that aren't safe, aren't part of it.
pub fn parse_entry(server: &str, entry: &SkillEntry) -> Parsed {
    let uri = mcp::entry_uri(entry).to_string();
    let rejected = |reason| Parsed::Rejected { server: server.to_string(), uri: uri.clone(), reason };
    let Some(resources) = mcp::entry_resources(entry) else { return rejected("dynamic") };
    let root = &uri[..uri.rfind('/').map(|i| i + 1).unwrap_or(0)];
    let mut listed: Vec<(String, String)> = Vec::new();
    for resource in &resources {
        let Some(file) = resource.uri.strip_prefix(root).filter(|f| crate::skill_discovery::is_safe_relative_path(f)) else { continue };
        match listed.iter_mut().find(|(path, _)| path == file) {
            Some(slot) => slot.1 = resource.digest.clone(),
            None => listed.push((file.to_string(), resource.digest.clone())),
        }
    }
    let Some(index) = listed.iter().position(|(path, _)| path == MANIFEST) else { return rejected("no_manifest") };
    let manifest = listed.remove(index).1;
    let mut parts: Vec<String> = resources.iter().map(|r| format!("{} {}", r.uri, r.digest)).collect();
    parts.sort_by(|a, b| utf16_cmp(a, b));
    let version = [server.to_string(), uri.clone()]
        .into_iter()
        .chain(parts)
        .map(|part| format!("{}:{part}", part.encode_utf16().count()))
        .collect::<String>();
    Parsed::Served(Served {
        server: server.to_string(),
        entry: entry.clone(),
        name: mcp::entry_name(entry).to_string(),
        description: mcp::entry_description(entry).to_string(),
        manifest,
        files: listed,
        version: format!("sha256:{}", sha256_hex(&version)),
    })
}

/// `accept`: the entries that parse, logging the rest once with why.
pub fn accept(skills: &[(String, SkillEntry)]) -> Vec<Served> {
    skills
        .iter()
        .filter_map(|(server, entry)| match parse_entry(server, entry) {
            Parsed::Served(skill) => Some(skill),
            Parsed::Rejected { server, uri, reason } => {
                tracing::warn!(server = %server, uri = %uri, reason, "skipping MCP skill");
                None
            }
        })
        .collect()
}

/// A server name as an ID's first part, which can't hold a path separator: `uber/gateway` becomes `uber%2Fgateway`.
pub fn label(server: &str) -> String {
    server.replace('/', "%2F").replace('\\', "%5C")
}

/// A skill URI's path segments, without its scheme and `SKILL.md`.
fn path(uri: &str) -> Vec<String> {
    let bytes = uri.as_bytes();
    let mut rest = uri;
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let scheme = bytes.iter().skip(1).take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')).count() + 1;
        if let Some(after) = uri[scheme..].strip_prefix("://") {
            rest = after;
        }
    }
    let rest = rest.strip_suffix("/SKILL.md").unwrap_or(rest);
    rest.split('/').map(String::from).collect()
}

/// `ids`: `<server>:<name>` for each skill. Same-named skills of one server are told apart by the trailing segments of
/// their paths that differ, joined with `.`: `acme/billing/refunds` and `acme/support/refunds` become
/// `docs:billing.refunds` and `docs:support.refunds`. Paths that never differ also get a hash of the URI.
pub fn ids(listed: &[Served]) -> Vec<(usize, String)> {
    let mut groups: indexmap::IndexMap<String, Vec<usize>> = indexmap::IndexMap::new();
    for (index, skill) in listed.iter().enumerate() {
        groups.entry(format!("{}:{}", label(&skill.server), skill.name)).or_default().push(index);
    }
    let mut out = Vec::new();
    for (id, group) in groups {
        if group.len() == 1 {
            out.push((group[0], id));
            continue;
        }
        let segments: Vec<Vec<String>> = group.iter().map(|&i| path(listed[i].uri())).collect();
        let longest = segments.iter().map(Vec::len).max().unwrap_or(0);
        let candidate = |depth: usize| -> Vec<String> {
            segments.iter().map(|parts| parts[parts.len().saturating_sub(depth)..].join(".")).collect()
        };
        let unique = (0..longest.saturating_sub(1)).map(|index| candidate(index + 2)).find(|labels| {
            let set: std::collections::HashSet<&String> = labels.iter().collect();
            set.len() == labels.len()
        });
        let labels = unique.unwrap_or_else(|| {
            group.iter().enumerate().map(|(n, &i)| format!("{}.{}", segments[n].join("."), &sha256_hex(listed[i].uri())[..8])).collect()
        });
        for (n, &i) in group.iter().enumerate() {
            out.push((i, format!("{}:{}", label(&listed[i].server), labels[n])));
        }
    }
    out
}

/// `address`: a skill named as `<server>:<SKILL.md uri>`, as in `docs:skill://acme/billing/refunds/SKILL.md`.
pub fn address(value: &str) -> Option<(String, String)> {
    let colon = value.find(':').filter(|c| *c > 0)?;
    let uri = &value[colon + 1..];
    let scheme = uri.find(':')?;
    let valid_scheme = uri.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && uri[..scheme].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'));
    if !uri.ends_with("/SKILL.md") || !valid_scheme || uri.len() <= scheme + 1 {
        return None;
    }
    Some((value[..colon].to_string(), uri.to_string()))
}

/// Verified files are kept by server, skill and digest, so one server's file is never served for another's.
fn cache_key(skill: &Served, digest: &str, file: Option<&str>) -> String {
    format!("{} {} {} {digest}", skill.server, skill.uri(), file.unwrap_or(MANIFEST))
}

fn registered_key(server: &str, uri: &str) -> String {
    format!("{server} {uri}")
}

#[derive(Default)]
struct State {
    listed: Vec<Served>,
    /// Skills servers confirmed by URI without listing them, until that server's skills change.
    confirmed: Vec<Served>,
    /// The ID each skill was registered under, by server and URI.
    registered: HashMap<String, String>,
    /// The registered skills by ID.
    by_id: HashMap<String, Served>,
}

/// Runs a `Skill` reload: the registry is listed again and `skill.updated` published if what clients list changed.
pub type Reload = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// The MCP skills of one Location.
pub struct McpSkills {
    manager: Mutex<Weak<McpManager>>,
    state: Mutex<State>,
    cache: Mutex<HashMap<String, SkillFile>>,
    reload: Reload,
    /// Serializes `mcp.skills.changed` handling in arrival order.
    changes: tokio::sync::Mutex<()>,
}

static REGISTRY: Lazy<Mutex<HashMap<String, Arc<McpSkills>>>> = Lazy::new(Default::default);

/// The MCP skills of the Location `key`, registered when its MCP service started.
pub fn get(key: &str) -> Option<Arc<McpSkills>> {
    REGISTRY.lock().get(key).cloned()
}

/// Registers the MCP skills of the Location `key`, replacing any earlier ones.
pub fn register(key: &str, skills: Arc<McpSkills>) {
    REGISTRY.lock().insert(key.to_string(), skills);
}

pub fn unregister(key: &str) {
    REGISTRY.lock().remove(key);
}

impl McpSkills {
    pub fn new(reload: Reload) -> Arc<McpSkills> {
        Arc::new(McpSkills {
            manager: Mutex::new(Weak::new()),
            state: Mutex::new(State::default()),
            cache: Mutex::new(HashMap::new()),
            reload,
            changes: tokio::sync::Mutex::new(()),
        })
    }

    /// Attaches the Location's MCP service and takes the skills its servers list (or kept) now.
    pub fn attach(&self, manager: &Arc<McpManager>) {
        *self.manager.lock() = Arc::downgrade(manager);
        self.state.lock().listed = accept(&manager.skills());
    }

    fn manager(&self) -> Option<Arc<McpManager>> {
        self.manager.lock().upgrade()
    }

    /// `mcp.skills.changed` for `server`: a version covers a skill's URI and every file's digest, so equal versions mean
    /// the same list. A server listing none may still have confirmed skills, which a change must clear.
    pub async fn changed(&self, server: &str) {
        let _order = self.changes.lock().await;
        let Some(manager) = self.manager() else { return };
        let listed = accept(&manager.skills());
        let next: Vec<Served> = listed.into_iter().filter(|s| s.server == server).collect();
        {
            let mut state = self.state.lock();
            let current: Vec<&String> = state.listed.iter().filter(|s| s.server == server).map(|s| &s.version).collect();
            if !next.is_empty() && next.iter().map(|s| &s.version).collect::<Vec<_>>() == current {
                return;
            }
            state.confirmed.retain(|s| s.server != server);
            state.listed.retain(|s| s.server != server);
            state.listed.extend(next);
        }
        (self.reload)().await;
    }

    /// The skills to register after every other source (the plugin's `transform`): listed ones by `<server>:<name>`,
    /// confirmed ones by their whole path. An ID that isn't a safe segment, or that `taken` (another skill) already
    /// has, is skipped.
    pub fn skills(&self, taken: &dyn Fn(&str) -> bool) -> Vec<Skill> {
        let mut state = self.state.lock();
        let cache = self.cache.lock();
        let listed = ids(&state.listed).into_iter().map(|(i, id)| (state.listed[i].clone(), id));
        let confirmed: Vec<(Served, String)> =
            state.confirmed.iter().map(|s| (s.clone(), format!("{}:{}", label(&s.server), path(s.uri()).join(".")))).collect();
        let mut registered = HashMap::new();
        let mut by_id = HashMap::new();
        let mut out: Vec<Skill> = Vec::new();
        for (skill, id) in listed.collect::<Vec<_>>().into_iter().chain(confirmed) {
            if !crate::skill_discovery::is_safe_segment(&id) || taken(&id) || by_id.contains_key(&id) {
                continue;
            }
            registered.insert(registered_key(&skill.server, skill.uri()), id.clone());
            out.push(to_skill(&skill, &id, &cache));
            by_id.insert(id, skill);
        }
        state.registered = registered;
        state.by_id = by_id;
        out
    }

    /// The registered MCP skill `id`, as [`McpSkills::skills`] lists it.
    pub fn skill(&self, id: &str) -> Option<Skill> {
        let served = self.served(id)?;
        Some(to_skill(&served, id, &self.cache.lock()))
    }

    fn served(&self, id: &str) -> Option<Served> {
        self.state.lock().by_id.get(id).cloned()
    }

    /// The resolver: `<server>:<SKILL.md uri>` to the ID of the skill the server confirms, registering it. `Ok(None)`
    /// when `id` isn't an address. `taken` says whether another skill already has an ID.
    pub async fn resolve(&self, id: &str, taken: &(dyn Fn(&str) -> bool + Sync)) -> Result<Option<String>, LoadError> {
        let Some((server, uri)) = address(id) else { return Ok(None) };
        if let Some(known) = self.state.lock().registered.get(&registered_key(&server, &uri)).cloned() {
            return Ok(Some(known));
        }
        let not_confirmed = |detail: String| LoadError {
            skill: id.to_string(),
            reason: LoadReason::NotConfirmed { server: server.clone(), uri: uri.clone(), detail },
        };
        let Some(manager) = self.manager() else { return Err(not_confirmed(format!("MCP server not found: {server}"))) };
        let entry = manager.get_skill(&server, &uri).await.map_err(|e| not_confirmed(e.to_string()))?;
        let accepted = accept(&[(server.clone(), entry.clone())]);
        let confirmed_uri = mcp::entry_uri(&entry).to_string();
        self.state.lock().confirmed.extend(accepted);
        self.skills(taken);
        let id = self.state.lock().registered.get(&registered_key(&server, &confirmed_uri)).cloned();
        (self.reload)().await;
        Ok(id)
    }

    async fn read(&self, skill: &Served, id: &str, digest: &str, file: Option<&str>) -> Result<SkillFile, LoadError> {
        let key = cache_key(skill, digest, file);
        if let Some(cached) = self.cache.lock().get(&key).cloned() {
            return Ok(cached);
        }
        let shown = file.unwrap_or(MANIFEST).to_string();
        let unavailable = |detail: String| LoadError { skill: id.to_string(), reason: LoadReason::Unavailable { file: shown.clone(), detail } };
        let Some(manager) = self.manager() else { return Err(unavailable(format!("MCP server not found: {}", skill.server))) };
        match manager.read_skill(&skill.server, &skill.entry, file).await {
            Ok(result) => {
                self.cache.lock().insert(key, result.clone());
                Ok(result)
            }
            Err(oc_mcp::McpError::SkillMismatch { check, message, .. }) => {
                Err(LoadError { skill: id.to_string(), reason: LoadReason::Mismatch { file: shown, check, detail: message } })
            }
            Err(error) => Err(unavailable(error.to_string())),
        }
    }

    /// `Skill.content` of a registered MCP skill: its SKILL.md body without frontmatter, read once. The first read
    /// reloads the registry, which lists the content from then on.
    pub async fn content(&self, id: &str) -> Result<String, LoadError> {
        let Some(skill) = self.served(id) else { return Ok(String::new()) };
        let cached = self.cache.lock().contains_key(&cache_key(&skill, &skill.manifest, None));
        let file = self.read(&skill, id, &skill.manifest, None).await?;
        if !cached {
            (self.reload)().await;
        }
        Ok(file.body.unwrap_or_default())
    }

    /// `Skill.read` of a registered MCP skill: `SKILL.md` is the body without frontmatter; any path that isn't one of
    /// its files is not found.
    pub async fn read_file(&self, id: &str, file: &str) -> Result<Vec<u8>, ReadError> {
        let Some(skill) = self.served(id) else { return Err(ReadError::NotFound) };
        if file == MANIFEST {
            return self.content(id).await.map(String::into_bytes).map_err(ReadError::Load);
        }
        let Some((_, digest)) = skill.files.iter().find(|(path, _)| path == file).cloned() else { return Err(ReadError::FileNotFound) };
        self.read(&skill, id, &digest, Some(file)).await.map(|f| f.bytes).map_err(ReadError::Load)
    }

    /// Whether `id` is one of the MCP skills registered here.
    pub fn has(&self, id: &str) -> bool {
        self.state.lock().by_id.contains_key(id)
    }
}

/// The MCP skills of the Location `key`, while `opencode.mcp.skill` is active there.
pub fn active(plugins: &crate::plugins::Plugins, key: &str) -> Option<Arc<McpSkills>> {
    get(key).filter(|_| plugins.builtin_enabled(key, "opencode.mcp.skill"))
}

/// `Skill.resolve` over the Location's listed skills: one of them, or an MCP skill named by `<server>:<SKILL.md uri>`
/// that its server confirms (unless policy denies it, as the policy plugin runs last).
pub async fn resolve(plugins: &crate::plugins::Plugins, location: &crate::location::Location, listed: &[Skill], id: &str) -> Result<Option<Skill>, LoadError> {
    if let Some(known) = listed.iter().find(|s| s.id == id) {
        return Ok(Some(known.clone()));
    }
    let Some(mcp) = active(plugins, &location.key) else { return Ok(None) };
    let taken = |id: &str| listed.iter().any(|s| s.origin.is_none() && s.id == id);
    let Some(found) = mcp.resolve(id, &taken).await? else { return Ok(None) };
    if !crate::policy::skill_allowed(&plugins.policies(location), &found) {
        return Ok(None);
    }
    Ok(mcp.skill(&found))
}

/// `Skill.instructions` of a listed skill: an MCP skill's SKILL.md is read on first use.
pub async fn skill_instructions(key: &str, skill: &Skill) -> Result<String, LoadError> {
    let body = match (&skill.origin, get(key)) {
        (Some(_), Some(mcp)) if skill.content.is_empty() => mcp.content(&skill.id).await?,
        _ => skill.content.clone(),
    };
    Ok(instructions(skill.origin.as_ref(), body))
}

/// `Skill.read` of a listed skill: `SKILL.md` is the body without frontmatter, an MCP skill's files are read on demand.
pub async fn read(key: &str, skill: &Skill, file: &str) -> Result<Vec<u8>, ReadError> {
    if let (Some(_), Some(mcp)) = (&skill.origin, get(key)) {
        return mcp.read_file(&skill.id, file).await;
    }
    if file == MANIFEST {
        return Ok(skill.content.clone().into_bytes());
    }
    skill.files.iter().find(|(path, _)| path == file).map(|(_, text)| text.clone().into_bytes()).ok_or(ReadError::FileNotFound)
}

/// A registered skill: its content once SKILL.md was read, its other files by path only (they load on demand).
fn to_skill(skill: &Served, id: &str, cache: &HashMap<String, SkillFile>) -> Skill {
    let content = cache.get(&cache_key(skill, &skill.manifest, None)).and_then(|f| f.body.clone()).unwrap_or_default();
    let mut files: Vec<(String, String)> = skill.files.iter().map(|(path, _)| (path.clone(), String::new())).collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Skill {
        id: id.to_string(),
        name: id.to_string(),
        description: Some(skill.description.clone()),
        autoinvoke: None,
        path: std::path::PathBuf::from(format!("skill://{id}/{MANIFEST}")),
        content,
        files,
        origin: Some(SkillOrigin { server: skill.server.clone(), version: skill.version.clone() }),
    }
}

/// `Skill.instructions`: the body as the model is given it, led by where the skill came from when that isn't this
/// machine.
pub fn instructions(origin: Option<&SkillOrigin>, body: String) -> String {
    match origin {
        Some(origin) => format!("This skill comes from MCP server \"{}\", not from this machine.\n\n{body}", origin.server),
        None => body,
    }
}

/// `Skill.approval`: what the `skill` permission is checked against, the ID plus `<id>@<version>` for a skill that has
/// a version; approving saves the exact version, so a changed skill is asked about again.
pub fn approval(id: &str, origin: Option<&SkillOrigin>) -> (Vec<String>, Vec<String>) {
    match origin {
        Some(origin) => {
            let versioned = format!("{id}@{}", origin.version);
            (vec![id.to_string(), versioned.clone()], vec![versioned])
        }
        None => (vec![id.to_string()], vec![id.to_string()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(resources: serde_json::Value) -> SkillEntry {
        json!({"uri": "skill://acme/pdf/SKILL.md", "frontmatter": {"name": "pdf", "description": "PDFs"}, "resources": resources})
            .as_object()
            .cloned()
            .unwrap()
    }

    fn file(path: &str) -> serde_json::Value {
        json!({"uri": format!("skill://acme/pdf/{path}"), "digest": format!("sha256:{path}"), "size": 1})
    }

    fn served(parsed: Parsed) -> Served {
        match parsed {
            Parsed::Served(skill) => skill,
            other => panic!("expected a served skill, got {other:?}"),
        }
    }

    // mcp/skills.test.ts "McpSkillPlugin.parseEntry".
    #[test]
    fn keeps_the_manifest_digest_and_other_files_by_path() {
        let skill = served(parse_entry("team", &entry(json!([file("SKILL.md"), file("references/FORMS.md")]))));
        assert_eq!(skill.manifest, "sha256:SKILL.md");
        assert_eq!(skill.files, vec![("references/FORMS.md".to_string(), "sha256:references/FORMS.md".to_string())]);
    }

    #[test]
    fn leaves_out_files_outside_the_folder_or_with_unsafe_paths() {
        let skill = served(parse_entry(
            "team",
            &entry(json!([file("SKILL.md"), {"uri": "skill://acme/other/x.md", "digest": "sha256:x", "size": 1}, file("%2e%2e/secret")])),
        ));
        assert!(skill.files.is_empty());
    }

    #[test]
    fn versions_a_skill_by_its_server_and_every_listed_file() {
        let version = |server: &str, e: SkillEntry| served(parse_entry(server, &e)).version;
        let listed = version("team", entry(json!([file("SKILL.md"), file("references/FORMS.md")])));
        assert!(listed.starts_with("sha256:") && listed.len() == 71);
        assert_eq!(version("team", entry(json!([file("references/FORMS.md"), file("SKILL.md")]))), listed);
        let mut changed = file("references/FORMS.md");
        changed["digest"] = json!("sha256:changed");
        assert_ne!(version("team", entry(json!([file("SKILL.md"), changed]))), listed);
        assert_ne!(version("other", entry(json!([file("SKILL.md"), file("references/FORMS.md")]))), listed);
    }

    #[test]
    fn rejects_dynamic_skills_and_skills_without_a_manifest() {
        assert!(matches!(parse_entry("team", &entry(json!("dynamic"))), Parsed::Rejected { reason: "dynamic", .. }));
        assert!(matches!(parse_entry("team", &entry(json!([file("references/FORMS.md")]))), Parsed::Rejected { reason: "no_manifest", .. }));
    }

    fn named(server: &str, uri: &str, name: &str) -> Served {
        let mut e = entry(json!([]));
        e["uri"] = json!(uri);
        Served {
            server: server.into(),
            entry: e,
            name: name.into(),
            description: String::new(),
            manifest: String::new(),
            files: vec![],
            version: String::new(),
        }
    }

    fn named_ids(skills: &[Served]) -> Vec<String> {
        let mut out: Vec<String> = ids(skills).into_iter().map(|(_, id)| id).collect();
        out.sort();
        out
    }

    // mcp/skills.test.ts "names skills".
    #[test]
    fn names_skills() {
        assert_eq!(
            named_ids(&[named("team", "skill://deploy/SKILL.md", "deploy"), named("team", "skill://acme/billing/refunds/SKILL.md", "refunds")]),
            vec!["team:deploy", "team:refunds"]
        );
        assert_eq!(
            named_ids(&[
                named("team", "skill://acme/billing/refunds/SKILL.md", "refunds"),
                named("team", "skill://acme/support/refunds/SKILL.md", "refunds")
            ]),
            vec!["team:billing.refunds", "team:support.refunds"]
        );
        assert_eq!(
            named_ids(&[
                named("team", "skill://x/billing/eu/refunds/SKILL.md", "refunds"),
                named("team", "skill://x/support/eu/refunds/SKILL.md", "refunds")
            ]),
            vec!["team:billing.eu.refunds", "team:support.eu.refunds"]
        );
        let hashed = named_ids(&[named("team", "skill://acme/refunds/SKILL.md", "refunds"), named("team", "other://acme/refunds/SKILL.md", "refunds")]);
        assert_eq!(hashed.len(), 2);
        assert_ne!(hashed[0], hashed[1]);
        for id in hashed {
            let suffix = id.strip_prefix("team:acme.refunds.").unwrap();
            assert!(suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    // #68228: a `/` or `\` in a server's name is percent-encoded in the ID.
    #[test]
    fn encodes_path_separators_in_server_names() {
        assert_eq!(label("uber/gateway"), "uber%2Fgateway");
        assert_eq!(label("a\\b"), "a%5Cb");
        assert_eq!(named_ids(&[named("uber/gateway", "skill://deploy/SKILL.md", "deploy")]), vec!["uber%2Fgateway:deploy"]);
        assert!(crate::skill_discovery::is_safe_segment("uber%2Fgateway:deploy"));
    }

    #[test]
    fn reads_addresses() {
        assert_eq!(
            address("team:skill://billing/disputes/SKILL.md"),
            Some(("team".to_string(), "skill://billing/disputes/SKILL.md".to_string()))
        );
        assert_eq!(address("team:deploy"), None);
        assert_eq!(address(":skill://a/SKILL.md"), None);
        assert_eq!(address("team:skill://a/README.md"), None);
    }

    #[test]
    fn approves_and_introduces_mcp_skills() {
        let origin = SkillOrigin { server: "team".into(), version: "sha256:abc".into() };
        assert_eq!(approval("team:deploy", Some(&origin)), (vec!["team:deploy".into(), "team:deploy@sha256:abc".into()], vec!["team:deploy@sha256:abc".into()]));
        assert_eq!(approval("local", None), (vec!["local".into()], vec!["local".into()]));
        assert_eq!(
            instructions(Some(&origin), "# Deploy\n".into()),
            "This skill comes from MCP server \"team\", not from this machine.\n\n# Deploy\n"
        );
    }
}
