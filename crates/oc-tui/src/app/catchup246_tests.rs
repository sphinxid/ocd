//! The 2.4.6 catch-up of the terminal UI: slash autocomplete listing each command once (#68880), `prompt.hints`
//! (#68395), the OpenCode Go allowance in `/usage` (#68413) and `provider.go-access` handled like a Go limit
//! (#68522). History and stash writes (#63056) are tested in `state`.

use super::tests::{app, app_with, render, session};
use super::*;
use crate::keymap::Stroke;
use serde_json::json;

fn contains(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|l| l.contains(needle))
}

fn typ(a: &mut App, text: &str) {
    for c in text.chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
}

fn rows(a: &App) -> Vec<(String, Option<String>)> {
    a.autocomplete.as_ref().expect("autocomplete open").items.iter().map(|i| (i.display.clone(), i.description.clone())).collect()
}

// ---- #68880: one row per slash command -------------------------------------------------------------------------

/// `prompt-autocomplete-mount.test.tsx` "slash autocomplete lists a command once and shows the alias the search
/// names".
#[test]
fn slash_autocomplete_lists_a_command_once_and_shows_the_alias_the_search_names() {
    let mut a = app();
    a.on_key(Stroke::key("/"));
    let all = rows(&a);
    let count = |rows: &[(String, Option<String>)], d: &str| rows.iter().filter(|(_, x)| x.as_deref() == Some(d)).count();
    assert_eq!(count(&all, "Switch session"), 1);
    assert_eq!(count(&all, "Exit the app"), 1);
    // The rows carry the command's own name, not an alias.
    assert!(all.iter().any(|(d, x)| d.trim() == "/sessions" && x.as_deref() == Some("Switch session")));
    assert!(!all.iter().any(|(d, _)| ["/resume", "/continue", "/quit", "/q"].contains(&d.trim())));
    // The pad width counts the aliases too: `/continue` is the longest name with or without them here, so every row
    // is as wide as the widest of the names and aliases plus two.
    let widest = a
        .commands()
        .into_iter()
        .filter_map(|c| c.slash.map(|s| std::iter::once(s).chain(c.aliases.iter().copied()).map(|n| n.len() + 1).max().unwrap()))
        .max()
        .unwrap();
    assert!(all.iter().all(|(d, _)| d.chars().count() >= widest + 2), "{all:?}");

    typ(&mut a, "resu");
    let found = rows(&a);
    assert_eq!(found[0].0.trim(), "/resume");
    assert_eq!(found[0].1.as_deref(), Some("Switch session"));
    assert_eq!(count(&found, "Switch session"), 1);
    assert!(!found.iter().any(|(d, _)| d.trim() == "/sessions"));
    // The alias takes the row's width.
    assert_eq!(found[0].0.chars().count(), all[0].0.chars().count());
    let lines = render(&mut a, 100, 30);
    assert!(contains(&lines, "/resume") && !contains(&lines, "/sessions"), "{}", lines.join("\n"));
    a.on_key(Stroke::key("return"));
    assert_eq!(a.dialogs.last().map(|d| d.purpose.as_str()), Some("session"));
}

/// `/qu` lists `/quit` (the alias the search names), not `/exit`; the alias match counts double.
#[test]
fn a_prefix_of_an_alias_shows_the_alias() {
    let mut a = app();
    typ(&mut a, "/qu");
    let found = rows(&a);
    assert_eq!(found[0].0.trim(), "/quit", "{found:?}");
    // The alias row is as wide as every other row.
    let mut all = app();
    all.on_key(Stroke::key("/"));
    assert_eq!(found[0].0.chars().count(), rows(&all)[0].0.chars().count(), "{found:?}");
    assert_eq!(found[0].1.as_deref(), Some("Exit the app"));
    assert!(!found.iter().any(|(d, _)| d.trim() == "/exit"));
    // Exact alias beats a longer one with the same prefix (`/q` names `q`, not `quit`).
    let mut a = app();
    typ(&mut a, "/q");
    assert_eq!(rows(&a)[0].0.trim(), "/q");
    // A search that names the command itself shows the command.
    let mut a = app();
    typ(&mut a, "/ex");
    assert_eq!(rows(&a)[0].0.trim(), "/exit");
    // Selecting an alias row runs the command.
    let mut a = app();
    typ(&mut a, "/quit");
    a.on_key(Stroke::key("return"));
    assert!(a.quit);
}

