//! Model-facing Code Mode catalog: the catalog as blocks, its instruction texts and their updates. Port of
//! `packages/core/src/codemode/{catalog,instructions}.ts` (2.6.4, #68798) and the catalog half of `codemode/tool.ts`.
//!
//! The stored value is exactly the text the model was shown, as a header and keyed blocks, so an update is a diff of
//! two stored values. A catalog stored before blocks (2.2.7 to 2.5.1, [`Summary`]) still decodes, into the new layout.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::tool_runtime::{tool_expression, ToolDescription, SEARCH_SIGNATURE};

/// A catalog tool leaf (`CodeModeCatalog.Tool`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogTool {
    pub name: String,
    pub description: String,
    /// Read only for pinned tools, the only ones the catalog lists with a signature.
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pinned: Option<bool>,
    /// Registration order: OpenCode's own plugins register before others, so their tools come first.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub order: Option<usize>,
}

/// A catalog namespace with nested entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogNamespace {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub description: Option<String>,
    pub tools: Vec<CatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum CatalogEntry {
    Tool(CatalogTool),
    Namespace(CatalogNamespace),
}

impl CatalogEntry {
    fn name(&self) -> &str {
        match self {
            CatalogEntry::Tool(tool) => &tool.name,
            CatalogEntry::Namespace(namespace) => &namespace.name,
        }
    }
}

/// One block of the catalog (`CodeModeCatalog.Block`): its exact text, keyed so an update replaces or retracts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "_tag", rename_all = "lowercase")]
pub enum Block {
    /// A tool listed with its signature.
    Tool { path: Vec<String>, text: String },
    Namespace { path: Vec<String>, text: String },
    /// A top-level tool listed without its signature, under the `other` heading.
    Unlisted { path: Vec<String>, text: String },
    /// The heading over the top-level tools listed without signatures.
    Other { text: String },
    /// Ends that list when some didn't fit.
    More { text: String },
}

impl Block {
    pub fn text(&self) -> &str {
        match self {
            Block::Tool { text, .. }
            | Block::Namespace { text, .. }
            | Block::Unlisted { text, .. }
            | Block::Other { text }
            | Block::More { text } => text,
        }
    }

    pub fn path(&self) -> Option<&[String]> {
        match self {
            Block::Tool { path, .. } | Block::Namespace { path, .. } | Block::Unlisted { path, .. } => Some(path),
            Block::Other { .. } | Block::More { .. } => None,
        }
    }

    fn joined(&self) -> String {
        self.path().map(|path| path.join(".")).unwrap_or_default()
    }

    /// `key(block)`: a top-level tool has one key whether it's listed with its signature or without, so pinning or
    /// unpinning it replaces its line.
    pub fn key(&self) -> String {
        match self {
            Block::Other { .. } => "other".into(),
            Block::More { .. } => "more".into(),
            Block::Tool { path, .. } | Block::Unlisted { path, .. } => format!("tool:{}", path.join(".")),
            Block::Namespace { path, .. } => format!("namespace:{}", path.join(".")),
        }
    }
}

/// `CodeModeCatalog.Catalog`: exactly the text the model was shown. No blocks means no tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Catalog {
    pub header: String,
    pub blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Rendered {
    header: String,
    blocks: Vec<Block>,
}

impl<'de> Deserialize<'de> for Catalog {
    /// A catalog as stored, or one stored before blocks ([`Summary`]) in the new layout (`fromLegacy`).
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Json::deserialize(deserializer)?;
        if let Ok(rendered) = serde_json::from_value::<Rendered>(value.clone()) {
            return Ok(Catalog { header: rendered.header, blocks: rendered.blocks });
        }
        serde_json::from_value::<Summary>(value).map(|legacy| from_legacy(&legacy)).map_err(serde::de::Error::custom)
    }
}

impl Catalog {
    /// A stored value as a catalog: either layout; `None` when it decodes as neither.
    pub fn decode(value: &Json) -> Option<Catalog> {
        serde_json::from_value(value.clone()).ok()
    }
}

/// A listing of the catalog stored before blocks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub path: String,
    pub line: String,
}

/// A namespace of a catalog stored before blocks: namespaces were first path segments with counts, and a one-tool
/// namespace named after its tool was a top-level tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub description: Option<String>,
    pub tools: Vec<String>,
    pub entries: Vec<Listing>,
}

