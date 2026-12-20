//! The Code Mode catalog as blocks (2.6.4, #68798): builds, renders, updates and the decoding of catalogs stored
//! before blocks, against goldens produced by upstream core 2.6.4 (`packages/core/src/codemode/{catalog,
//! instructions}.ts`), regenerated with
//! `bun tests/recorder/gen-catalog-golden.ts <opencode-2.6.4> tests/fixtures/catalog-golden.json <out>`, and the
//! tests of upstream's `catalog.test.ts`, its seeded property test included.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use oc_codemode::catalog::{self, build, render, update, Block, Catalog, CatalogEntry, CatalogNamespace, CatalogTool};
use oc_codemode::tool_runtime::tool_expression;
use regex::Regex;
use serde_json::{json, Value as Json};

fn golden() -> Json {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog-golden.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The golden's texts leave the header out, as `<header>`.
fn bare(text: &str) -> String {
    text.replacen(&catalog::header(), "<header>", 1)
}

#[test]
fn builds_and_renders_match_upstream() {
    let g = golden();
    assert_eq!(catalog::header(), g["header"].as_str().unwrap());
    let mut rendered = 0;
    for (name, case) in g["catalogs"].as_object().unwrap() {
        let inventory: Vec<CatalogEntry> = serde_json::from_value(g["inventories"][name].clone()).unwrap();
        let catalog = build(&inventory);
        // The stored catalog is hashed: its JSON, key order included, must be upstream's.
        assert_eq!(serde_json::to_value(&catalog.blocks).unwrap(), case["blocks"], "blocks {name}");
        if let Some(text) = case["render"].as_str() {
            assert_eq!(bare(&render(&catalog)), text, "render {name}");
            rendered += 1;
        }
    }
    assert!(rendered >= 9, "{rendered}");
}

#[test]
fn updates_match_upstream() {
    let g = golden();
    let catalog = |key: &Json| -> Catalog {
        build(&serde_json::from_value::<Vec<CatalogEntry>>(g["inventories"][key.as_str().unwrap()].clone()).unwrap())
    };
    let (mut deltas, mut silent) = (0, 0);
    for case in g["updates"].as_array().unwrap() {
        let text = update(&catalog(&case["previous"]), &catalog(&case["current"])).map(|text| bare(&text));
        assert_eq!(text.as_deref(), case["text"].as_str(), "update {} -> {}", case["previous"], case["current"]);
        deltas += usize::from(text.as_ref().is_some_and(|t| !t.contains("This catalog replaces the previous one")));
        silent += usize::from(text.is_none());
    }
    assert!(deltas > 50 && silent > 10, "{deltas} {silent}");
}

/// `fromLegacy`: a catalog stored before blocks (2.2.7 to 2.5.1) decodes into the new layout, renders as upstream
/// renders it, and updates to the fresh catalog.
#[test]
fn legacy_catalogs_decode_like_upstream() {
    let g = golden();
    let mut checked = 0;
    for case in g["legacy"].as_array().unwrap() {
        let key = case["key"].as_str().unwrap();
        let decoded = Catalog::decode(&case["summary"]).unwrap_or_else(|| panic!("{key} does not decode"));
        assert_eq!(serde_json::to_value(&decoded.blocks).unwrap(), case["blocks"], "blocks {key}");
        assert_eq!(decoded.header, catalog::header(), "{key}");
        assert_eq!(bare(&render(&decoded)), case["render"].as_str().unwrap(), "render {key}");
        let inventory: Vec<CatalogEntry> =
            serde_json::from_value(g["inventories"][case["inventory"].as_str().unwrap()].clone()).unwrap();
        let text = update(&decoded, &build(&inventory)).map(|text| bare(&text));
        assert_eq!(text.as_deref(), case["update"].as_str(), "update {key}");
        checked += 1;
    }
    assert!(checked >= 35, "{checked}");
}

/// A summary stored by 2.2.5 (`count`/`shown`, no namespace `tools`) decodes as neither layout, so the session is sent
/// the whole catalog again; unknown keys alone do not fail it.
#[test]
fn old_summaries_do_not_decode() {
    let old = json!({"total": 1, "shown": 1, "namespaces": [{"name": "a", "count": 1, "entries": []}]});
    assert!(Catalog::decode(&old).is_none());
    let extra = json!({"total": 1, "shown": 1, "namespaces": [{"name": "a", "tools": ["a.b"], "entries": [], "count": 1}]});
    assert!(Catalog::decode(&extra).is_some());
    // A stored catalog round-trips.
    let catalog = build(&world());
    assert_eq!(Catalog::decode(&serde_json::to_value(&catalog).unwrap()), Some(catalog));
}

// The fixtures of catalog.test.ts.

fn tool(name: &str, description: &str) -> CatalogEntry {
    CatalogEntry::Tool(CatalogTool {
        name: name.into(),
        description: description.into(),
        signature: format!("tools.{name}({{\n  q: string,\n}}): Promise<string>"),
        pinned: Some(false),
        order: None,
    })
}

fn pinned(path: &str, description: &str) -> CatalogEntry {
    CatalogEntry::Tool(CatalogTool {
        name: path.rsplit('.').next().unwrap().into(),
        description: description.into(),
        signature: format!("tools.{path}({{\n  id: string,\n}}): Promise<string>"),
        pinned: Some(true),
        order: None,
    })
}

fn namespace(name: &str, tools: Vec<CatalogEntry>, description: Option<&str>) -> CatalogEntry {
    CatalogEntry::Namespace(CatalogNamespace { name: name.into(), description: description.map(Into::into), tools })
}

fn ordered(entry: CatalogEntry, order: usize) -> CatalogEntry {
    match entry {
        CatalogEntry::Tool(tool) => CatalogEntry::Tool(CatalogTool { order: Some(order), ..tool }),
        other => other,
    }
}

fn pin(entry: CatalogEntry, pinned: bool) -> CatalogEntry {
    match entry {
        CatalogEntry::Tool(tool) => CatalogEntry::Tool(CatalogTool { pinned: Some(pinned), ..tool }),
        other => other,
    }
}

fn name_of(entry: &CatalogEntry) -> &str {
    match entry {
        CatalogEntry::Tool(tool) => &tool.name,
        CatalogEntry::Namespace(namespace) => &namespace.name,
    }
}

fn rendered(tools: &[CatalogEntry]) -> String {
    render(&build(tools))
}

fn updated(previous: &[CatalogEntry], current: &[CatalogEntry]) -> Option<String> {
    update(&build(previous), &build(current))
}

/// A stored catalog with another header, as one written by an earlier release.
fn with_header(catalog: Catalog, header: &str) -> Catalog {
    Catalog { header: header.into(), ..catalog }
}

/// Everything after the header and its `search` signature.
fn listing(text: &str) -> &str {
    match text.find("\n\n## ") {
        Some(at) => &text[at + 2..],
        None => &text[1.min(text.len())..],
    }
}

fn world() -> Vec<CatalogEntry> {
    vec![
        pinned("read", "Read a file."),
        tool("generate_image", "Generate an image."),
        tool("approve_alert", "Approve an alert."),
        namespace(
            "opencode",
            vec![
                pinned("opencode.session_create", "Create a session.\nReturns its ID."),
                tool("models", "List models."),
                namespace("session", vec![pinned("opencode.session.move", "Move a session.")], None),
                namespace("worktree", vec![tool("list", "List worktrees.")], Some("Worktree tools.")),
            ],
            Some("Manage OpenCode."),
        ),
        namespace("github", vec![tool("get_issue", "Get an issue."), tool("list_prs", "List pull requests.")], None),
        namespace("browser", vec![], Some("Drive the desktop browser.")),
    ]
}

// catalog.test.ts "lists tools with signatures, other top-level tools with a sentence each, and namespaces with their
// descriptions".
#[test]
fn lists_signatures_other_tools_and_namespaces() {
    let text = rendered(&world());
    assert_eq!(
        listing(&text),
        [
            "## Tools",
            "",
            "- tools.read({",
            "  id: string,",
            "}): Promise<string> // Read a file.",
            "Other tools (look up the signature with `search(...)` before calling):",
            "- tools.approve_alert // Approve an alert.",
            "- tools.generate_image // Generate an image.",
            "",
            "## Namespaces",
            "",
            "A namespace is not a tool. Call `search({ namespace })` to find its tools.",
            "- github",
            "- opencode // Manage OpenCode. (more: search)",
            "  - tools.opencode.session.move({",
            "    id: string,",
            "  }): Promise<string> // Move a session.",
            "  - tools.opencode.session_create({",
            "    id: string,",
            "  }): Promise<string> // Create a session.",
            "    // Returns its ID.",
            "  - opencode.worktree // Worktree tools.",
        ]
        .join("\n")
    );
    assert!(!listing(&text).contains("get_issue"));
    assert!(!listing(&text).contains("browser"));
    assert_eq!(
        listing(&rendered(&[namespace("github", vec![pinned("github.get_issue", "Get an issue.")], None)])),
        [
            "## Namespaces",
            "",
            "A namespace is not a tool. Call `search({ namespace })` to find its tools.",
            "- github",
            "  - tools.github.get_issue({",
            "    id: string,",
            "  }): Promise<string> // Get an issue.",
        ]
        .join("\n")
    );
}

// catalog.test.ts "lists other top-level tools up to a size budget, so changes past it send nothing".
#[test]
fn lists_other_tools_up_to_a_budget() {
    let many: Vec<CatalogEntry> =
        (0..1_000).map(|index| tool(&format!("plugin_{index:04}"), "Plugin. It does things.")).collect();
    let text = rendered(&many);
    let lines: Vec<&str> = listing(&text).split('\n').collect();
    assert_eq!(
        lines[..4],
        ["## Tools", "", "Other tools (look up the signature with `search(...)` before calling):", "- tools.plugin_0000 // Plugin."]
    );
    assert_eq!(*lines.last().unwrap(), "More tools aren't listed here: find them with `search(...)`.");
    // About 2,000 tokens of lines, at 4 characters a token.
    let shown: Vec<&str> = lines.iter().copied().filter(|line| line.starts_with("- tools.")).collect();
    assert!(shown.concat().len() as f64 / 4.0 <= 2_000.0);
    assert!(shown.len() < 1_000);
    let mut more = many.clone();
    more.push(tool("plugin_9999", "Plugin."));
    assert_eq!(updated(&many, &more), None);
    assert_eq!(updated(&many, &many[..many.len() - 1]), None);
    // The marker comes and goes only when the list stops or starts fitting.
    let fitting = &many[..shown.len()];
    assert_eq!(
        updated(fitting, &many).as_deref(),
        Some(
            "Code Mode catalog updated.\n\nOther tools (look up the signature with `search(...)` before calling):\nMore tools aren't listed here: find them with `search(...)`."
        )
    );
    assert_eq!(updated(&many, fitting).as_deref(), Some("Code Mode catalog updated.\n\nEvery other tool is listed now."));
}

// catalog.test.ts "keeps the first-registered other top-level tools within the budget, in an order that doesn't
// depend on load order".
#[test]
fn keeps_the_first_registered_other_tools() {
    let plugins: Vec<CatalogEntry> =
        (0..400).map(|index| ordered(tool(&format!("a_plugin_{index:03}"), "Plugin."), 10 + index)).collect();
    let builtins = [ordered(tool("generate_image", "Generate an image."), 1), ordered(tool("cd", "Change directory."), 0)];
    let all: Vec<CatalogEntry> = plugins.iter().chain(&builtins).cloned().collect();
    let text = rendered(&all);
    assert!(listing(&text).contains("- tools.cd // Change directory.\n- tools.generate_image // Generate an image."));
    assert!(listing(&text).contains("More tools aren't listed here"));
    assert!(!listing(&text).contains("a_plugin_399"));
    // Within the budget, plugins loading in another order sends nothing. Past it, a new order can change which fit.
    let few: Vec<CatalogEntry> = plugins[..50].iter().chain(&builtins).cloned().collect();
    let reordered: Vec<CatalogEntry> = few
        .iter()
        .map(|entry| match entry {
            CatalogEntry::Tool(tool) => ordered(entry.clone(), 200 - tool.order.unwrap()),
            other => other.clone(),
        })
        .collect();
    assert_eq!(updated(&few, &reordered), None);
}

// catalog.test.ts "renders only the no-tools notice for an empty catalog".
#[test]
fn renders_only_the_notice_for_an_empty_catalog() {
    assert_eq!(rendered(&[namespace("browser", vec![], Some("Drive the desktop browser."))]), catalog::EMPTY_CATALOG);
}

// catalog.test.ts "reads a catalog stored before blocks in the new layout".
#[test]
fn reads_a_catalog_stored_before_blocks() {
    let legacy = json!({
        "total": 6,
        "namespaces": [
            { "name": "classify", "tools": ["classify"], "entries": [] },
            { "name": "github", "tools": ["github.a", "github.b"], "entries": [] },
            {
                "name": "opencode",
                "description": "Manage OpenCode.",
                "tools": ["opencode.models", "opencode.session_create"],
                "entries": [{
                    "path": "opencode.session_create",
                    "line": "  - tools.opencode.session_create({\n  id: string,\n}) // Create.\n    // More.",
                }],
            },
            {
                "name": "read",
                "tools": ["read"],
                "entries": [{ "path": "read", "line": "  - tools.read({\n  path: string,\n}) // Read.\n    // More." }],
            },
        ],
    });
    assert_eq!(
        listing(&render(&Catalog::decode(&legacy).unwrap())),
        [
            "## Tools",
            "",
            "- tools.read({",
            "  path: string,",
            "}) // Read.",
            "  // More.",
            "Other tools (look up the signature with `search(...)` before calling):",
            "- tools.classify",
            "",
            "## Namespaces",
            "",
            "A namespace is not a tool. Call `search({ namespace })` to find its tools.",
            "- github",
            "- opencode // Manage OpenCode. (more: search)",
            "  - tools.opencode.session_create({",
            "    id: string,",
            "  }) // Create.",
            "    // More.",
        ]
        .join("\n")
    );
    assert_eq!(Catalog::decode(&json!({ "total": 0, "namespaces": [] })), Some(build(&[])));
}

// catalog.test.ts "says nothing when unpinned tools change inside namespaces that already have some".
#[test]
fn says_nothing_when_unpinned_namespaced_tools_change() {
    let github = namespace("github", vec![tool("get_issue", "Get an issue."), tool("search_code", "Search code.")], None);
    let mut current: Vec<CatalogEntry> = world().into_iter().filter(|entry| name_of(entry) != "github").collect();
    current.push(github);
    assert_eq!(updated(&world(), &current), None);
}

// catalog.test.ts "sends new and changed blocks grouped by kind, outside the namespace they sit under".
#[test]
fn sends_new_and_changed_blocks_grouped_by_kind() {
    let mut current: Vec<CatalogEntry> = world().into_iter().filter(|entry| name_of(entry) != "opencode").collect();
    current.extend([
        namespace(
            "opencode",
            vec![
                pinned("opencode.session_create", "Create a session.\nReturns its ID."),
                pinned("opencode.models", "List models."),
                namespace("session", vec![pinned("opencode.session.move", "Move a session.")], None),
                namespace("worktree", vec![tool("list", "List worktrees.")], Some("Worktree tools.")),
            ],
            Some("Manage OpenCode."),
        ),
        namespace("linear", vec![tool("issue", "Get an issue.")], None),
        tool("cd", "Change directory. It loads AGENTS.md."),
        tool("generate_image", "Generate or edit an image."),
    ]);
    assert_eq!(
        updated(&world(), &current).as_deref(),
        Some(
            [
                "Code Mode catalog updated.",
                "Added or updated tools (replaces any earlier signature):\n- tools.opencode.models({\n  id: string,\n}): Promise<string> // List models.",
                "Added or updated namespaces (replaces any earlier entry):\n- linear\n- opencode // Manage OpenCode.",
                "Other tools (look up the signature with `search(...)` before calling):\n- tools.cd // Change directory.\n- tools.generate_image // Generate or edit an image.",
            ]
            .join("\n\n")
            .as_str()
        )
    );
}

// catalog.test.ts "marks a namespace that stops showing all its tools, and back".
#[test]
fn marks_a_namespace_that_stops_showing_all_its_tools() {
    let github = |shown: bool| {
        vec![namespace(
            "github",
            vec![pin(pinned("github.get_issue", "Get an issue."), shown), pinned("github.create", "Create.")],
            None,
        )]
    };
    assert_eq!(
        updated(&github(true), &github(false)).as_deref(),
        Some(
            [
                "Code Mode catalog updated.",
                "Added or updated namespaces (replaces any earlier entry):\n- github (more: search)",
                "Signatures removed (search before calling; the tool may be gone): tools.github.get_issue.",
            ]
            .join("\n\n")
            .as_str()
        )
    );
    assert!(updated(&github(false), &github(true))
        .unwrap()
        .ends_with("Added or updated namespaces (replaces any earlier entry):\n- github"));
}

// catalog.test.ts "names removed listings and folds a gone namespace's listings into it, nested ones included".
#[test]
fn names_removed_listings_and_folds_gone_namespaces() {
    let current = vec![
        tool("approve_alert", "Approve an alert."),
        tool("generate_image", "Generate an image."),
        namespace("github", vec![tool("get_issue", "Get an issue.")], None),
    ];
    let with_read: Vec<CatalogEntry> = std::iter::once(pinned("read", "Read a file.")).chain(current.clone()).collect();
    assert_eq!(
        updated(&world(), &with_read).as_deref(),
        Some("Code Mode catalog updated.\n\nNamespaces no longer available (do not call): `opencode`.")
    );
    // Unpinning a top-level tool replaces its line; removing an unlisted one names it.
    let unpinned: Vec<CatalogEntry> =
        std::iter::once(tool("read", "Read a file.")).chain(current[1..].iter().cloned()).collect();
    assert_eq!(
        updated(&world(), &unpinned).as_deref(),
        Some(
            [
                "Code Mode catalog updated.",
                "Other tools (look up the signature with `search(...)` before calling):\n- tools.read // Read a file.",
                "No longer listed (search before calling; the tool may be gone): tools.approve_alert.",
                "Namespaces no longer available (do not call): `opencode`.",
            ]
            .join("\n\n")
            .as_str()
        )
    );
    let without_worktree: Vec<CatalogEntry> = world()
        .into_iter()
        .map(|entry| match entry {
            CatalogEntry::Namespace(namespace) if namespace.name == "opencode" => CatalogEntry::Namespace(CatalogNamespace {
                tools: namespace.tools.into_iter().filter(|item| name_of(item) != "worktree").collect(),
                ..namespace
            }),
            other => other,
        })
        .collect();
    assert_eq!(
        updated(&world(), &without_worktree).as_deref(),
        Some("Code Mode catalog updated.\n\nNamespace entries removed (search before calling): `opencode.worktree`.")
    );
    let dashed = |pinned: bool| {
        let resolve = CatalogEntry::Tool(CatalogTool {
            name: "resolve".into(),
            description: "Resolve.".into(),
            signature: "tools[\"context-7\"].resolve()".into(),
            pinned: Some(pinned),
            order: None,
        });
        namespace("context-7", vec![resolve, tool("query", "Query.")], None)
    };
    assert_eq!(
        updated(&[dashed(true)], &[dashed(false)]).as_deref(),
        Some(
            "Code Mode catalog updated.\n\nAdded or updated namespaces (replaces any earlier entry):\n- context-7\n\nSignatures removed (search before calling; the tool may be gone): tools[\"context-7\"].resolve."
        )
    );
    let namespaces: Vec<CatalogEntry> =
        world().into_iter().filter(|entry| matches!(entry, CatalogEntry::Namespace(_))).collect();
    assert!(updated(&world(), &namespaces).unwrap().contains("No other tools are listed now."));
}

// catalog.test.ts "keeps a nested namespace's tools when only its own line goes".
#[test]
fn keeps_a_nested_namespaces_tools_when_its_line_goes() {
    let session = |description: Option<&str>| {
        vec![namespace(
            "opencode",
            vec![
                pinned("opencode.models", "List models."),
                namespace("session", vec![pinned("opencode.session.move", "Move a session.")], description),
            ],
            Some("Manage OpenCode."),
        )]
    };
    assert_eq!(
        updated(&session(Some("Sessions.")), &session(None)).as_deref(),
        Some("Code Mode catalog updated.\n\nNamespace entries removed (search before calling): `opencode.session`.")
    );
    assert_eq!(
        updated(&session(None), &session(Some("Sessions."))).as_deref(),
        Some("Code Mode catalog updated.\n\nAdded or updated namespaces (replaces any earlier entry):\n- opencode.session // Sessions.")
    );
}

// catalog.test.ts "tells the model to search, not to stop calling, when a nested namespace with only unlisted tools
// loses its line".
#[test]
fn a_nested_namespace_with_unlisted_tools_loses_its_line() {
    let deep = |description: Option<&str>| {
        vec![namespace(
            "a",
            vec![namespace("b", vec![namespace("c", vec![tool("run", "Run.")], description)], Some("B tools."))],
            Some("A tools."),
        )]
    };
    assert_eq!(
        updated(&deep(Some("C tools.")), &deep(None)).as_deref(),
        Some("Code Mode catalog updated.\n\nNamespace entries removed (search before calling): `a.b.c`.")
    );
    // With the top-level namespace gone, its nested ones go with it.
    assert!(updated(&deep(Some("C tools.")), &[tool("other", "Other.")])
        .unwrap()
        .contains("Namespaces no longer available (do not call): `a`."));
}

// catalog.test.ts "restates the whole catalog when its header changed or either side is empty".
#[test]
fn restates_the_catalog_when_its_header_changed_or_a_side_is_empty() {
    let catalog = build(&world());
    assert_eq!(
        update(&with_header(catalog.clone(), "# Code Mode\n\nOlder wording."), &catalog),
        Some(format!("Code Mode catalog updated. This catalog replaces the previous one:\n\n{}", rendered(&world())))
    );
    assert!(updated(&[], &world()).unwrap().contains("This catalog replaces the previous one:\n\n# Code Mode"));
    assert!(updated(&world(), &[]).unwrap().contains("No Code Mode tools are currently available."));
}

/// A top-level tool has one key whether it's listed with its signature or without.
#[test]
fn a_top_level_tool_has_one_key() {
    let path = vec!["read".to_string()];
    assert_eq!(Block::Tool { path: path.clone(), text: String::new() }.key(), "tool:read");
    assert_eq!(Block::Unlisted { path, text: String::new() }.key(), "tool:read");
    assert_eq!(Block::Other { text: String::new() }.key(), "other");
}

// What the model holds after reading a catalog and its updates: block text by key. Upserts are block texts (sent one
// level up when they sit under a namespace) and removals name keys, so reading is a total inverse of rendering.
type Belief = BTreeMap<String, String>;

struct Reader {
    tool: Regex,
    name: Regex,
    starts: Regex,
    segment: Regex,
    unlisted: Regex,
    expression: Regex,
    quoted: Regex,
}

impl Reader {
    fn new() -> Reader {
        let expression = r#"tools(?:\.[A-Za-z0-9_$]+|\["[^"]+"\])+"#;
        Reader {
            tool: Regex::new(&format!(r"^ {{0,2}}- ({expression})(?:\(| //|$)")).unwrap(),
            name: Regex::new(r"^ {0,2}- ([A-Za-z0-9_.-]+)(?: //| \(|$)").unwrap(),
            starts: Regex::new(r"^ {0,2}- ").unwrap(),
            segment: Regex::new(r#"\.([A-Za-z0-9_$]+)|\["([^"]+)"\]"#).unwrap(),
            unlisted: Regex::new(&format!(r"^- {expression}(?: //|$)")).unwrap(),
            expression: Regex::new(expression).unwrap(),
            quoted: Regex::new(r"`([^`]+)`").unwrap(),
        }
    }

    fn path(&self, expression: &str) -> String {
        self.segment
            .captures_iter(expression)
            .map(|found| found.get(1).or(found.get(2)).unwrap().as_str().to_string())
            .collect::<Vec<_>>()
            .join(".")
    }

    fn key_of(&self, line: &str) -> String {
        if let Some(found) = self.tool.captures(line) {
            return format!("tool:{}", self.path(&found[1]));
        }
        if line.starts_with("Other tools (look up") {
            return "other".into();
        }
        if line.starts_with("More tools aren't listed here") {
            return "more".into();
        }
        if let Some(found) = self.name.captures(line) {
            return format!("namespace:{}", &found[1]);
        }
        panic!("not a listing: {line}")
    }

    fn starts(&self, line: &str) -> bool {
        self.starts.is_match(line)
            || line.starts_with("Other tools (look up")
            || line.starts_with("More tools aren't listed here")
    }

    fn blocks(&self, lines: &[&str], indented: bool) -> Vec<(String, String)> {
        let mut result: Vec<(String, String)> = Vec::new();
        for line in lines {
            if self.starts(line) {
                result.push((self.key_of(line), line.to_string()));
            } else {
                let last = result.last_mut().unwrap_or_else(|| panic!("no listing before: {lines:?}"));
                last.1 = format!("{}\n{line}", last.1);
            }
        }
        // Updates send nested blocks one level up; the catalog shows them under their namespace.
        result
            .into_iter()
            .map(|(key, text)| {
                let nested = key != "other" && key != "more" && key[key.find(':').unwrap() + 1..].contains('.');
                let text = if !indented && nested {
                    text.split('\n').map(|line| format!("  {line}")).collect::<Vec<_>>().join("\n")
                } else {
                    text
                };
                (key, text)
            })
            .collect()
    }

    fn read(&self, belief: &mut Belief, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.contains("No Code Mode tools are currently available") {
            return belief.clear();
        }
        if text.starts_with("# Code Mode") || text.contains("This catalog replaces the previous one:") {
            belief.clear();
            let lines: Vec<&str> = listing(text)
                .split('\n')
                .filter(|line| !line.is_empty() && !line.starts_with("## ") && !line.starts_with("A namespace is not a tool."))
                .collect();
            for (key, block) in self.blocks(&lines, true) {
                belief.insert(key, block);
            }
            return;
        }
        for paragraph in text.split("\n\n") {
            let lines: Vec<&str> = paragraph.split('\n').collect();
            let first = lines[0];
            if first.starts_with("Added or updated") {
                for (key, block) in self.blocks(&lines[1..], false) {
                    belief.insert(key, block);
                }
            }
            if first.starts_with("Other tools (look up") {
                for (key, block) in self.blocks(&lines, false) {
                    belief.insert(key, block);
                }
            }
            if first == "No other tools are listed now." {
                belief.retain(|key, block| !(key == "other" || key == "more" || self.unlisted.is_match(block)));
            }
            if first == "Every other tool is listed now." {
                belief.remove("more");
            }
            if first.starts_with("No longer listed (") || first.starts_with("Signatures removed") {
                for found in self.expression.find_iter(first) {
                    belief.remove(&format!("tool:{}", self.path(found.as_str())));
                }
            }
            if first.starts_with("Namespace entries removed") {
                for found in self.quoted.captures_iter(first) {
                    belief.remove(&format!("namespace:{}", &found[1]));
                }
            }
            if first.starts_with("Namespaces no longer available") {
                for found in self.quoted.captures_iter(first) {
                    let name = &found[1];
                    belief.retain(|key, _| {
                        !(*key == format!("namespace:{name}")
                            || key.starts_with(&format!("namespace:{name}."))
                            || key.starts_with(&format!("tool:{name}.")))
                    });
                }
            }
        }
    }
}

/// Upstream's small deterministic PRNG, computed in doubles as JavaScript does, so a seed makes the same sequence.
struct Random(f64);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 = (self.0 * 1_103_515_245.0 + 12_345.0) % 2_147_483_648.0;
        self.0 / 2_147_483_648.0
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[(self.next() * items.len() as f64).floor() as usize].clone()
    }
}