/// A command with arguments inserts its own name, whichever row the search showed (`insertSlash(slash.name)`).
#[test]
fn an_alias_row_of_a_command_with_arguments_inserts_the_command() {
    let mut a = app();
    let Some(cmd) = a.commands().into_iter().find(|c| c.args && !c.aliases.is_empty()) else { return };
    let (name, alias) = (cmd.slash.unwrap().to_string(), cmd.aliases[0].to_string());
    typ(&mut a, &format!("/{alias}"));
    let found = rows(&a);
    assert_eq!(found[0].0.trim(), format!("/{alias}"));
    a.on_key(Stroke::key("tab"));
    assert_eq!(a.editor.text, format!("/{name} "));
}

// ---- #68395: prompt.hints -----------------------------------------------------------------------------------------

/// `prompt-footer.test.tsx` "prompt footer can hide shortcut hints".
#[test]
fn prompt_footer_can_hide_shortcut_hints() {
    let config = |hints: Option<bool>| {
        let mut c = json!({ "tabs": { "mode": "off" }, "animations": false, "experimental": { "new-designs": false } });
        if let Some(h) = hints {
            c["prompt"] = json!({ "hints": h });
        }
        c
    };
    for hints in [None, Some(true)] {
        let mut a = app_with(config(hints));
        let lines = render(&mut a, 100, 30);
        assert!(contains(&lines, "shift+tab agents  ctrl+p commands"), "{}", lines.join("\n"));
    }
    let mut a = app_with(config(Some(false)));
    let lines = render(&mut a, 100, 30);
    assert!(!contains(&lines, "agents") && !contains(&lines, "commands"), "{}", lines.join("\n"));
    // The usage items stay: a session's cost shows, and the command hint beside it goes.
    let mut on = app_with(config(None));
    session(&mut on);
    let lines = render(&mut on, 160, 30);
    assert!(contains(&lines, "$0.12") && contains(&lines, "ctrl+p commands"), "{}", lines.join("\n"));
    let mut off = app_with(config(Some(false)));
    session(&mut off);
    let lines = render(&mut off, 160, 30);
    assert!(contains(&lines, "$0.12") && !contains(&lines, "ctrl+p commands"), "{}", lines.join("\n"));
}

/// Settings → Input has "Shortcut hints" right after "Image previews" (`dialog-config.tsx`).
#[test]
fn settings_lists_shortcut_hints_after_image_previews() {
    let all = super::commands::settings();
    let at = all.iter().position(|s| s.2 == "prompt.image_preview").unwrap();
    let (category, title, path, values, labels, default) = &all[at + 1];
    assert_eq!((*category, *title, *path), ("Input", "Shortcut hints", "prompt.hints"));
    assert_eq!(values, &vec![json!(false), json!(true)]);
    assert_eq!(labels, &vec!["off", "on"]);
    assert_eq!(default, &json!(true));
    assert_eq!(super::commands::setting_description("prompt.hints"), "Whether agent and command shortcuts are shown under the prompt");
    assert!(super::commands::setting_keywords("prompt.hints").contains("ctrl+p commands"));
}

// ---- #68413: the Go allowance in /usage -------------------------------------------------------------------------

const RESETS_AT: f64 = 1_793_491_200_000.0;

fn go_app(with_go: bool) -> App {
    let mut a = super::tests::app_new_designs();
    let loc = a.store.location_mut("/work/proj");
    loc.providers = Some(vec![ProviderInfo { id: "opencode-go".into(), name: "OpenCode Go".into(), integration_id: Some("opencode".into()), ..Default::default() }]);
    loc.models = Some(vec![ModelInfo {
        id: "glm-5-go".into(),
        model_id: "glm-5-go".into(),
        provider_id: "opencode-go".into(),
        name: "GLM-5".into(),
        status: "active".into(),
        enabled: true,
        cost: vec![ModelCost { input: 1.0, output: 5.0, ..Default::default() }],
        limit: ModelLimit { context: 1_000_000.0, output: 64_000.0 },
        ..Default::default()
    }]);
    let mut info = json!({
        "workspace": { "id": "wrk_1", "name": "Acme", "usageURL": "https://opencode.ai/wrk_1/activity/overview" },
        "budgets": []
    });
    if with_go {
        info["go"] = json!({
            "rolling": { "percent": 100, "limited": true, "resetsAt": RESETS_AT },
            "weekly": { "percent": 61.6, "limited": false, "resetsAt": RESETS_AT },
            "monthly": { "percent": 30, "limited": false, "resetsAt": RESETS_AT }
        });
    }
    loc.usage_limits = Some(Some(serde_json::from_value(info).unwrap()));
    a
}