/// `CodeModeCatalog.Summary` (2.2.7 to 2.5.1), read only: a session that stored one gets the new layout. A summary in
/// the older shape (no namespace `tools`) does not decode, so a resumed session gets the whole catalog again. Unknown
/// keys are ignored, as Effect's decoding does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub total: usize,
    pub namespaces: Vec<NamespaceSummary>,
}

/// `Token.estimate`: `max(0, round(length / 4))`.
pub fn estimate(text: &str) -> usize {
    (utf16_len(text) + 2) / 4
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn js_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn is_ws(c: char) -> bool {
    (c as u32) < 0x10000 && crate::number::is_js_whitespace(c as u16)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_ws)
}

fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_ws)
}

fn line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The lines of `text` as a JavaScript multiline `^` sees them: each line with the terminator that ends it.
fn lines(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (index, c) in text.char_indices() {
        if line_terminator(c) {
            let end = index + c.len_utf8();
            out.push((&text[start..index], &text[index..end]));
            start = end;
        }
    }
    out.push((&text[start..], ""));
    out
}

/// `text.replace(/^/gm, "  ")`.
fn indent(text: &str) -> String {
    lines(text).into_iter().map(|(line, end)| format!("  {line}{end}")).collect()
}

/// `text.replace(/^ {2}/gm, "")`.
fn outdent(text: &str) -> String {
    lines(text).into_iter().map(|(line, end)| format!("{}{end}", line.strip_prefix("  ").unwrap_or(line))).collect()
}

/// The `# Code Mode` header, with `search`'s signature.
pub fn header() -> String {
    format!(
        "# Code Mode\n\nThe tools and namespaces below, and `search`, cannot be called directly: they only work as JavaScript inside `execute`. Every other tool you have is a normal tool call: call it directly, never inside `execute`.\n\nTools with signatures below are ready to call on `tools` with `await`. For any other tool (standalone tools without signatures, or tools in a namespace) call `search(...)` first and use the exact `path` and `signature` it returns, for example `await tools.github.get_issue({{ ... }})`. Search before saying you can't do something. Never guess names or arguments.\n\n- {SEARCH_SIGNATURE}"
    )
}

/// Stable sort by name, as `toSorted(byName)` (code-unit order).
fn by_name<T>(items: &mut [T], name: impl Fn(&T) -> &str) {
    items.sort_by(|a, b| js_cmp(name(a), name(b)));
}

/// `build(inventory)`: pinned top-level tools with their signatures, the other top-level tools with a sentence each
/// (within a budget), then namespaces with the pinned tools under them.
pub fn build(inventory: &[CatalogEntry]) -> Catalog {
    let mut entries: Vec<&CatalogEntry> = inventory.iter().collect();
    by_name(&mut entries, |entry| entry.name());
    let tools: Vec<&CatalogTool> = entries
        .iter()
        .filter_map(|entry| match entry {
            CatalogEntry::Tool(tool) => Some(tool),
            CatalogEntry::Namespace(_) => None,
        })
        .collect();
    let mut blocks: Vec<Block> = tools
        .iter()
        .filter(|tool| tool.pinned == Some(true))
        .map(|tool| listing(Tag::Tool, vec![tool.name.clone()], &tool.signature, Some(&tool.description), ""))
        .collect();
    let mut unpinned: Vec<&CatalogTool> = tools.iter().copied().filter(|tool| tool.pinned != Some(true)).collect();
    unpinned.sort_by_key(|tool| tool.order.unwrap_or(0));
    blocks.extend(other(unpinned.iter().map(|tool| (tool.name.as_str(), Some(tool.description.as_str())))));
    for entry in entries {
        if let CatalogEntry::Namespace(namespace) = entry {
            blocks.extend(namespace_blocks(namespace, &[]));
        }
    }
    Catalog { header: header(), blocks }
}

fn namespace_blocks(namespace: &CatalogNamespace, parent: &[String]) -> Vec<Block> {
    if !has_tools(namespace) {
        return Vec::new();
    }
    let mut path = parent.to_vec();
    path.push(namespace.name.clone());
    let mut out = Vec::new();
    // Nested namespaces fold into their top-level one unless they describe themselves.
    if parent.is_empty() || described(namespace) {
        let suffix = more(folded(namespace).iter().map(|tool| tool.pinned == Some(true)));
        out.push(listing(Tag::Namespace, path.clone(), &path.join("."), namespace.description.as_deref(), suffix));
    }
    let mut entries: Vec<&CatalogEntry> = namespace.tools.iter().collect();
    by_name(&mut entries, |entry| entry.name());
    for entry in entries {
        match entry {
            CatalogEntry::Namespace(nested) => out.extend(namespace_blocks(nested, &path)),
            CatalogEntry::Tool(tool) if tool.pinned == Some(true) => {
                let mut at = path.clone();
                at.push(tool.name.clone());
                out.push(listing(Tag::Tool, at, &tool.signature, Some(&tool.description), ""));
            }
            CatalogEntry::Tool(_) => {}
        }
    }
    out
}