#[derive(Clone)]
struct State {
    version: usize,
    pinned: bool,
    description: String,
}

/// A namespace, or the catalog's root; its maps keep JavaScript `Map` order.
#[derive(Clone, Default)]
struct Space {
    description: Option<String>,
    tools: IndexMap<String, State>,
    nested: IndexMap<String, Space>,
}

fn space_tools(space: &Space, parent: &str) -> Vec<CatalogEntry> {
    let tools = space.tools.iter().map(|(name, state)| {
        CatalogEntry::Tool(CatalogTool {
            name: name.clone(),
            description: state.description.clone(),
            pinned: Some(state.pinned),
            signature: format!(
                "{}({{\n  v{}: string,\n}}): Promise<string>",
                tool_expression(&format!("{parent}{name}")),
                state.version
            ),
            order: None,
        })
    });
    let nested = space.nested.iter().map(|(name, nested)| {
        CatalogEntry::Namespace(CatalogNamespace {
            name: name.clone(),
            description: nested.description.clone(),
            tools: space_tools(nested, &format!("{parent}{name}.")),
        })
    });
    tools.chain(nested).collect()
}

fn signatures(space: &Space, parent: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = space
        .tools
        .iter()
        .map(|(key, item)| (format!("- {}({{", tool_expression(&format!("{parent}{key}"))), item.pinned))
        .collect();
    for (key, nested) in &space.nested {
        out.extend(signatures(nested, &format!("{parent}{key}.")));
    }
    out
}

