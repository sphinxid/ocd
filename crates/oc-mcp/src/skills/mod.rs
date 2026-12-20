//! MCP Skills (SEP-2640, the `io.modelcontextprotocol/skills` extension), the client side `@modelcontextprotocol/client`
//! 2.4.0's `SkillsClient` implements: skill entries checked against the schema and the spec's rules, and every file read
//! checked against its entry (listed, size, digest and, for `SKILL.md`, frontmatter). Experimental: MCP Skills is a beta
//! extension; opencode lists skills in every build since 2.6.4 dropped the `mcp_skills` flag.

pub mod frontmatter;
pub mod uri;

use base64::Engine;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// The identifier a server advertises in `capabilities.extensions`.
pub const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";
pub const SKILLS_LIST_METHOD: &str = "skills/list";
pub const SKILLS_GET_METHOD: &str = "skills/get";

/// A skill entry as a server lists it (`Skill`): `uri`, `frontmatter` and `resources`, unknown keys kept.
pub type SkillEntry = Map<String, Value>;

/// One listed file of a skill (`SkillResourceEntry`).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillResource {
    pub uri: String,
    pub digest: String,
    pub size: u64,
}

/// The entry's URI (its `SKILL.md`).
pub fn entry_uri(entry: &SkillEntry) -> &str {
    entry.get("uri").and_then(Value::as_str).unwrap_or_default()
}

/// The entry's frontmatter.
pub fn entry_frontmatter(entry: &SkillEntry) -> Map<String, Value> {
    entry.get("frontmatter").and_then(Value::as_object).cloned().unwrap_or_default()
}

fn frontmatter_text<'a>(entry: &'a SkillEntry, key: &str) -> &'a str {
    entry.get("frontmatter").and_then(|f| f.get(key)).and_then(Value::as_str).unwrap_or_default()
}

pub fn entry_name(entry: &SkillEntry) -> &str {
    frontmatter_text(entry, "name")
}

pub fn entry_description(entry: &SkillEntry) -> &str {
    frontmatter_text(entry, "description")
}

/// The entry's files, `None` for a `"dynamic"` skill.
pub fn entry_resources(entry: &SkillEntry) -> Option<Vec<SkillResource>> {
    let resources = entry.get("resources")?.as_array()?;
    Some(
        resources
            .iter()
            .filter_map(|r| {
                Some(SkillResource {
                    uri: r.get("uri")?.as_str()?.to_string(),
                    digest: r.get("digest")?.as_str()?.to_string(),
                    size: r.get("size")?.as_u64()?,
                })
            })
            .collect(),
    )
}

fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn expected(path: &str, kind: &str, value: Option<&Value>) -> String {
    format!("{}: Invalid input: expected {kind}, received {}", if path.is_empty() { "(entry)" } else { path }, type_name(value))
}

/// `sha256:` and 64 lowercase hexadecimal characters.
fn is_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
}

fn resource_problems(index: usize, value: &Value) -> Vec<String> {
    let path = |key: &str| format!("resources.{index}.{key}");
    let Some(resource) = value.as_object() else { return vec![expected(&format!("resources.{index}"), "object", Some(value))] };
    let mut problems = vec![];
    if !resource.get("uri").is_some_and(Value::is_string) {
        problems.push(expected(&path("uri"), "string", resource.get("uri")));
    }
    match resource.get("digest") {
        Some(Value::String(digest)) if is_digest(digest) => {}
        Some(Value::String(_)) => {
            problems.push(format!("{}: digest must be \"sha256:\" followed by 64 lowercase hexadecimal characters", path("digest")))
        }
        other => problems.push(expected(&path("digest"), "string", other)),
    }
    match resource.get("size") {
        Some(Value::Number(n)) if n.as_u64().is_some() => {}
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.fract() != 0.0) => {
            problems.push(format!("{}: Invalid input: expected int, received number", path("size")))
        }
        Some(Value::Number(_)) => problems.push(format!("{}: Too small: expected number to be >=0", path("size"))),
        other => problems.push(expected(&path("size"), "number", other)),
    }
    problems
}

