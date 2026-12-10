//! Catalog summarization and instruction texts against goldens produced by upstream core 2.4.6
//! (`packages/core/src/codemode/{catalog,instructions}.ts`), regenerated with
//! `bun tests/recorder/gen-catalog-golden.ts <opencode-2.4.6> tests/fixtures/catalog-golden.json <out>`.

use oc_codemode::catalog::{lookup, render, summarize, update, CatalogEntry, Summary};
use serde_json::Value as Json;

fn golden() -> Json {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog-golden.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn summaries_and_renders_match_upstream() {
    let g = golden();
    let mut checked = 0;
    for (name, case) in g["summaries"].as_object().unwrap() {
        let inventory: Vec<CatalogEntry> = serde_json::from_value(case["inventory"].clone()).unwrap();
        let budget = case["budget"].as_u64().map(|b| b as usize);
        let summary = summarize(&inventory, budget);
        // The stored summary is hashed: its JSON, key order included, must be upstream's.
        assert_eq!(serde_json::to_value(&summary).unwrap(), case["summary"], "summary {name}");
        assert_eq!(render(&summary), case["render"].as_str().unwrap(), "render {name}");
        checked += 1;
    }
    assert!(checked >= 35);
}

/// `update(previous, current, lookup)` (#62176): deltas when tools or namespaces come, go or change, the whole catalog
/// when that is shorter, and nothing when no listing the model saw changed.
#[test]
fn updates_match_upstream() {
    let g = golden();
    let inventory = |key: &Json| -> Vec<CatalogEntry> { serde_json::from_value(g["inventories"][key.as_str().unwrap()].clone()).unwrap() };
    let mut deltas = 0;
    for case in g["updates"].as_array().unwrap() {
        let budget = case["budget"].as_u64().map(|b| b as usize);
        let (previous, current) = (inventory(&case["previous"]), inventory(&case["current"]));
        let text = update(&summarize(&previous, budget), &summarize(&current, budget), &lookup(&current));
        assert_eq!(text.as_deref(), case["text"].as_str(), "update {} -> {} ({budget:?})", case["previous"], case["current"]);
        deltas += usize::from(text.is_some_and(|t| !t.contains("This catalog supersedes")));
    }
    assert!(deltas > 50, "{deltas}");
}

/// A summary stored by 2.2.5 (`count`/`shown`, no namespace `tools`) does not decode, so the session is sent the whole
/// catalog again; unknown keys alone do not fail it.
#[test]
fn old_summaries_do_not_decode() {
    let old = serde_json::json!({"total": 1, "shown": 1, "namespaces": [{"name": "a", "count": 1, "entries": []}]});
    assert!(serde_json::from_value::<Summary>(old).is_err());
    let extra = serde_json::json!({"total": 1, "shown": 1, "namespaces": [{"name": "a", "tools": ["a.b"], "entries": [], "count": 1}]});
    assert!(serde_json::from_value::<Summary>(extra).is_ok());
}

// catalog.test.ts "counts new tools past the update budget" (2.4.3, #66242): an update lists the new tools that fit its
// budget of 1,000, in catalog order, and counts the rest.
#[test]
fn counts_new_tools_past_the_update_budget() {
    use oc_codemode::catalog::{cost, CatalogTool};
    let entry = |path: String, description: String| {
        CatalogEntry::Tool(CatalogTool {
            signature: format!("tools.{path}({{\n  q: string,\n}}): Promise<string>"),
            name: path,
            description,
            pinned: Some(false),
        })
    };
    let bulk: Vec<CatalogEntry> = (0..300).map(|i| entry(format!("bulk.tool{i}"), format!("Tool {i}"))).collect();
    let text = update(&summarize(&bulk[..1], Some(2_000)), &summarize(&bulk, Some(2_000)), &lookup(&bulk)).unwrap();
    let rest = regex::Regex::new(r" {2}- \d+ more; search for them\n").unwrap();
    assert!(rest.is_match(&text), "{text}");
    let listings: Vec<_> = summarize(&bulk, Some(1 << 40)).namespaces[0]
        .entries
        .iter()
        .filter(|item| item.path != "bulk.tool0")
        .cloned()
        .collect();
    let mut total = 0;
    let fits = listings
        .iter()
        .position(|item| {
            total += cost(&item.line);
            total > 1_000
        })
        .unwrap();
    let mut expected = vec!["New tools are available in addition to those previously listed:".to_string()];
    expected.extend(listings[..fits].iter().map(|item| item.line.clone()));
    expected.push(format!("  - {} more; search for them", listings.len() - fits));
    assert!(text.contains(&expected.join("\n")), "{text}");
}

// catalog.test.ts (2.4.5, #68086, #67441, #67483): the default budget is 0, a candidate that does not fit is skipped
// and selection goes on, and new namespaces are restated with the summary's selection.

fn entry(path: &str, description: &str, signature: Option<&str>, pinned: bool) -> CatalogEntry {
    use oc_codemode::catalog::CatalogTool;
    CatalogEntry::Tool(CatalogTool {
        name: path.into(),
        description: description.into(),
        signature: signature.map(str::to_string).unwrap_or_else(|| format!("tools.{path}({{\n  q: string,\n}}): Promise<string>")),
        pinned: Some(pinned),
    })
}

fn signature_of(e: &CatalogEntry) -> String {
    match e {
        CatalogEntry::Tool(t) => t.signature.clone(),
        CatalogEntry::Namespace(_) => unreachable!(),
    }
}

fn orders_lookup() -> CatalogEntry {
    entry(
        "orders.lookup",
        "Look up an order by ID",
        Some("tools.orders.lookup({\n  id: string,\n}): Promise<{\n  id: string,\n  status: string,\n}>"),
        false,
    )
}

fn header_cost(name: &str, tools: &[&str]) -> i64 {
    use oc_codemode::catalog::{cost, namespace_line, NamespaceSummary};
    cost(&namespace_line(
        &NamespaceSummary { name: name.into(), description: None, tools: tools.iter().map(|t| t.to_string()).collect(), entries: vec![] },
        None,
    ))
}

fn paths(summary: &Summary) -> Vec<Vec<String>> {
    summary.namespaces.iter().map(|n| n.entries.iter().map(|e| e.path.clone()).collect()).collect()
}

fn huge(path: &str, description: &str, repeat: usize) -> CatalogEntry {
    let name = path.split('.').nth(1).unwrap();
    let sig = format!("tools.alpha.{name}({{\n  {}: string,\n}}): Promise<string>", "long".repeat(repeat));
    entry(path, description, Some(&sig), false)
}

#[test]
fn zero_budget_lists_no_signatures() {
    let tools: Vec<CatalogEntry> =
        (0..500).map(|i| entry(&format!("bulk.tool{i:03}"), &format!("bulk.tool{i:03}"), None, false)).collect();
    let partial = summarize(&tools, Some(100));
    assert!(!partial.namespaces[0].entries.is_empty());
    let zero = summarize(&tools, Some(0));
    assert!(zero.namespaces[0].entries.is_empty());
    assert_eq!(summarize(&tools, None), zero);
}

#[test]
fn skips_an_oversized_candidate_and_keeps_selecting_later_fitting_tools() {
    use oc_codemode::catalog::cost;
    let tools = vec![
        entry("alpha.a", "First", None, false),
        entry("alpha.b", "Second", None, false),
        huge("alpha.c", "Huge", 80),
        entry("alpha.d", "Last", None, false),
    ];
    let find = lookup(&tools);
    let budget = header_cost("alpha", &["alpha.a", "alpha.b", "alpha.c", "alpha.d"])
        + cost(&find("alpha.a").unwrap().line)
        + cost(&find("alpha.b").unwrap().line)
        + cost(&find("alpha.d").unwrap().line);
    let catalog = summarize(&tools, Some(budget as usize));
    assert_eq!(paths(&catalog), vec![vec!["alpha.a", "alpha.b", "alpha.d"]]);
    assert_eq!(find("alpha.c").unwrap().line, format!("  - {} // Huge", signature_of(&tools[2])));
}

#[test]
fn does_not_let_a_huge_first_candidate_hide_later_small_tools() {
    use oc_codemode::catalog::cost;
    let tools = vec![huge("alpha.a", "Huge", 80), entry("alpha.b", "Second", None, false), entry("alpha.c", "Third", None, false)];
    let find = lookup(&tools);
    let budget = header_cost("alpha", &["alpha.a", "alpha.b", "alpha.c"])
        + cost(&find("alpha.b").unwrap().line)
        + cost(&find("alpha.c").unwrap().line);
    assert_eq!(paths(&summarize(&tools, Some(budget as usize))), vec![vec!["alpha.b", "alpha.c"]]);
}

#[test]
fn skips_a_tool_larger_than_the_whole_budget() {
    use oc_codemode::catalog::{cost, namespace_line, NamespaceSummary};
    let big = huge("alpha.a", "Huge", 200);
    let small = entry("alpha.b", "Small", None, false);
    let find = lookup(&[big.clone(), small.clone()]);
    assert!(cost(&find("alpha.a").unwrap().line) > 50);
    let only = summarize(std::slice::from_ref(&big), Some(50));
    assert_eq!(only.total, 1);
    assert!(only.namespaces[0].entries.is_empty());
    let mixed = summarize(&[big, small], Some(50));
    let namespace = &mixed.namespaces[0];
    assert_eq!(paths(&mixed), vec![vec!["alpha.b"]]);
    let spent = cost(&namespace_line(&NamespaceSummary { entries: vec![], ..namespace.clone() }, None))
        + namespace.entries.iter().map(|e| cost(&e.line)).sum::<i64>();
    assert!(spent <= 50);
}

#[test]
fn keeps_round_robin_selection_across_namespaces_when_one_hits_an_oversized_candidate() {
    use oc_codemode::catalog::cost;
    let tools = vec![
        entry("alpha.a", "Small", None, false),
        huge("alpha.b", "Huge", 80),
        entry("alpha.c", "Small", None, false),
        entry("beta.a", "Small", None, false),
        entry("beta.b", "Small", None, false),
        entry("beta.c", "Small", None, false),
    ];
    let find = lookup(&tools);
    let headers = header_cost("alpha", &["alpha.a", "alpha.b", "alpha.c"]) + header_cost("beta", &["beta.a", "beta.b", "beta.c"]);
    let small = cost(&find("alpha.a").unwrap().line);
    assert_eq!(paths(&summarize(&tools, Some((headers + small * 3) as usize))), vec![vec!["alpha.a"], vec!["beta.a", "beta.b"]]);
    assert_eq!(
        paths(&summarize(&tools, Some((headers + small * 4) as usize))),
        vec![vec!["alpha.a", "alpha.c"], vec!["beta.a", "beta.b"]]
    );
}

#[test]
fn lists_only_namespaces_and_pinned_tools_by_default() {
    let pinned = entry("notes.read", "Read a note", None, true);
    let text = render(&summarize(&[orders_lookup(), pinned.clone(), entry("notes.write", "Write a note", None, false)], None));
    assert!(text.contains("- notes (2 tools, 1 shown)"));
    assert!(text.contains(&format!("  - {} // Read a note", signature_of(&pinned))));
    assert!(!text.contains("tools.notes.write("));
    assert!(text.contains("- orders (1 tool, none shown)"));
    assert!(!text.contains("tools.orders.lookup("));
    assert!(text.contains("The catalog is partial."));
    assert!(text.contains("- search(query: string | {"));
}

#[test]
fn treats_a_catalog_of_only_pinned_tools_as_complete_by_default() {
    let text = render(&summarize(&[entry("notes.read", "Read a note", None, true)], None));
    assert!(text.contains("- notes (1 tool)\n"));
    assert!(text.contains("The catalog is complete. Do not guess tool names."));
    assert!(!text.contains("search"));
}

#[test]
fn uses_the_summary_selection_for_new_namespaces_without_signatures_or_a_search_hint() {
    let stable = entry("stable.keep", "Keep", None, false);
    let mut current = vec![stable.clone()];
    current.extend((0..5).map(|i| entry(&format!("browser.tool{i}"), &format!("Tool {i}"), None, false)));
    let summary = summarize(&current, Some(0));
    assert!(summary.namespaces.iter().all(|n| n.entries.is_empty()));
    let text = update(&summarize(&[stable], Some(0)), &summary, &lookup(&current));
    assert_eq!(
        text.as_deref(),
        Some("The Code Mode tool catalog has changed.\n\nNew tools are available:\n- browser (5 tools, none shown)")
    );
}

#[test]
fn includes_pinned_entries_for_new_namespaces_beyond_the_update_budget() {
    let stable = entry("stable.keep", "Keep", None, false);
    let sig = format!("tools.notes.pinned({{\n  {}: string,\n}}): Promise<string>", "long".repeat(2_000));
    let pinned = entry("notes.pinned", "Pinned", Some(&sig), true);
    let current = vec![stable.clone(), pinned];
    let text = update(&summarize(&[stable], Some(0)), &summarize(&current, Some(0)), &lookup(&current)).unwrap();
    assert!(text.contains("- notes (1 tool)"));
    assert!(text.contains(&format!("  - {sig} // Pinned")));
    assert!(!text.contains("none shown"));
}

// catalog.test.ts "says nothing when a new namespace leaves room for fewer listings" (2.4.6): listings that drop out
// because another namespace came are left out of the update.
#[test]
fn says_nothing_when_a_new_namespace_leaves_room_for_fewer_listings() {
    let alpha: Vec<CatalogEntry> = (0..20).map(|i| entry(&format!("alpha.tool{i}"), &format!("Tool {i}"), None, false)).collect();
    let mut current = alpha.clone();
    current.push(entry("beta.one", "One", None, false));
    let text = update(&summarize(&alpha, Some(120)), &summarize(&current, Some(120)), &lookup(&current)).unwrap();
    assert!(text.starts_with("The Code Mode tool catalog has changed.\n\nNew tools are available:\n- beta (1 tool"), "{text}");
    assert!(!text.contains("alpha"), "{text}");
}

// instructions.test.ts "reports an existing tool's listing once it becomes pinned" (2.4.6, #68677): an existing tool
// shown now but not before is listed as a changed listing.
#[test]
fn reports_an_existing_tools_listing_once_it_becomes_pinned() {
    let signature = "tools.notes.echo({\n  text: string,\n}): Promise<string>";
    let echo = entry("notes.echo", "Echo text", Some(signature), false);
    let pinned = entry("notes.echo", "Echo text", Some(signature), true);
    let initial = summarize(&[echo], None);
    assert!(render(&initial).contains("- notes (1 tool, none shown)"));
    let current = vec![pinned];
    assert_eq!(
        update(&initial, &summarize(&current, None), &lookup(&current)).as_deref(),
        Some(
            "The Code Mode tool catalog has changed.\n\nChanged tool listings supersede the previously listed ones:\n  - tools.notes.echo({\n  text: string,\n}): Promise<string> // Echo text"
        )
    );
}