fn has(space: &Space) -> bool {
    !space.tools.is_empty() || space.nested.values().any(has)
}

fn folded(space: &Space) -> Vec<State> {
    let mut out: Vec<State> = space.tools.values().cloned().collect();
    for nested in space.nested.values() {
        if nested.description.as_deref().is_none_or(str::is_empty) {
            out.extend(folded(nested));
        }
    }
    out
}

/// Each listed namespace, and whether some of its own tools (or those of nested ones folded into it) aren't shown.
fn markers(space: &Space, parent: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (key, nested) in &space.nested {
        if has(nested) && (parent.is_empty() || nested.description.as_deref().is_some_and(|d| !d.is_empty())) {
            let items = folded(nested);
            out.push((format!("{parent}{key}"), items.iter().any(|item| !item.pinned) && items.iter().any(|item| item.pinned)));
        }
        out.extend(markers(nested, &format!("{parent}{key}.")));
    }
    out
}

/// Which space a change applies to: the root, the namespace `top`, or its nested `session`.
fn space_of<'a>(root: &'a mut Space, which: usize, top: &str) -> Option<&'a mut Space> {
    match which {
        0 => Some(root),
        1 => root.nested.get_mut(top),
        _ => root.nested.get_mut(top)?.nested.get_mut("session"),
    }
}