/// `SkillSchema.safeParse` issues, as `<path>: <message>`.
pub fn schema_problems(value: &Value) -> Vec<String> {
    let Some(entry) = value.as_object() else { return vec![expected("", "object", Some(value))] };
    let mut problems = vec![];
    if !entry.get("uri").is_some_and(Value::is_string) {
        problems.push(expected("uri", "string", entry.get("uri")));
    }
    match entry.get("frontmatter") {
        Some(Value::Object(frontmatter)) => {
            for key in ["name", "description"] {
                if !frontmatter.get(key).is_some_and(Value::is_string) {
                    problems.push(expected(&format!("frontmatter.{key}"), "string", frontmatter.get(key)));
                }
            }
            // Zod copies an own `__proto__` field by assignment, which makes it the prototype.
            if frontmatter.contains_key("__proto__") {
                problems.push("frontmatter: frontmatter must not have a \"__proto__\" field".into());
            }
        }
        other => problems.push(expected("frontmatter", "object", other)),
    }
    match entry.get("resources") {
        Some(Value::String(s)) if s == "dynamic" => {}
        Some(Value::Array(resources)) => {
            let inner: Vec<String> = resources.iter().enumerate().flat_map(|(i, r)| resource_problems(i, r)).collect();
            if !inner.is_empty() {
                problems.push("resources: Invalid input".into());
            }
        }
        _ => problems.push("resources: Invalid input".into()),
    }
    match entry.get("_meta") {
        None | Some(Value::Object(_)) => {}
        other => problems.push(expected("_meta", "record", other)),
    }
    problems
}

fn count_characters(text: &str) -> usize {
    text.chars().count()
}

/// `validateSkillEntry`: the structural rules of the stable spec and Agent Skills. Empty means valid.
pub fn validate_entry(entry: &SkillEntry) -> Vec<String> {
    let skill_uri = entry_uri(entry);
    let Some(root) = uri::skill_root_uri(skill_uri) else {
        return vec![format!("uri \"{skill_uri}\" must be a URI ending in /SKILL.md inside a named directory")];
    };
    let frontmatter = entry_frontmatter(entry);
    let (name, description) = (entry_name(entry), entry_description(entry));
    let mut problems = vec![];
    let pattern = !name.is_empty()
        && name.split('-').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase()));
    if name.is_empty() || name.encode_utf16().count() > 64 || !pattern {
        problems.push(format!("frontmatter name \"{name}\" must be 1-64 lowercase letters, digits and single hyphens"));
    } else if uri::last_segment_of(&root) != name {
        problems.push(format!("frontmatter name \"{name}\" must match the last path segment \"{}\"", uri::last_segment_of(&root)));
    }
    if description.is_empty() || count_characters(description) > 1024 {
        problems.push("frontmatter description must be 1-1024 characters".into());
    }
    match frontmatter.get("compatibility") {
        None => {}
        Some(Value::String(c)) if !c.is_empty() && count_characters(c) <= 500 => {}
        Some(_) => problems.push("frontmatter compatibility must be a string of 1-500 characters".into()),
    }
    match frontmatter.get("metadata") {
        None => {}
        Some(Value::Object(map)) if map.values().all(Value::is_string) => {}
        Some(_) => problems.push("frontmatter metadata must map strings to strings".into()),
    }
    if let Some(resources) = entry_resources(entry) {
        let own = uri::canonical_uri(skill_uri);
        let mut seen = std::collections::HashSet::new();
        let mut has_self = false;
        for resource in resources {
            let Some(canonical) = uri::canonical_uri(&resource.uri) else {
                problems.push(format!("resource \"{}\" is not a valid URI", resource.uri));
                continue;
            };
            // A canonical URI holds a raw `?` or `#` only as a query or fragment, even an empty one.
            if canonical.contains(['#', '?']) {
                problems.push(format!("resource \"{}\" must not have a query or fragment", resource.uri));
                continue;
            }
            let key = uri::skill_file_key(&root, &canonical).unwrap_or_else(|| canonical.clone());
            if !seen.insert(key) {
                problems.push(format!("resource \"{}\" is listed more than once", resource.uri));
            }
            if Some(&canonical) == own.as_ref() {
                has_self = true;
            } else if !uri::is_within(&root, &resource.uri) {
                problems.push(format!("resource \"{}\" is outside the skill directory {root}", resource.uri));
            }
        }
        if !has_self {
            problems.push(format!("resources must include {skill_uri}"));
        }
    }
    problems
}