fn described(namespace: &CatalogNamespace) -> bool {
    namespace.description.as_deref().is_some_and(|d| !js_trim(d).is_empty())
}

fn has_tools(namespace: &CatalogNamespace) -> bool {
    namespace.tools.iter().any(|entry| match entry {
        CatalogEntry::Tool(_) => true,
        CatalogEntry::Namespace(nested) => has_tools(nested),
    })
}

/// A namespace's own tools, with those of the nested namespaces that fold into it.
fn folded(namespace: &CatalogNamespace) -> Vec<&CatalogTool> {
    namespace
        .tools
        .iter()
        .flat_map(|entry| match entry {
            CatalogEntry::Tool(tool) => vec![tool],
            CatalogEntry::Namespace(nested) if described(nested) => Vec::new(),
            CatalogEntry::Namespace(nested) => folded(nested),
        })
        .collect()
}

/// Marks a namespace that shows some of its tools but not all, without counting them, so it changes only when that
/// flips. One that shows none needs no mark: the namespace intro already says to search.
fn more(pinned: impl Iterator<Item = bool>) -> &'static str {
    let (mut some, mut not) = (false, false);
    for pinned in pinned {
        if pinned {
            some = true;
        } else {
            not = true;
        }
    }
    if some && not { " (more: search)" } else { "" }
}

#[derive(Clone, Copy)]
enum Tag {
    Tool,
    Namespace,
}

/// Everything inside a namespace sits one level under it, with the description's further lines continuing under the
/// first.
fn listing(tag: Tag, path: Vec<String>, head: &str, description: Option<&str>, suffix: &str) -> Block {
    let description = js_trim(description.unwrap_or(""));
    let mut parts = description.split('\n');
    let first = parts.next().unwrap_or("");
    let first = if first.is_empty() { String::new() } else { format!(" // {}", js_trim_end(first)) };
    let mut text = format!("- {head}{first}{suffix}");
    for line in parts {
        text.push('\n');
        text.push_str(js_trim_end(&format!("  // {line}")));
    }
    let text = if path.len() == 1 { text } else { indent(&text) };
    match tag {
        Tag::Tool => Block::Tool { path, text },
        Tag::Namespace => Block::Namespace { path, text },
    }
}

/// What the other top-level tools may cost: about 2,000 tokens.
const BUDGET: usize = 2_000;

/// Listed in registration order, so OpenCode's own come first, until the next line would pass the budget; shown sorted
/// by name so a change in load order alone changes nothing. Each line has the first sentence of the tool's description.
/// Past the budget one fixed line says more exist, with no count, so adding or removing a tool that doesn't fit changes
/// nothing.
fn other<'a>(unpinned: impl Iterator<Item = (&'a str, Option<&'a str>)>) -> Vec<Block> {
    let unpinned: Vec<(&str, Option<&str>)> = unpinned.collect();
    if unpinned.is_empty() {
        return Vec::new();
    }
    let mut shown: Vec<(&str, String)> = Vec::new();
    let mut total = 0;
    for (name, description) in &unpinned {
        let sentence = sentence_of(description.unwrap_or(""));
        let sentence = if sentence.is_empty() { String::new() } else { format!(" // {sentence}") };
        let text = format!("- {}{sentence}", tool_expression(name));
        total += estimate(&text);
        if total > BUDGET {
            break;
        }
        shown.push((name, text));
    }
    let complete = shown.len() == unpinned.len();
    by_name(&mut shown, |(name, _)| name);
    let mut out = vec![Block::Other { text: "Other tools (look up the signature with `search(...)` before calling):".into() }];
    out.extend(shown.into_iter().map(|(name, text)| Block::Unlisted { path: vec![name.to_string()], text }));
    if !complete {
        out.push(Block::More { text: "More tools aren't listed here: find them with `search(...)`.".into() });
    }
    out
}

/// `sentenceOf`: the first line's first sentence (`/^.*?[.!?](?=\s|$)/`), else the whole first line.
fn sentence_of(description: &str) -> &str {
    let first = js_trim(js_trim(description).split('\n').next().unwrap_or(""));
    let mut chars = first.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if line_terminator(c) {
            break;
        }
        if matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|(_, next)| is_ws(*next)) {
            return &first[..index + 1];
        }
    }
    first
}