/// `usage-limits.test.tsx` "/usage lists the Go allowance above the Console limits once the workspace reports one".
#[test]
fn usage_lists_the_go_allowance_above_the_console_limits() {
    let reset = crate::util::usage_limits::format_reset(RESETS_AT);
    let mut a = go_app(true);
    a.run_command("usage.show", None);
    let lines = render(&mut a, 110, 30);
    let joined = lines.join("\n");
    assert!(contains(&lines, "Workspace: Acme"), "{joined}");
    assert!(contains(&lines, "OpenCode Go"), "{joined}");
    let row = |title: &str| lines.iter().find(|l| l.contains(&format!("{title} resets {reset}"))).cloned().unwrap_or_else(|| panic!("{title}: {joined}"));
    assert!(row("5-hour").trim_end().ends_with("100% used"), "{joined}");
    assert!(row("Weekly").trim_end().ends_with("62% used"), "{joined}");
    assert!(row("Monthly").trim_end().ends_with("30% used"), "{joined}");
    assert!(!contains(&lines, "No limits apply"), "{joined}");
    // The 5-hour row comes first and is selected; enter on it opens nothing.
    let sel = a.dialogs.last_mut().and_then(|d| d.sel()).unwrap();
    assert_eq!(sel.selected_value().as_deref(), Some("go:rolling"));
    let limited = sel.options.iter().find(|o| o.value == "go:rolling").unwrap();
    assert!(limited.footer_color.is_some());
    assert!(sel.options.iter().filter(|o| o.value != "go:rolling").all(|o| o.footer_color.is_none()));
    a.on_key(Stroke::key("return"));
    assert_eq!(a.dialogs.last().map(|d| d.purpose.as_str()), Some(super::usage::PURPOSE));

    let mut a = go_app(false);
    a.run_command("usage.show", None);
    let lines = render(&mut a, 110, 30);
    let joined = lines.join("\n");
    assert!(!contains(&lines, "5-hour"), "{joined}");
    assert!(contains(&lines, "No limits apply to your models"), "{joined}");
}

/// With the Go allowance, Console rows get the "Console limits" category and the header names their reset as
/// "Console limits reset …"; without it, as before.
#[test]
fn console_rows_under_the_go_allowance() {
    let mut a = go_app(true);
    // A Console budget on the model.
    let budget = json!({
        "id": "b", "limit": 50, "spent": 44, "scope": "each", "per": "set", "coverage": "all", "models": [], "vendors": [],
        "picked": false, "shared": false, "resetsAt": RESETS_AT
    });
    let loc = a.store.location_mut("/work/proj");
    let mut info = loc.usage_limits.clone().unwrap().unwrap();
    info.budgets.push(serde_json::from_value(budget).unwrap());
    loc.providers.as_mut().unwrap()[0].id = "opencode".into();
    loc.models.as_mut().unwrap()[0].provider_id = "opencode".into();
    loc.usage_limits = Some(Some(info.clone()));
    a.run_command("usage.show", None);
    let lines = render(&mut a, 110, 30);
    let joined = lines.join("\n");
    let reset = crate::util::usage_limits::format_reset(RESETS_AT);
    let sel = a.dialogs.last_mut().and_then(|d| d.sel()).unwrap();
    let console: Vec<&crate::ui::dialog::Opt> = sel.options.iter().filter(|o| !o.value.starts_with("go:")).collect();
    assert_eq!(console.len(), 1, "{joined}");
    assert_eq!(console[0].category.as_deref(), Some("Console limits"));
    assert_eq!(sel.description.as_deref(), Some(format!("Workspace: Acme · Console limits reset {reset}").as_str()));
    // Only the selected row shows its amount, and the Go rows are selected first.
    assert!(contains(&lines, "Console limits") && !contains(&lines, "$6 left"), "{joined}");
    // Without the allowance: no category, "Resets …".
    info.go = None;
    a.store.location_mut("/work/proj").usage_limits = Some(Some(info));
    a.refresh_usage_dialog();
    let sel = a.dialogs.last_mut().and_then(|d| d.sel()).unwrap();
    assert_eq!(sel.options.len(), 1);
    assert_eq!(sel.options[0].category, None);
    assert_eq!(sel.description.as_deref(), Some(format!("Workspace: Acme · Resets {reset}").as_str()));
}