/// `checkEntry`: the schema, then the spec's rules. `Ok` only for a valid entry.
pub fn check_entry(value: &Value) -> Result<SkillEntry, Vec<String>> {
    let problems = schema_problems(value);
    if !problems.is_empty() {
        return Err(problems);
    }
    let entry = value.as_object().cloned().unwrap_or_default();
    let problems = validate_entry(&entry);
    if problems.is_empty() { Ok(entry) } else { Err(problems) }
}

/// A `skills/list` entry the client refused, and why (`InvalidSkillEntry`).
#[derive(Debug, Clone, PartialEq)]
pub struct InvalidEntry {
    pub index: usize,
    pub uri: Option<String>,
    pub reason: String,
}

/// An entry's URI, when it has one, and the entry or the problems found with it.
type Checked = (Option<String>, Result<SkillEntry, Vec<String>>);

/// `partitionEntries`: the valid skills and the refused entries. Every copy of a repeated URI is refused.
pub fn partition_entries(values: &[Value]) -> (Vec<SkillEntry>, Vec<InvalidEntry>) {
    let checked: Vec<Checked> =
        values.iter().map(|v| (v.get("uri").and_then(Value::as_str).map(String::from), check_entry(v))).collect();
    let key = |uri: &Option<String>| uri.as_ref().map(|u| uri::canonical_uri(u).unwrap_or_else(|| u.clone()));
    let mut counts = std::collections::HashMap::<String, usize>::new();
    for (uri, _) in &checked {
        if let Some(key) = key(uri) {
            *counts.entry(key).or_default() += 1;
        }
    }
    let (mut skills, mut invalid) = (vec![], vec![]);
    for (index, (uri, result)) in checked.into_iter().enumerate() {
        let repeated = key(&uri).is_some_and(|k| counts.get(&k).copied().unwrap_or(0) > 1);
        let mut problems = match &result {
            Ok(_) => vec![],
            Err(problems) => problems.clone(),
        };
        if repeated {
            problems.push("the same uri is listed more than once".into());
        }
        match result {
            Ok(entry) if problems.is_empty() => skills.push(entry),
            _ => invalid.push(InvalidEntry { index, uri, reason: problems.join("; ") }),
        }
    }
    (skills, invalid)
}

/// `McpClient.decodeSkills`: saved entries that still match the skill entry schema.
pub fn decode_saved(entries: &[Value]) -> Vec<SkillEntry> {
    entries.iter().filter(|v| schema_problems(v).is_empty()).filter_map(|v| v.as_object().cloned()).collect()
}

/// Why a skill file failed verification (`SkillVerificationReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Unlisted,
    Size,
    Digest,
    Frontmatter,
}

impl Check {
    pub fn as_str(&self) -> &'static str {
        match self {
            Check::Unlisted => "unlisted",
            Check::Size => "size",
            Check::Digest => "digest",
            Check::Frontmatter => "frontmatter",
        }
    }
}

/// A skill file as read and checked (`SkillFile`).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillFile {
    /// The URI requested: the entry's spelling of the file.
    pub uri: String,
    pub mime_type: Option<String>,
    /// Exactly the bytes the entry's digest covers.
    pub bytes: Vec<u8>,
    pub text: Option<String>,
    pub verified: bool,
    /// The skill's own `SKILL.md` only: its parsed frontmatter, equal to the entry's.
    pub frontmatter: Option<Map<String, Value>>,
    /// The skill's own `SKILL.md` only: the markdown after the frontmatter.
    pub body: Option<String>,
}