/// `fromLegacy`: a catalog stored before blocks, in the new layout.
fn from_legacy(legacy: &Summary) -> Catalog {
    if legacy.total == 0 {
        return Catalog { header: header(), blocks: Vec::new() };
    }
    let single = |namespace: &NamespaceSummary| namespace.tools.len() == 1 && namespace.tools[0] == namespace.name;
    // Signature lines keep their indentation; only the listing and its description continue one level up.
    let mut blocks: Vec<Block> = legacy
        .namespaces
        .iter()
        .filter(|namespace| single(namespace))
        .flat_map(|namespace| namespace.entries.iter())
        .map(|entry| Block::Tool { path: vec![entry.path.clone()], text: legacy_top_level(&entry.line) })
        .collect();
    blocks.extend(other(
        legacy
            .namespaces
            .iter()
            .filter(|namespace| single(namespace) && namespace.entries.is_empty())
            .map(|namespace| (namespace.name.as_str(), namespace.description.as_deref())),
    ));
    for namespace in legacy.namespaces.iter().filter(|namespace| !single(namespace)) {
        let suffix = more(namespace.tools.iter().map(|tool| namespace.entries.iter().any(|entry| entry.path == *tool)));
        blocks.push(listing(Tag::Namespace, vec![namespace.name.clone()], &namespace.name, namespace.description.as_deref(), suffix));
        // Signature lines move under the listing; its description lines already are.
        blocks.extend(namespace.entries.iter().map(|entry| Block::Tool {
            path: entry.path.split('.').map(String::from).collect(),
            text: legacy_nested(&entry.line),
        }));
    }
    Catalog { header: header(), blocks }
}

/// `line.replace(/^ {2}(-| {2}\/\/)/gm, "$1")`.
fn legacy_top_level(line: &str) -> String {
    lines(line)
        .into_iter()
        .map(|(text, end)| {
            let text = match text.strip_prefix("  ") {
                Some(rest) if rest.starts_with('-') || rest.starts_with("  //") => rest,
                _ => text,
            };
            format!("{text}{end}")
        })
        .collect()
}

/// `line.replace(/\n(?! {4}\/\/)/g, "\n  ")`.
fn legacy_nested(line: &str) -> String {
    let mut parts = line.split('\n');
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        out.push('\n');
        if !part.starts_with("    //") {
            out.push_str("  ");
        }
        out.push_str(part);
    }
    out
}

pub const EMPTY_CATALOG: &str = "No Code Mode tools are currently available. Later Code Mode catalog updates may add or remove tools. Do not call `execute` unless there is at least one available Code Mode tool.";
pub const REMOVED_CATALOG: &str =
    "The `execute` tool is no longer available. Permitted tools are now available as direct tool calls.";

const NAMESPACES_INTRO: &str = "## Namespaces\n\nA namespace is not a tool. Call `search({ namespace })` to find its tools.";

fn standalone(block: &Block) -> bool {
    match block {
        Block::Other { .. } | Block::Unlisted { .. } | Block::More { .. } => true,
        Block::Tool { path, .. } => path.len() == 1,
        Block::Namespace { .. } => false,
    }
}

/// `section(title, body, separator, end)`.
fn section(title: &str, body: &str, separator: &str, end: &str) -> Option<String> {
    (!body.is_empty()).then(|| format!("{title}{separator}{body}{end}"))
}

/// The initial catalog instruction (`CodeModeInstructions.render`, keyed `core/codemode` upstream).
pub fn render(catalog: &Catalog) -> String {
    if catalog.blocks.is_empty() {
        return EMPTY_CATALOG.into();
    }
    let text = |keep: bool| {
        catalog.blocks.iter().filter(|block| standalone(block) == keep).map(Block::text).collect::<Vec<_>>().join("\n")
    };
    let mut parts = vec![catalog.header.clone()];
    parts.extend(section("## Tools\n", &text(true), "\n", ""));
    parts.extend(section(NAMESPACES_INTRO, &text(false), "\n", ""));
    parts.join("\n\n")
}