// ---- #68522: provider.go-access ----------------------------------------------------------------------------------

/// `notifications.test.ts`: a Go-access failure, like the free and Go limits, raises no toast or notification.
#[test]
fn go_access_failures_skip_the_failed_toast() {
    let mut a = app();
    let sid = session(&mut a);
    let ev = |t: &str| Event {
        kind: "session.execution.failed".into(),
        data: json!({ "sessionID": sid, "error": { "type": t, "message": "OpenCode Go has ended." } }),
        ..Default::default()
    };
    for kind in ["provider.free-limit", "provider.go-limit", "provider.go-access"] {
        a.on_event(ev(kind));
        assert!(a.toast.is_none(), "{kind}");
    }
    a.on_event(ev("unknown"));
    assert_eq!(a.toast.as_ref().and_then(|t| t.title.as_deref()), Some("Session failed"));
}

/// `routes/session/index.tsx`: Go's standing stopping a turn restores the prompt, and offers no Go upsell.
#[test]
fn go_access_restores_the_prompt_without_the_go_offer() {
    for kind in ["provider.go-access", "provider.go-limit", "provider.free-limit"] {
        let mut a = app();
        let sid = session(&mut a);
        let msgs: Vec<Message> = serde_json::from_value(json!([
            {"id":"msg_1","type":"user","text":"hello there","time":{"created":1000}},
            {"id":"msg_2","type":"assistant","agent":"build","model":{"id":"glm-5-go","providerID":"opencode-go"},
             "time":{"created":1100,"completed":1200},"finish":"error","error":{"type":kind,"message":"OpenCode Go has ended."},"content":[]}
        ]))
        .unwrap();
        a.store.messages.insert(sid.clone(), msgs);
        a.on_event(Event {
            kind: "session.step.failed".into(),
            data: json!({ "sessionID": sid, "assistantMessageID": "msg_2", "error": { "type": kind, "message": "OpenCode Go has ended." } }),
            ..Default::default()
        });
        assert_eq!(a.editor.text, "hello there", "{kind}");
        let offered = a.dialogs.last().map(|d| d.purpose.as_str()) == Some("go-upsell");
        assert_eq!(offered, kind == "provider.free-limit", "{kind}");
    }
}

// ---- #63056: history and stash entries record the server ---------------------------------------------------------

/// The app records its client URL's origin on the server files history and the stash keep, and leaves `server` out
/// of what it sends.
#[test]
fn the_app_saves_server_files_for_its_server() {
    let mut a = super::tests::app_with_opts(json!({ "tabs": { "mode": "off" }, "animations": false, "experimental": { "new-designs": false } }), |o| {
        o.url = "https://devbox.example:4096/base/".into();
    });
    // `app_with_opts` swaps in fresh history and stash; the app's own carry its server.
    assert_eq!(crate::state::prompt_server(&a.opts.url), "https://devbox.example:4096");
    a.history.server = crate::state::prompt_server(&a.opts.url);
    let file = json!({ "uri": "file:///srv/shot.png", "mention": { "start": 0, "end": 9, "text": "[Image 1]" } });
    let prompt = crate::state::PromptInfo { text: "[Image 1]".into(), files: vec![file.clone()], ..crate::state::PromptInfo::empty() };
    a.history.append(prompt);
    assert_eq!(a.history.entries[0].files[0]["server"], json!("https://devbox.example:4096"));
    let sent = crate::util::paths::prompt_files_for_server(a.history.entries[0].files.clone(), true, std::path::Path::new("/state/prompt-media"));
    assert_eq!(sent, vec![file]);
}