/// Why a read failed: a check (`SkillVerificationError`), or a result the client can't use.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadFailure {
    Mismatch { check: Check, uri: String, message: String },
    Invalid(String),
}

/// What a read requests and checks (`ReadTarget`).
#[derive(Debug, Clone)]
pub struct ReadTarget {
    pub uri: String,
    root: String,
    key: String,
    listed: Option<SkillResource>,
    manifest: bool,
}

/// `resolveTarget`: `reference` resolved against the skill root, its fragment dropped, and found in the entry however
/// either side percent-encodes it.
pub fn resolve_target(entry: &SkillEntry, reference: Option<&str>) -> Result<ReadTarget, ReadFailure> {
    let skill_uri = entry_uri(entry);
    let root = uri::skill_root_uri(skill_uri).ok_or_else(|| ReadFailure::Invalid(format!("{skill_uri} is not a SKILL.md URI")))?;
    let resolved = uri::resolve_skill_ref(skill_uri, reference).ok().and_then(|u| url::Url::parse(&u).ok());
    let Some(mut resolved) = resolved else {
        let given = reference.unwrap_or_default().to_string();
        return Err(ReadFailure::Mismatch { check: Check::Unlisted, message: format!("{given} is not a URI reference"), uri: given });
    };
    resolved.set_fragment(None);
    let target = String::from(resolved);
    let key = uri::skill_file_key(&root, &target).unwrap_or_else(|| target.clone());
    let manifest = Some(&key) == uri::skill_file_key(&root, skill_uri).as_ref();
    let not_in_skill = |uri: &str| ReadFailure::Mismatch {
        check: Check::Unlisted,
        uri: uri.to_string(),
        message: format!("{uri} is not a file of the skill {skill_uri}"),
    };
    let Some(resources) = entry_resources(entry) else {
        if !manifest && !uri::is_within(&root, &key) {
            return Err(not_in_skill(&target));
        }
        return Ok(ReadTarget { uri: target, root, key, listed: None, manifest });
    };
    let Some(listed) = resources.into_iter().find(|r| uri::skill_file_key(&root, &r.uri).as_ref() == Some(&key)) else {
        return Err(not_in_skill(&target));
    };
    Ok(ReadTarget { uri: listed.uri.clone(), root, key, listed: Some(listed), manifest })
}

/// `sha256:` and the lowercase hex SHA-256 of `bytes`.
pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn show(value: Option<&Value>) -> String {
    match value {
        None => "nothing".into(),
        Some(value) => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn same_number(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    a == b || a.as_f64().zip(b.as_f64()).is_some_and(|(a, b)| a == b)
}

/// `frontmatterDifferences`: field-level differences between an entry's frontmatter and the one parsed from its
/// `SKILL.md`: every key both ways, objects in any key order, arrays in order, numbers by value, no coercion.
pub fn frontmatter_differences(entry: Option<&Value>, parsed: Option<&Value>, path: &str) -> Vec<String> {
    let label = if path.is_empty() { "(frontmatter)" } else { path };
    match (entry, parsed) {
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            if a.len() != b.len() {
                return vec![format!("{label}: the entry has {} items, SKILL.md has {}", a.len(), b.len())];
            }
            a.iter().zip(b).enumerate().flat_map(|(i, (x, y))| frontmatter_differences(Some(x), Some(y), &format!("{path}[{i}]"))).collect()
        }
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
            keys.sort_by(|x, y| x.encode_utf16().cmp(y.encode_utf16()));
            keys.dedup();
            keys.into_iter()
                .flat_map(|key| {
                    let field = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                    frontmatter_differences(a.get(key), b.get(key), &field)
                })
                .collect()
        }
        (Some(Value::Number(a)), Some(Value::Number(b))) if same_number(a, b) => vec![],
        (a, b) if a == b => vec![],
        (a, b) => vec![format!("{label}: the entry has {}, SKILL.md has {}", show(a), show(b))],
    }
}