/// The instruction text when the catalog changes between steps (`CodeModeInstructions.update`): changed and new blocks
/// are sent as they are and removed ones by name, so the model ends up with exactly the blocks a fresh catalog shows. A
/// changed header or an empty side restates the whole catalog instead, as does a delta no shorter than that. `None`
/// when nothing the model was shown changed.
pub fn update(previous: &Catalog, current: &Catalog) -> Option<String> {
    if previous.blocks.is_empty() && current.blocks.is_empty() {
        return None;
    }
    let replacement = format!("Code Mode catalog updated. This catalog replaces the previous one:\n\n{}", render(current));
    if previous.blocks.is_empty() || current.blocks.is_empty() || previous.header != current.header {
        return Some(replacement);
    }
    // Map semantics: the last block of a key wins.
    let before: HashMap<String, &str> = previous.blocks.iter().map(|block| (block.key(), block.text())).collect();
    let after: HashSet<String> = current.blocks.iter().map(Block::key).collect();
    let upserted: Vec<&Block> =
        current.blocks.iter().filter(|block| before.get(&block.key()).copied() != Some(block.text())).collect();
    let removed: Vec<&Block> = previous.blocks.iter().filter(|block| !after.contains(&block.key())).collect();
    // A namespace is gone, taking the blocks under it along, only when its top-level namespace is. A nested one whose
    // line went under a listed top-level namespace may have been removed or may only have lost its description: the
    // blocks can't tell, so the model is told to search instead of not to call.
    let listed_top: HashSet<&str> = current
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Namespace { path, .. } if path.len() == 1 => Some(path[0].as_str()),
            _ => None,
        })
        .collect();
    let dropped: Vec<&[String]> = removed
        .iter()
        .filter_map(|block| match block {
            Block::Namespace { path, .. } => Some(path.as_slice()),
            _ => None,
        })
        .collect();
    let gone: Vec<String> =
        dropped.iter().filter(|path| !listed_top.contains(path[0].as_str())).map(|path| path.join(".")).collect();
    let unlisted_entries: Vec<String> =
        dropped.iter().filter(|path| listed_top.contains(path[0].as_str())).map(|path| path.join(".")).collect();
    // Named once: a gone namespace's nested ones go with it.
    let outer: Vec<String> =
        gone.iter().filter(|name| !gone.iter().any(|parent| name.starts_with(&format!("{parent}.")))).cloned().collect();
    let kept: Vec<&Block> = removed
        .iter()
        .copied()
        .filter(|block| {
            matches!(block, Block::Other { .. } | Block::More { .. })
                || !gone.iter().any(|name| block.joined().starts_with(&format!("{name}.")))
        })
        .collect();
    // Sent on their own, outside the namespace they sit under.
    let listed = |namespace: bool| -> String {
        upserted
            .iter()
            .filter(|block| matches!((block, namespace), (Block::Tool { .. }, false) | (Block::Namespace { .. }, true)))
            .map(|block| if block.path().is_some_and(|p| p.len() == 1) { block.text().to_string() } else { outdent(block.text()) })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let names = |unlisted: bool| -> String {
        kept.iter()
            .filter(|block| matches!((block, unlisted), (Block::Tool { .. }, false) | (Block::Unlisted { .. }, true)))
            .map(|block| tool_expression(&block.joined()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let heading = current.blocks.iter().find(|block| matches!(block, Block::Other { .. }));
    // Other tools are restated under their heading; with the heading gone, every line under it went too.
    let others: Vec<&Block> = upserted
        .iter()
        .copied()
        .filter(|block| matches!(block, Block::Unlisted { .. } | Block::Other { .. } | Block::More { .. }))
        .collect();
    let unlisted = if heading.is_none() { String::new() } else { names(true) };
    let quoted = |names: &[String]| names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
    let mut parts = vec!["Code Mode catalog updated.".to_string()];
    parts.extend(section("Added or updated tools (replaces any earlier signature):", &listed(false), "\n", ""));
    parts.extend(section("Added or updated namespaces (replaces any earlier entry):", &listed(true), "\n", ""));
    if let Some(heading) = heading.filter(|_| !others.is_empty()) {
        let mut lines = vec![heading.text()];
        lines.extend(others.iter().filter(|block| matches!(block, Block::Unlisted { .. })).map(|block| block.text()));
        lines.extend(others.iter().filter(|block| matches!(block, Block::More { .. })).map(|block| block.text()));
        parts.push(lines.join("\n"));
    }
    if heading.is_some() && kept.iter().any(|block| matches!(block, Block::More { .. })) {
        parts.push("Every other tool is listed now.".into());
    }
    if heading.is_none() && kept.iter().any(|block| matches!(block, Block::Other { .. })) {
        parts.push("No other tools are listed now.".into());
    }
    parts.extend(section("No longer listed (search before calling; the tool may be gone):", &unlisted, " ", "."));
    parts.extend(section("Signatures removed (search before calling; the tool may be gone):", &names(false), " ", "."));
    parts.extend(section("Namespaces no longer available (do not call):", &quoted(&outer), " ", "."));
    parts.extend(section("Namespace entries removed (search before calling):", &quoted(&unlisted_entries), " ", "."));
    if parts.len() == 1 {
        return None;
    }
    let text = parts.join("\n\n");
    Some(if utf16_len(&text) < utf16_len(&replacement) { text } else { replacement })
}

/// Builds the catalog inventory tree from a runtime catalog, namespace metadata, pinned paths and each path's
/// registration order (core's `CodeModeTool.catalog` + `renderCatalog`). A path not registered comes last.
pub fn inventory(
    catalog: &[ToolDescription],
    namespaces: &[(String, Option<String>)],
    pinned: &HashSet<String>,
    order: &HashMap<String, usize>,
) -> Vec<CatalogEntry> {
    #[derive(Default)]
    struct Node {
        tool: Option<CatalogTool>,
        namespace: Option<Option<String>>,
        children: Vec<(String, Node)>,
    }
    fn get<'a>(root: &'a mut Node, path: &str) -> &'a mut Node {
        let mut node = root;
        for name in path.split('.') {
            let i = match node.children.iter().position(|(n, _)| n == name) {
                Some(i) => i,
                None => {
                    node.children.push((name.to_string(), Node::default()));
                    node.children.len() - 1
                }
            };
            node = &mut node.children[i].1;
        }
        node
    }
    let mut root = Node::default();
    for (name, description) in namespaces {
        get(&mut root, name).namespace = Some(description.clone());
    }
    for tool in catalog {
        let node = get(&mut root, &tool.path);
        node.tool = Some(CatalogTool {
            name: tool.path.rsplit('.').next().unwrap_or(&tool.path).to_string(),
            description: tool.description.clone(),
            signature: tool.signature.clone(),
            pinned: Some(pinned.contains(&tool.path)),
            order: Some(order.get(&tool.path).copied().unwrap_or(order.len())),
        });
    }
    fn render_node(node: &Node) -> Vec<CatalogEntry> {
        let mut children: Vec<&(String, Node)> = node.children.iter().collect();
        children.sort_by(|a, b| js_cmp(&a.0, &b.0));
        let mut out = Vec::new();
        for (name, child) in children {
            let tools = render_node(child);
            let namespace = if child.namespace.is_none() && tools.is_empty() {
                None
            } else {
                Some(CatalogEntry::Namespace(CatalogNamespace {
                    name: name.clone(),
                    description: child.namespace.clone().flatten(),
                    tools,
                }))
            };
            match (&child.tool, namespace) {
                (None, None) => {}
                (None, Some(ns)) => out.push(ns),
                (Some(t), None) => out.push(CatalogEntry::Tool(t.clone())),
                (Some(t), Some(ns)) => {
                    out.push(CatalogEntry::Tool(t.clone()));
                    out.push(ns);
                }
            }
        }
        out
    }
    render_node(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indents_like_a_multiline_regex() {
        assert_eq!(indent("a\nb"), "  a\n  b");
        assert_eq!(indent("a\n"), "  a\n  ");
        assert_eq!(indent("a\r\nb"), "  a\r  \n  b");
        assert_eq!(outdent("  a\n    b\nc"), "a\n  b\nc");
        assert_eq!(legacy_top_level("  - x\n    // y\n  z"), "- x\n  // y\n  z");
        assert_eq!(
            legacy_nested("  - x({\n  id: string,\n}) // X.\n    // More."),
            "  - x({\n    id: string,\n  }) // X.\n    // More."
        );
    }

    #[test]
    fn takes_the_first_sentence() {
        assert_eq!(sentence_of("Plugin. It does things."), "Plugin.");
        assert_eq!(sentence_of("  Read v1.2 files!\nMore."), "Read v1.2 files!");
        assert_eq!(sentence_of("No end"), "No end");
        assert_eq!(sentence_of("Odd.end here"), "Odd.end here");
        assert_eq!(sentence_of(""), "");
    }

    #[test]
    fn estimates_like_math_round() {
        assert_eq!(estimate(""), 0);
        assert_eq!(estimate("a"), 0);
        assert_eq!(estimate("ab"), 1);
        assert_eq!(estimate("abcdef"), 2);
        assert_eq!(estimate("abcdefg"), 2);
    }
}