/// The seeds whose update texts the golden holds, from upstream's run of the same sequences.
const TRACE_SEEDS: u32 = 15;

/// catalog.test.ts "catalog updates match a fresh catalog": the catalog's spec. For seeded random sequences of
/// inventory changes (top-level and namespaced tools added, removed, renamed, pinned, unpinned, or with a new
/// signature or description; namespaces and nested namespaces added, removed or redescribed, including a nested one
/// losing its description while its tools stay; bursts past the size budget; an empty catalog; a header change; a
/// client detaching and attaching again between two steps), at every step:
/// 1. Reading the baseline and every update gives exactly the blocks a fresh render shows.
/// 2. Rendering is readable back into the blocks it came from.
/// 3. An update says something exactly when something visible changed.
/// 4. Only pinned tools are shown with a signature.
/// 5. A namespace is marked exactly when it shows some of its tools but not all.
/// 6. The "more tools" line shows exactly when some unpinned top-level tools aren't listed, and the listed ones stay
///    within about 2,000 tokens.
/// 7. Fewer than 10% of updates restate the whole catalog.
///
/// For its first seeds, each update's text is also upstream's.
#[test]
fn catalog_updates_match_a_fresh_catalog() {
    let g = golden();
    let reader = Reader::new();
    let others = Regex::new(r"^- tools\S* // ").unwrap();
    let more_suffix = Regex::new(r" \(more: search\)$").unwrap();
    let (mut replacements, mut updates, mut steps, mut over_budget) = (0usize, 0usize, 0usize, 0usize);
    for seed in 1..=300u32 {
        let trace: Option<Vec<Option<String>>> =
            (seed <= TRACE_SEEDS).then(|| serde_json::from_value(g["trace"][seed.to_string()].clone()).unwrap());
        let mut traced = 0;
        let mut random = Random(f64::from(seed));
        let mut root = Space::default();
        root.tools.insert("read".into(), State { version: 0, pinned: true, description: "Read a file.\nWith pages.".into() });
        root.tools.insert("cd".into(), State { version: 0, pinned: false, description: "Change directory.".into() });
        let mut opencode = Space { description: Some("Manage OpenCode.".into()), ..Default::default() };
        opencode.tools.insert("session_create".into(), State { version: 0, pinned: true, description: "Create a session.".into() });
        root.nested.insert("opencode".into(), opencode);
        let mut header = catalog::header();
        let build_at = |root: &Space, header: &str| with_header(build(&space_tools(root, "")), header);
        let mut previous = build_at(&root, &header);
        let mut belief = Belief::new();
        reader.read(&mut belief, &render(&previous));
        for step in 0..25usize {
            let top: &str = random.pick(&["opencode", "github", "cua-driver", "machine"]);
            let which: usize = random.pick(&[0, 0, 1, 2]);
            let name: &str =
                random.pick(&["read", "cd", "classify", "generate_image", "approve_alert", "plugin_tool", "t1", "t2"]);
            let change: &str = random.pick(&[
                "add",
                "add",
                "remove",
                "rename",
                "pin",
                "signature",
                "description",
                "namespace",
                "namespace",
                "namespace-description",
                "nested",
                "nested-description",
                "burst",
                "clear",
                "header",
                "detach",
            ]);
            let exists = space_of(&mut root, which, top).is_some();
            let has_state = space_of(&mut root, which, top).is_some_and(|space| space.tools.contains_key(name));
            if change == "add" && exists && !has_state {
                let pinned = random.next() < 0.3;
                space_of(&mut root, which, top)
                    .unwrap()
                    .tools
                    .insert(name.into(), State { version: 0, pinned, description: format!("{name} tool") });
            }
            if has_state {
                let space = space_of(&mut root, which, top).unwrap();
                match change {
                    "remove" => {
                        space.tools.shift_remove(name);
                    }
                    "rename" => {
                        let state = space.tools.shift_remove(name).unwrap();
                        space.tools.insert(format!("{name}_v{step}"), state);
                    }
                    "pin" => {
                        let item = &mut space.tools[name];
                        item.pinned = !item.pinned;
                    }
                    "signature" => space.tools[name].version += 1,
                    "description" => space.tools[name].description = format!("{name} {step}\nline {step}"),
                    _ => {}
                }
            }
            if change == "namespace" && root.nested.contains_key(top) {
                root.nested.shift_remove(top);
            } else if change == "namespace" {
                let description = (random.next() < 0.5).then(|| format!("{top} tools"));
                let pinned = random.next() < 0.3;
                let mut space = Space { description, ..Default::default() };
                space.tools.insert(name.into(), State { version: 0, pinned, description: name.into() });
                root.nested.insert(top.into(), space);
            }
            if change == "namespace-description" && root.nested.contains_key(top) {
                let description = if random.next() < 0.3 { None } else { Some(format!("{top} {step}")) };
                root.nested[top].description = description;
            }
            if change == "nested" && root.nested.contains_key(top) {
                if root.nested[top].nested.contains_key("session") && random.next() < 0.5 {
                    root.nested[top].nested.shift_remove("session");
                } else {
                    let description = (random.next() < 0.5).then(|| format!("Sessions {step}"));
                    let pinned = random.next() < 0.5;
                    let mut session = Space { description, ..Default::default() };
                    session.tools.insert("move".into(), State { version: step, pinned, description: "Move.".into() });
                    root.nested[top].nested.insert("session".into(), session);
                }
            }
            // A nested namespace gains or loses its own line while its tools stay.
            if change == "nested-description" {
                if let Some(session) = root.nested.get_mut(top).and_then(|space| space.nested.get_mut("session")) {
                    session.description = match session.description {
                        None => Some(format!("Sessions {step}")),
                        Some(_) => None,
                    };
                }
            }
            if change == "burst" {
                for index in 0..50 {
                    root.tools.insert(
                        format!("burst_{step}_{index}"),
                        State { version: 0, pinned: false, description: format!("Burst {}.", "tool ".repeat(60)) },
                    );
                }
            }
            if change == "clear" && random.next() < 0.3 {
                root.tools.clear();
                root.nested.clear();
            }
            if change == "header" {
                header = catalog::header().replacen("# Code Mode\n\n", &format!("# Code Mode\n\nDeploy {step}.\n\n"), 1);
            }
            // A client that detaches and attaches again between two steps.
            let detached = if change == "detach" { root.nested.shift_remove(top) } else { None };

            let snapshot = |root: &Space| {
                (
                    build_at(root, &header),
                    signatures(root, ""),
                    markers(root, ""),
                    root.tools.values().filter(|item| !item.pinned).count(),
                )
            };
            let mut snapshots = vec![snapshot(&root)];
            if let Some(detached) = detached {
                root.nested.insert(top.into(), detached);
                snapshots.push(snapshot(&root));
            }
            for (current, expected, marked, unpinned) in snapshots {
                let context = format!("seed {seed}, step {step}, {change} {top}.{name}");
                let text = update(&previous, &current);
                if let Some(trace) = &trace {
                    let ours = text.as_ref().map(|text| text.replacen(&header, "<header>", 1));
                    assert_eq!(ours.as_deref(), trace[traced].as_deref(), "{context}");
                    traced += 1;
                }
                let same = previous.blocks == current.blocks && (previous.header == current.header || current.blocks.is_empty());
                // Nothing is said exactly when nothing visible changed.
                assert_eq!(text.is_none(), same, "{context}");
                steps += 1;
                if text.is_some() && !previous.blocks.is_empty() && !current.blocks.is_empty() && previous.header == current.header
                {
                    updates += 1;
                    if text.as_ref().unwrap().contains("This catalog replaces the previous one:") {
                        replacements += 1;
                    }
                }
                reader.read(&mut belief, text.as_deref().unwrap_or(""));
                let mut fresh = Belief::new();
                let rendered = render(&current);
                reader.read(&mut fresh, &rendered);
                assert_eq!(belief, fresh, "{context}");
                let blocks: Belief = current.blocks.iter().map(|block| (block.key(), block.text().to_string())).collect();
                assert_eq!(fresh, blocks, "{context}");
                let shown: Vec<&str> =
                    rendered.split('\n').filter(|line| others.is_match(line) && !line.contains('(')).collect();
                let more = rendered.contains("More tools aren't listed here");
                assert_eq!(more, shown.len() < unpinned, "{context}");
                assert!(shown.concat().encode_utf16().count() as f64 / 4.0 <= 2_000.0, "{context}");
                over_budget += usize::from(more);
                for (name, hidden) in &marked {
                    // `^ {0,2}- <name>( |$)`.
                    let listed = |item: &str| {
                        let bare = item.strip_prefix("  ").or_else(|| item.strip_prefix(' ')).unwrap_or(item);
                        [item, bare].iter().any(|line| {
                            line.strip_prefix("- ")
                                .and_then(|rest| rest.strip_prefix(name.as_str()))
                                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                        })
                    };
                    let line = rendered.split('\n').find(|item| listed(item));
                    assert_eq!(line.is_some_and(|line| more_suffix.is_match(line)), *hidden, "{context}: {name}");
                }
                for (signature, listed) in &expected {
                    assert_eq!(rendered.contains(signature.as_str()), *listed, "{context}: {signature}");
                }
                previous = current;
            }
        }
        if let Some(trace) = &trace {
            assert_eq!(traced, trace.len(), "seed {seed}");
        }
    }
    // Most updates must be deltas; a replacement restates everything and would hide a missing delta.
    assert!((replacements as f64) / (updates as f64) < 0.1, "{replacements} of {updates}");
    // Bursts take the list past its budget in a good share of steps.
    assert!(over_budget > steps / 10, "{over_budget} of {steps}");
}