/// `#verify`: checks one `resources/read` result against the entry.
pub fn verify(entry: &SkillEntry, target: &ReadTarget, result: &Value) -> Result<SkillFile, ReadFailure> {
    let uri = &target.uri;
    let contents = result.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
    let content = contents.iter().find(|item| {
        let item_uri = item.get("uri").and_then(Value::as_str).unwrap_or_default();
        uri::skill_file_key(&target.root, item_uri).unwrap_or_else(|| item_uri.to_string()) == target.key
    });
    let Some(content) = content else { return Err(ReadFailure::Invalid(format!("resources/read returned no contents for {uri}"))) };
    let text = content.get("text").and_then(Value::as_str).map(String::from);
    let bytes = match &text {
        Some(text) => text.as_bytes().to_vec(),
        None => {
            let blob = content.get("blob").and_then(Value::as_str).unwrap_or_default();
            let cleaned: String = blob.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            base64::engine::general_purpose::STANDARD
                .decode(&cleaned)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.trim_end_matches('=')))
                .map_err(|_| ReadFailure::Invalid(format!("resources/read returned an invalid base64 blob for {uri}")))?
        }
    };
    if let Some(listed) = &target.listed {
        if bytes.len() as u64 != listed.size {
            return Err(ReadFailure::Mismatch {
                check: Check::Size,
                uri: uri.clone(),
                message: format!("{uri} is {} bytes; the skill entry lists {}", bytes.len(), listed.size),
            });
        }
        let digest = sha256_digest(&bytes);
        if digest != listed.digest {
            return Err(ReadFailure::Mismatch {
                check: Check::Digest,
                uri: uri.clone(),
                message: format!("{uri} has digest {digest}; the skill entry lists {}", listed.digest),
            });
        }
    }
    let file = SkillFile {
        uri: uri.clone(),
        mime_type: content.get("mimeType").and_then(Value::as_str).map(String::from),
        bytes,
        text: text.clone(),
        verified: target.listed.is_some(),
        frontmatter: None,
        body: None,
    };
    if !target.manifest {
        return Ok(file);
    }
    let mismatch = |message: String| ReadFailure::Mismatch { check: Check::Frontmatter, uri: uri.clone(), message };
    let markdown = match text {
        Some(text) => text,
        None => String::from_utf8(file.bytes.clone()).map_err(|_| mismatch(format!("{uri} is not valid UTF-8")))?,
    };
    let (frontmatter, body) = frontmatter::parse_skill_markdown(&markdown)
        .map_err(|e| mismatch(format!("the frontmatter of {uri} cannot be read: {e}")))?;
    let differences = frontmatter_differences(entry.get("frontmatter"), Some(&Value::Object(frontmatter.clone())), "");
    if !differences.is_empty() {
        return Err(mismatch(format!("the frontmatter of {uri} differs from the skill entry: {}", differences.join("; "))));
    }
    Ok(SkillFile { text: Some(markdown), frontmatter: Some(frontmatter), body: Some(body), ..file })
}

/// `skillsCapabilityOf`: the server declared the extension with a well-formed value (an object whose `directoryRead`,
/// if any, is a boolean).
pub fn declared(capabilities: Option<&Value>) -> bool {
    match capabilities.and_then(|c| c.get("extensions")).and_then(|e| e.get(SKILLS_EXTENSION)) {
        Some(Value::Object(declared)) => declared.get("directoryRead").is_none_or(Value::is_boolean),
        _ => false,
    }
}

/// Builds a skill entry from its files the way the server SDK's `skillEntry` does: `<base><path>/SKILL.md`, the
/// frontmatter parsed from `SKILL.md`, every file hashed and sorted by URI. For tests and stand-in servers.
pub fn build_entry(base: &str, path: &str, files: &[(&str, &str)]) -> SkillEntry {
    let root = format!("{base}{path}");
    let manifest = files.iter().find(|(name, _)| *name == "SKILL.md").map(|(_, text)| *text).unwrap_or_default();
    let frontmatter = frontmatter::parse_skill_markdown(manifest).map(|(f, _)| f).unwrap_or_default();
    let mut resources: Vec<Value> = files
        .iter()
        .map(|(name, text)| {
            serde_json::json!({"uri": format!("{root}/{name}"), "digest": sha256_digest(text.as_bytes()), "size": text.len()})
        })
        .collect();
    resources.sort_by(|a, b| a["uri"].as_str().cmp(&b["uri"].as_str()));
    let mut entry = Map::new();
    entry.insert("uri".into(), Value::String(format!("{root}/SKILL.md")));
    entry.insert("frontmatter".into(), Value::Object(frontmatter));
    entry.insert("resources".into(), Value::Array(resources));
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SKILL: &str = "---\nname: deploy\ndescription: Deploy the app\n---\n# Deploy\n\nRun scripts/run.sh.\n";

    fn deploy() -> SkillEntry {
        build_entry("skill://", "deploy", &[("SKILL.md", SKILL), ("scripts/run.sh", "echo run")])
    }

    #[test]
    fn checks_entries_against_the_schema_and_rules() {
        assert!(check_entry(&Value::Object(deploy())).is_ok());
        let mut misnamed = deploy();
        misnamed["frontmatter"]["name"] = json!("other");
        assert_eq!(
            check_entry(&Value::Object(misnamed)).unwrap_err(),
            vec!["frontmatter name \"other\" must match the last path segment \"deploy\""]
        );
        let mut outside = deploy();
        outside["resources"].as_array_mut().unwrap().push(json!({"uri": "skill://other/x", "digest": sha256_digest(b"x"), "size": 1}));
        assert_eq!(check_entry(&Value::Object(outside)).unwrap_err(), vec!["resource \"skill://other/x\" is outside the skill directory skill://deploy"]);
        assert_eq!(check_entry(&json!({"uri": "skill://a/SKILL.md"})).unwrap_err().len(), 2);
        let (skills, invalid) = partition_entries(&[Value::Object(deploy()), Value::Object(deploy()), json!({"uri": 1})]);
        assert!(skills.is_empty());
        assert_eq!(invalid.iter().map(|i| i.index).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(invalid[0].reason, "the same uri is listed more than once");
    }

    #[test]
    fn verifies_files_against_their_entry() {
        let entry = deploy();
        let manifest = resolve_target(&entry, None).unwrap();
        let read = |uri: &str, text: &str| json!({"contents": [{"uri": uri, "text": text}]});
        let file = verify(&entry, &manifest, &read("skill://deploy/SKILL.md", SKILL)).unwrap();
        assert_eq!(file.body.as_deref(), Some("# Deploy\n\nRun scripts/run.sh.\n"));
        let script = resolve_target(&entry, Some("scripts/run.sh")).unwrap();
        assert_eq!(verify(&entry, &script, &read("skill://deploy/scripts/run.sh", "echo run")).unwrap().bytes, b"echo run");
        assert!(matches!(
            verify(&entry, &script, &read("skill://deploy/scripts/run.sh", "echo ran")),
            Err(ReadFailure::Mismatch { check: Check::Digest, .. })
        ));
        assert!(matches!(
            verify(&entry, &script, &read("skill://deploy/scripts/run.sh", "echo")),
            Err(ReadFailure::Mismatch { check: Check::Size, .. })
        ));
        assert!(matches!(resolve_target(&entry, Some("missing.md")), Err(ReadFailure::Mismatch { check: Check::Unlisted, .. })));
        let changed = SKILL.replace("Deploy the app", "Deploy the ap!");
        let mut listed = entry.clone();
        listed["resources"] = json!([{"uri": "skill://deploy/SKILL.md", "digest": sha256_digest(changed.as_bytes()), "size": changed.len()}]);
        let failure = verify(&listed, &resolve_target(&listed, None).unwrap(), &read("skill://deploy/SKILL.md", &changed)).unwrap_err();
        assert_eq!(
            failure,
            ReadFailure::Mismatch {
                check: Check::Frontmatter,
                uri: "skill://deploy/SKILL.md".into(),
                message: "the frontmatter of skill://deploy/SKILL.md differs from the skill entry: description: the entry has \"Deploy the app\", SKILL.md has \"Deploy the ap!\"".into(),
            }
        );
    }
}
