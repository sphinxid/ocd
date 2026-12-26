//! `/connect` (`component/dialog-integration.tsx`): upstream's `integration-options`,
//! `connected-provider` and `dialog-integration` tests, plus render and flow checks against a mock
//! server (checked against the 2.1.4 build at 100x30 and 56x24).

use super::integration::*;
use super::tests::{app, render};
use super::*;
use crate::keymap::Stroke;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn integration(id: &str, name: &str, extra: Value) -> Value {
    let mut v = json!({ "id": id, "name": name, "methods": [], "connections": [] });
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    v
}

fn frame(a: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    term.draw(|f| a.draw(f)).unwrap();
    term.backend().buffer().clone()
}

/// Option titles of the top select dialog.
fn titles(a: &App) -> Vec<String> {
    match a.dialogs.last().map(|d| &d.body) {
        Some(crate::ui::dialog::Body::Select(s)) => s.options.iter().map(|o| o.title.clone()).collect(),
        _ => vec![],
    }
}

/// Description and body lines of the top prompt or text dialog.
fn texts(a: &App) -> String {
    match a.dialogs.last().map(|d| &d.body) {
        Some(crate::ui::dialog::Body::Prompt(p)) => p.description.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>().join("\n"),
        Some(crate::ui::dialog::Body::Text(t)) => t.lines.iter().map(|l| l.text()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn ids(list: &[Value]) -> Vec<String> {
    list.iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
}

// ---- integration-options.test.ts ----------------------------------------------------------

#[test]
fn keeps_popular_integrations_first_and_sorts_the_rest_alphabetically() {
    let list = vec![
        integration("mistral", "Mistral", json!({})),
        integration("openai", "OpenAI", json!({})),
        integration("custom-z", "Zebra", json!({})),
        integration("anthropic", "Anthropic", json!({})),
        integration("opencode", "OpenCode Zen", json!({})),
        integration(
            "opencode-go",
            "OpenCode Go",
            json!({ "connections": [{ "type": "credential", "id": "go", "label": "Go", "method": "key" }] }),
        ),
    ];
    assert_eq!(ids(&integration_options(&list)), ["opencode", "opencode-go", "openai", "anthropic", "mistral", "custom-z"]);
}

#[test]
fn hides_opencode_go_until_a_go_key_is_saved() {
    let list = vec![
        integration("opencode", "OpenCode Zen", json!({})),
        integration("opencode-go", "OpenCode Go", json!({ "connections": [{ "type": "env", "name": "OPENCODE_API_KEY" }] })),
    ];
    assert_eq!(ids(&integration_options(&list)), ["opencode"]);
}

#[test]
fn offers_key_and_oauth_methods_but_not_environment_discovery() {
    let i = integration(
        "example",
        "Example",
        json!({ "methods": [{ "type": "env", "names": ["EXAMPLE_KEY"] }, { "type": "key", "label": "API key" }, { "type": "oauth", "id": "account", "label": "Account" }] }),
    );
    let types: Vec<String> = connect_methods(&i).iter().map(|m| m["type"].as_str().unwrap().to_string()).collect();
    assert_eq!(types, ["oauth", "key"]);
}

#[test]
fn returns_removable_credential_connections_only() {
    let i = integration(
        "example",
        "Example",
        json!({ "connections": [{ "type": "env", "name": "EXAMPLE_KEY" }, { "type": "credential", "method": "key", "id": "cred_1", "label": "Work" }] }),
    );
    assert_eq!(credential_connections(&i), vec![json!({ "type": "credential", "method": "key", "id": "cred_1", "label": "Work" })]);
}

#[test]
fn counts_several_connections() {
    let i = integration(
        "example",
        "Example",
        json!({ "connections": [{ "type": "credential", "method": "key", "id": "cred_1", "label": "Work" }, { "type": "env", "name": "EXAMPLE_KEY" }] }),
    );
    assert_eq!(connection_summary(&i), "2 connections");
    let env = integration("example", "Example", json!({ "connections": [{ "type": "env", "name": "EXAMPLE_KEY" }] }));
    assert_eq!(connection_summary(&env), "$EXAMPLE_KEY");
    assert_eq!(connection_summary(&integration("x", "X", json!({}))), "");
}

// ---- connected-provider.test.ts ---------------------------------------------------------------

#[test]
fn has_connected_provider_needs_a_connection_or_a_configured_provider() {
    use crate::api::types::{ModelInfo, ProviderInfo};
    let model = |provider: &str, status: &str| ModelInfo { provider_id: provider.into(), status: status.into(), ..Default::default() };
    let provider = |id: &str| ProviderInfo { id: id.into(), ..Default::default() };
    let (opencode, ollama) = (model("opencode", "active"), model("ollama", "active"));
    let providers = [provider("opencode"), provider("ollama")];
    let cases: Vec<(&str, Vec<Value>, Vec<ProviderInfo>, Vec<ModelInfo>, bool)> = vec![
        ("nothing listed", vec![], vec![], vec![], false),
        ("only OpenCode's keyless models", vec![json!({ "connections": [] })], providers.to_vec(), vec![opencode.clone()], false),
        (
            "a stored credential",
            vec![json!({ "connections": [{ "type": "credential", "method": "key", "id": "cred_1", "label": "Work" }] })],
            vec![],
            vec![],
            true,
        ),
        ("a detected environment variable", vec![json!({ "connections": [{ "type": "env", "name": "OPENAI_API_KEY" }] })], vec![], vec![], true),
        ("a provider declared only in config", vec![], providers.to_vec(), vec![opencode.clone(), ollama.clone()], true),
        ("only deprecated models", vec![], providers.to_vec(), vec![model("ollama", "deprecated")], false),
        ("models of a provider that is not listed", vec![], vec![provider("opencode")], vec![ollama.clone()], false),
    ];
    for (name, integrations, providers, models, expected) in cases {
        assert_eq!(has_connected_provider(&integrations, &providers, &models), expected, "{name}");
    }
}

// ---- OpenTUI word wrap ---------------------------------------------------------------------------

#[test]
fn wraps_like_opentui() {
    // Breaks after `? / -` (and other punctuation), never inside `= & _`; a word that does not fit moves
    // to the next line and is broken by characters there.
    let url = "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=x";
    let lines = wrap_opentui(url, 54);
    assert_eq!(lines[0], "https://auth.openai.com/oauth/authorize?");
    assert_eq!(lines[1], "response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hr");
    assert_eq!(lines[2], "ann&redirect_uri=x");
    let a = "a".repeat(78);
    assert_eq!(wrap_opentui(&format!("{a}.bbbbbbbbbb"), 82), [format!("{a}."), "bbbbbbbbbb".to_string()]);
    assert_eq!(wrap_opentui(&format!("{a}_bbbbbbbbbb"), 82), [format!("{a}_bbb"), "bbbbbbb".to_string()]);
    assert_eq!(wrap_opentui(&format!("{a}(bbbbbbbbbb"), 82), [format!("{a}("), "bbbbbbbbbb".to_string()]);
    assert_eq!(wrap_opentui("Complete authorization in your browser. This window will close automatically.", 54), ["Complete authorization in your browser. This window", "will close automatically."]);
    assert_eq!(wrap_opentui("one\ntwo", 10), ["one", "two"]);
}

// ---- rendering --------------------------------------------------------------------------------

fn openai_with_accounts() -> Value {
    json!({
        "id": "openai", "name": "OpenAI",
        "methods": [{ "type": "key", "label": "API key" }],
        "connections": [
            { "type": "credential", "method": "key", "id": "cred_personal", "label": "Personal" },
            { "type": "credential", "method": "key", "id": "cred_work", "label": "Work" },
            { "type": "env", "name": "OPENAI_API_KEY" },
        ],
    })
}

fn catalog() -> Vec<Value> {
    vec![
        json!({ "id": "anthropic", "name": "Anthropic", "methods": [{ "type": "key" }, { "type": "env", "names": ["ANTHROPIC_API_KEY"] }], "connections": [] }),
        json!({ "id": "302ai", "name": "302.AI", "methods": [{ "type": "key" }], "connections": [] }),
        json!({ "id": "envonly", "name": "Env Only", "methods": [{ "type": "env", "names": ["ENV_ONLY_KEY"] }], "connections": [] }),
        json!({ "id": "opencode", "name": "OpenCode Console", "methods": [{ "type": "key", "label": "API key (service account)" }, { "type": "oauth", "id": "device", "label": "OpenCode Console account" }], "connections": [] }),
        json!({ "id": "xai", "name": "xAI", "methods": [{ "type": "key" }], "connections": [{ "type": "env", "name": "XAI_API_KEY" }] }),
        json!({ "id": "google", "name": "Google", "methods": [{ "type": "key" }], "connections": [{ "type": "credential", "method": "key", "id": "cred_g", "label": "Google", "status": { "message": "expired" } }] }),
    ]
}

fn col(line: &str, needle: &str) -> usize {
    let byte = line.find(needle).unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
    crate::util::locale::width(&line[..byte])
}

/// The cells of a row under a medium dialog (x = 20..80 at 100 columns), trimmed.
fn inner(line: &str) -> String {
    line.chars().skip(20).take(60).collect::<String>().trim().to_string()
}

fn row<'a>(lines: &'a [String], needle: &str) -> &'a str {
    lines.iter().find(|l| l.contains(needle)).map(|s| s.as_str()).unwrap_or_else(|| panic!("no row with {needle:?}:\n{}", lines.join("\n")))
}

/// `identity_status` (2.6.4, #71027): the integration's own status stands in for a sign-in nobody has made yet.
#[test]
fn asks_for_a_sign_in_an_integration_reports_it_needs_before_it_has_any_connection() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(vec![
        json!({ "id": "openai", "name": "OpenAI", "methods": [{ "type": "key", "label": "API key" }], "connections": [] }),
        json!({ "id": "anthropic", "name": "Anthropic", "methods": [{ "type": "key", "label": "API key" }], "connections": [] }),
        json!({
            "id": "litellm",
            "name": "LiteLLM",
            "methods": [{ "type": "oauth", "id": "identity:acme", "label": "Sign in with Acme SSO" }],
            "connections": [],
            "experimental": { "status": { "status": "needs_auth", "message": "Sign in with Acme SSO" } },
        }),
    ]);
    a.run_command("provider.connect", None);
    for c in "litellm".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    let lines = render(&mut a, 100, 30);
    let joined = lines.join("\n");
    assert!(!joined.contains("OpenAI"), "{joined}");
    assert!(row(&lines, "LiteLLM").contains("Sign in required →"), "{joined}");
    assert!(!joined.contains('✓'), "{joined}");
}

#[test]
fn the_list_groups_popular_and_services_with_connection_markers() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(catalog());
    a.run_command("provider.connect", None);
    let lines = render(&mut a, 100, 30);
    let joined = lines.join("\n");
    // Upstream 2.1.4 at 100x30: title at the list inset, search, then the groups.
    assert_eq!(row(&lines, "Connect an integration"), "                        Connect an integration                           esc");
    let y = lines.iter().position(|l| l.contains("Popular")).unwrap();
    let trimmed: Vec<String> = lines[y..y + 7].iter().map(|l| inner(l)).collect();
    assert_eq!(trimmed[..3], ["Popular", "OpenCode Console", "Anthropic"], "{joined}");
    assert!(trimmed[3].starts_with("Google") && trimmed[3].ends_with("Sign in required →"), "{joined}");
    assert_eq!(trimmed[4..6], ["", "Services"], "{joined}");
    assert_eq!(col(&lines[y], "Popular"), 24);
    // A sign-in problem drops the check mark; an environment variable keeps it, with its name.
    assert!(!row(&lines, "Google").contains('✓'), "{joined}");
    let x = row(&lines, "xAI");
    assert_eq!(col(x, "✓ xAI"), 22, "{x:?}");
    assert_eq!(col(x, "$XAI_API_KEY") + "$XAI_API_KEY".len(), 76, "{x:?}");
    // Environment-only integrations without a saved credential are not listed.
    assert!(!joined.contains("Env Only"), "{joined}");
    let t = a.theme().dialog().clone();
    let buf = frame(&mut a, 100, 30);
    let gy = lines.iter().position(|l| l.contains("Sign in required")).unwrap() as u16;
    let gx = col(&lines[gy as usize], "Sign in") as u16;
    assert_eq!(buf[(gx, gy)].fg, t.text.feedback.warning.base.tui());
    let xy = lines.iter().position(|l| l.contains("xAI")).unwrap() as u16;
    assert_eq!(buf[(22, xy)].fg, t.text.feedback.success.base.tui());

    // Search keeps the categories; no match shows upstream's message.
    for c in "zzzq".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    let lines = render(&mut a, 100, 30);
    assert!(lines.iter().any(|l| l.trim() == "No integrations found"), "{}", lines.join("\n"));
    a.dialogs.clear();
    a.store.location_mut("/work/proj").integrations = Some(vec![]);
    a.run_command("provider.connect", None);
    let lines = render(&mut a, 100, 30);
    assert!(lines.iter().any(|l| l.trim() == "No integrations available"), "{}", lines.join("\n"));
}

#[test]
fn keyboard_moves_center_the_selection() {
    let mut a = app();
    let mut list = vec![integration("anthropic", "Anthropic", json!({ "methods": [{ "type": "key" }] }))];
    for i in 0..30 {
        list.push(integration(&format!("svc{i:02}"), &format!("Service {i:02}"), json!({ "methods": [{ "type": "key" }] })));
    }
    a.store.location_mut("/work/proj").integrations = Some(list);
    a.run_command("provider.connect", None);
    for _ in 0..9 {
        a.on_key(Stroke::key("down"));
    }
    let lines = render(&mut a, 100, 30);
    // Nine rows (`floor(30 / 2) - 6`) from row 13; the selected row (Service 08) sits in the middle one.
    assert_eq!(inner(&lines[13 + 4]), "Service 08", "{}", lines.join("\n"));
    assert_eq!(inner(&lines[13]), "Service 04", "{}", lines.join("\n"));
}

#[test]
fn accounts_render_with_the_add_row_first_and_the_active_credential_marked() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(vec![openai_with_accounts()]);
    a.open_integrations(false, Some("openai".into()), true);
    let lines = render(&mut a, 100, 30);
    let frame = lines.join("\n");
    assert!(frame.find("Add account").unwrap() < frame.find("Connected accounts").unwrap(), "{frame}");
    assert!(frame.find("Connected accounts").unwrap() < frame.find("Personal").unwrap());
    assert!(frame.find("Personal").unwrap() < frame.find("Work").unwrap());
    assert!(row(&lines, "Personal").contains('●'));
    assert!(!row(&lines, "Work").contains('●'));
    assert!(!frame.contains("OPENAI_API_KEY"));
    // The add row hides the account actions; they show on an account.
    assert!(!frame.contains("rename") && !frame.contains("delete"), "{frame}");
    a.on_key(Stroke::ctrl("r"));
    a.on_key(Stroke::ctrl("d"));
    assert!(render(&mut a, 100, 30).join("\n").contains("Connected accounts"));
    a.on_key(Stroke::key("down"));
    let lines = render(&mut a, 100, 30);
    let r = row(&lines, "rename");
    assert_eq!(col(r, "rename ctrl+r  delete ctrl+d"), 24, "{r:?}");
    a.on_key(Stroke::key("up"));
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(!frame.contains("rename") && !frame.contains("delete"), "{frame}");
}

#[test]
fn delete_asks_for_a_second_press_and_moving_cancels_it() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(vec![openai_with_accounts()]);
    a.open_integrations(false, Some("openai".into()), true);
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::ctrl("d"));
    let lines = render(&mut a, 100, 30);
    let r = row(&lines, "again to confirm");
    assert_eq!(inner(r), "Press ctrl+d again to confirm");
    let t = a.theme().dialog().clone();
    let buf = frame(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("again to confirm")).unwrap() as u16;
    assert_eq!(buf[(30, y)].bg, t.background.action.destructive.focused.tui());
    assert_eq!(buf[(30, y)].fg, t.text.action.destructive.focused.tui());
    a.on_key(Stroke::key("up"));
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(!frame.contains("again to confirm") && frame.contains("Work"), "{frame}");
}

#[test]
fn methods_list_api_keys_last_and_a_single_method_opens_directly() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(catalog());
    a.run_command("provider.connect", None);
    for c in "console".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(row(&lines, "Connect OpenCode Console")), format!("Connect OpenCode Console{}esc", " ".repeat(25)));
    let y = lines.iter().position(|l| l.contains("OpenCode Console account")).unwrap();
    assert_eq!(inner(&lines[y + 1]), "API key (service account)");
    a.on_key(Stroke::key("escape"));
    a.run_command("provider.connect", None);
    for c in "anthropic".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    // `Connect Anthropic`, then the input right under the blank row (no description box).
    let y = lines.iter().position(|l| l.contains("Connect Anthropic")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "API key", "{}", lines.join("\n"));
    assert_eq!(inner(&lines[y + 4]), "submit enter");
}

#[test]
fn text_fields_without_a_description_have_no_empty_row_and_validate() {
    let mut a = app();
    let azure = json!({ "id": "azure", "name": "Azure", "methods": [{ "type": "key", "label": "API key", "form": [{ "key": "resourceName", "placeholder": "e.g. my-models", "required": true, "title": "Enter Azure Resource Name", "type": "string" }] }], "connections": [] });
    a.store.location_mut("/work/proj").integrations = Some(vec![azure]);
    a.open_integrations(false, Some("azure".into()), true);
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Enter Azure Resource Name")).unwrap();
    // 2.4.1 (#64944): without a description or an error there is no description box, so no extra row.
    assert!(inner(&lines[y + 1]).is_empty(), "{}", lines.join("\n"));
    assert_eq!(inner(&lines[y + 2]), "e.g. my-models");
    assert_eq!(inner(&lines[y + 4]), "submit enter");
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 2]), "Answer required");
    assert_eq!(inner(&lines[y + 4]), "e.g. my-models");
    for c in "my-models".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    // Then the API key prompt, titled by the method's label.
    assert!(row(&lines, "API key").contains("esc"), "{}", lines.join("\n"));
}

#[test]
fn hidden_fields_take_their_defaults_and_when_conditions_need_an_answer() {
    let mut a = app();
    let copilot = json!({ "id": "github-copilot", "name": "GitHub Copilot", "methods": [{ "type": "oauth", "id": "device", "label": "Login with GitHub Copilot", "form": [
        { "key": "deploymentType", "options": [{ "description": "Public", "label": "GitHub.com", "value": "github.com" }, { "description": "Data residency or self-hosted", "label": "GitHub Enterprise", "value": "enterprise" }], "required": true, "title": "Select GitHub deployment type", "type": "string" },
        { "key": "enterpriseUrl", "placeholder": "company.ghe.com or https://company.ghe.com", "required": true, "title": "Enter your GitHub Enterprise URL or domain", "type": "string", "when": [{ "key": "deploymentType", "op": "eq", "value": "enterprise" }] },
        { "key": "server", "type": "string", "hidden": true, "default": "https://example.com" },
    ] }], "connections": [] });
    a.store.location_mut("/work/proj").integrations = Some(vec![copilot]);
    a.open_integrations(false, Some("github-copilot".into()), true);
    let lines = render(&mut a, 100, 30);
    assert_eq!(row(&lines, "GitHub.com").trim(), "GitHub.com Public");
    assert_eq!(row(&lines, "GitHub Enterprise").trim(), "GitHub Enterprise Data residency or self-hosted");
    // github.com skips the enterprise URL; the hidden field adds its default.
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    assert!(lines.iter().any(|l| l.trim() == "Starting authorization…"), "{}", lines.join("\n"));
}

#[test]
fn choice_fields_number_their_rows() {
    let mut a = app();
    let bedrock = json!({ "id": "amazon-bedrock", "name": "Amazon Bedrock", "methods": [{ "type": "external", "id": "aws-profile", "label": "AWS profile (SSO or named profile)", "form": [
        { "custom": true, "description": "No profiles found in your AWS configuration.", "key": "profile", "minLength": 1, "options": [], "pattern": "\\S", "placeholder": "Profile name", "required": true, "title": "AWS profile", "type": "string" }
    ] }], "connections": [] });
    a.store.location_mut("/work/proj").integrations = Some(vec![bedrock]);
    a.open_integrations(false, Some("amazon-bedrock".into()), true);
    let lines = render(&mut a, 100, 30);
    // Upstream 2.1.4 at 100x30.
    let y = lines.iter().position(|l| l.contains("AWS profile")).unwrap();
    assert_eq!(lines[y].trim_end(), "                       AWS profile                                        esc");
    assert_eq!(inner(&lines[y + 2]), "No profiles found in your AWS configuration.");
    assert_eq!(inner(&lines[y + 4]), "1. Type your own answer");
    assert_eq!(inner(&lines[y + 6]), "select ↑/↓  confirm enter  cancel esc");
    a.on_key(Stroke::key("return"));
    a.on_key(Stroke::key("return"));
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 4]), "1. Profile name");
    assert_eq!(inner(&lines[y + 6]), "Answer required");
    assert_eq!(inner(&lines[y + 8]), "submit enter  back esc");
    for c in "dev".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 4]), "1. dev");
    a.on_key(Stroke::key("escape"));
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 4]), "1. dev");
    assert_eq!(inner(&lines[y + 6]), "select ↑/↓  confirm enter  cancel esc");
    a.on_key(Stroke::key("escape"));
    assert!(a.dialogs.is_empty());
}

#[test]
fn the_sidebar_offers_the_getting_started_card_until_something_connects() {
    let mut a = app();
    super::tests::session(&mut a);
    a.store.location_mut("/work/proj").integrations = Some(catalog().into_iter().take(1).collect());
    // 2.4.1: it waits for the providers and models too.
    a.store.location_mut("/work/proj").providers = None;
    assert!(!render(&mut a, 170, 40).join("\n").contains("Getting started"));
    a.store.location_mut("/work/proj").providers = Some(vec![]);
    a.store.location_mut("/work/proj").models = Some(vec![]);
    let lines = render(&mut a, 170, 40);
    let joined = lines.join("\n");
    // Upstream 2.1.4: the card ends two rows above the location, with its notes wrapped in the sidebar.
    let y = lines.iter().position(|l| l.contains("Getting started")).unwrap_or_else(|| panic!("{joined}"));
    let trimmed: Vec<String> = lines[y..y + 10].iter().map(|l| l.split("  ").filter(|p| !p.trim().is_empty()).last().unwrap_or("").trim().to_string()).collect();
    assert!(lines[y].trim_end().ends_with("⬖ Getting started                ✕"), "{joined}");
    assert_eq!(trimmed[2..4], ["OpenCode includes free models so", "you can start immediately."], "{joined}");
    assert_eq!(trimmed[5..8], ["Connect from 75+ providers to", "use other models, including", "Claude, GPT, Gemini etc"], "{joined}");
    assert!(lines[y + 9].trim_end().ends_with("Connect provider        /connect"), "{joined}");
    // Under 22 rows, with a provider declared only in config (2.4.1), or once dismissed, it is gone.
    assert!(!render(&mut a, 170, 21).join("\n").contains("Getting started"));
    use crate::api::types::{ModelInfo, ProviderInfo};
    a.store.location_mut("/work/proj").providers = Some(vec![ProviderInfo { id: "ollama".into(), ..Default::default() }]);
    a.store.location_mut("/work/proj").models =
        Some(vec![ModelInfo { id: "llama".into(), provider_id: "ollama".into(), status: "active".into(), ..Default::default() }]);
    assert!(!render(&mut a, 170, 40).join("\n").contains("Getting started"));
    a.store.location_mut("/work/proj").providers = Some(vec![]);
    a.onboarding_click("dismiss");
    assert!(!render(&mut a, 170, 40).join("\n").contains("Getting started"));
    let _ = std::fs::remove_dir_all(&a.keyed.dir);
}

#[test]
fn a_prompt_without_a_model_opens_the_integrations() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(catalog().into_iter().take(1).collect());
    a.store.location_mut("/work/proj").models = Some(vec![]);
    a.default_model = None;
    a.editor.insert("hello");
    a.submit("steer");
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Connect an integration to send prompts"));
    assert_eq!(a.dialogs.last().and_then(|d| match &d.body {
        crate::ui::dialog::Body::Select(s) => Some(s.title.clone()),
        _ => None,
    }), Some("Connect an integration".to_string()));
}

#[test]
fn an_mcp_server_that_needs_a_sign_in_enters_its_integration() {
    let mut a = app();
    let loc = a.store.location_mut("/work/proj");
    loc.mcp = Some(vec![
        McpServer { name: "linear".into(), status: McpStatus { status: "needs_auth".into(), error: Some("Sign in".into()) }, integration_id: Some("mcp-linear".into()) },
        McpServer { name: "local".into(), status: McpStatus { status: "needs_auth".into(), error: None }, integration_id: None },
    ]);
    loc.integrations = Some(vec![json!({ "id": "mcp-linear", "name": "Linear", "metadata": { "source": "mcp" }, "methods": [{ "type": "oauth", "id": "oauth", "label": "Sign in to Linear" }], "connections": [] })]);
    a.run_command("mcp.list", None);
    a.on_key(Stroke::key("return"));
    // One method: straight to its sign-in, without the integration list.
    assert_eq!(a.integration_top_step(), Some("waiting"));
    let lines = render(&mut a, 100, 30);
    assert!(lines.iter().any(|l| inner(l) == format!("Sign in to Linear{}esc", " ".repeat(54 - 17 - 3))), "{}", lines.join("\n"));
    // A server without an integration keeps the old behavior.
    a.dialogs.clear();
    assert!(!a.mcp_sign_in("local"));
}

// ---- dialog-integration.test.tsx (2.2.5) ------------------------------------------------------

fn menu_catalog() -> Vec<Value> {
    vec![
        json!({ "id": "openai", "name": "OpenAI", "methods": [{ "type": "key", "label": "API key" }], "connections": [] }),
        json!({ "id": "linear", "name": "Linear", "methods": [{ "type": "oauth", "id": "mcp", "label": "Sign in" }], "connections": [], "metadata": { "source": "mcp" } }),
    ]
}

#[test]
fn leaves_mcp_integrations_out_of_the_connect_menu() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(menu_catalog());
    a.open_integrations(false, None, false);
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("OpenAI"), "{frame}");
    assert!(!frame.contains("Linear"), "{frame}");
    assert!(!frame.contains("MCP"), "{frame}");
    assert_eq!(ids(&listed_integrations(&menu_catalog(), None)), ["openai"]);
}

#[test]
fn still_offers_an_mcp_integration_when_the_mcp_dialog_asks_for_it() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(menu_catalog());
    a.open_integrations(false, Some("linear".into()), false);
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("Linear"), "{frame}");
    assert!(!frame.contains("OpenAI"), "{frame}");
}

// ---- flows against a mock server --------------------------------------------------------------

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    query: String,
    body: Value,
}

#[derive(Default)]
struct MockState {
    accounts: Vec<Value>,
    form: Option<Value>,
    log: Vec<Req>,
    /// Statuses handed out by the OAuth status route, in order (the last repeats).
    oauth: Vec<Value>,
    oauth_mode: String,
    /// The OAuth attempt accepts a pasted redirect URL (`paste: true`, 2.2.7).
    paste: bool,
    command: Vec<Value>,
    reads: std::collections::HashMap<String, usize>,
    /// Further integrations, and the location's models.
    extra: Vec<Value>,
    models: Vec<Value>,
    /// Status checks answered with `IntegrationNotFoundError` before the statuses (2.6.4).
    missing: usize,
    /// The attempt's `notice` and when it expires (2.6.4).
    notice: Option<String>,
    expires: Option<i64>,
    /// A status check fails with a server error.
    broken: bool,
    /// Accounts the next integration read adds to an integration.
    added: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<MockState>>;

fn openai(state: &MockState) -> Value {
    let mut connections = state.accounts.clone();
    connections.push(json!({ "type": "env", "name": "OPENAI_API_KEY" }));
    let mut key = json!({ "type": "key", "label": "API key" });
    if let Some(f) = &state.form {
        key["form"] = f.clone();
    }
    json!([
        { "id": "openai", "name": "OpenAI", "methods": [key], "connections": connections },
        { "id": "device", "name": "Device", "methods": [{ "type": "oauth", "id": "device", "label": "Device login" }], "connections": [] },
        { "id": "paste", "name": "Paste", "methods": [{ "type": "oauth", "id": "paste", "label": "Paste a code" }], "connections": [] },
        { "id": "cmd", "name": "Cmd", "methods": [{ "type": "command", "id": "login", "label": "Log in", "command": ["true"] }], "connections": [] },
    ])
}

fn route(state: &Shared, method: &str, path: &str, query: &str, body: Value) -> (u16, Value) {
    let mut s = state.lock().unwrap();
    let envelope = |data: Value| json!({ "location": { "directory": "/work/proj" }, "data": data });
    s.log.push(Req { method: method.into(), path: path.into(), query: query.into(), body: body.clone() });
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["api", "integration"]) => {
            *s.reads.entry("integration".into()).or_default() += 1;
            let mut list = openai(&s);
            list.as_array_mut().unwrap().extend(s.extra.clone());
            for (id, account) in &s.added {
                for i in list.as_array_mut().unwrap().iter_mut().filter(|i| i["id"] == id.as_str()) {
                    i["connections"].as_array_mut().unwrap().push(account.clone());
                }
            }
            (200, envelope(list))
        }
        ("GET", ["api", "model"]) => {
            *s.reads.entry("model".into()).or_default() += 1;
            (200, envelope(Value::Array(s.models.clone())))
        }
        ("GET", ["api", "provider"]) => {
            *s.reads.entry(parts[1].to_string()).or_default() += 1;
            (200, envelope(json!([])))
        }
        ("POST", ["api", "integration", _, "connect", "key"]) => (204, Value::Null),
        ("POST", ["api", "integration", id, "connect", "oauth"]) => {
            let mut attempt = json!({ "attemptID": "att_1", "url": format!("https://example.test/{id}"), "instructions": "Enter code: ABCD-12345", "mode": s.oauth_mode, "time": { "created": 1, "expires": 2 } });
            if s.paste {
                attempt["paste"] = json!(true);
            }
            if let Some(n) = &s.notice {
                attempt["notice"] = json!(n);
            }
            if let Some(e) = s.expires {
                attempt["time"]["expires"] = json!(e);
            }
            (200, envelope(attempt))
        }
        ("GET", ["api", "integration", _, "connect", "oauth", _]) if s.missing > 0 => {
            s.missing -= 1;
            (404, json!({ "_tag": "IntegrationNotFoundError", "integrationID": "device", "message": "Integration not found: device" }))
        }
        ("GET", ["api", "integration", _, "connect", "oauth", _]) if s.broken => (500, json!({ "_tag": "InternalError", "message": "Status check failed" })),
        ("GET", ["api", "integration", _, "connect", "oauth", _]) => {
            let next = if s.oauth.len() > 1 { s.oauth.remove(0) } else { s.oauth.first().cloned().unwrap_or(json!({ "status": "pending" })) };
            (200, envelope(next))
        }
        ("DELETE", ["api", "integration", _, "connect", ..]) => (204, Value::Null),
        ("POST", ["api", "integration", _, "connect", "oauth", _, "complete"]) => {
            if body["code"] == "bad" {
                (400, json!({ "_tag": "InvalidRequestError", "message": "Authentication failed" }))
            } else {
                (204, Value::Null)
            }
        }
        ("POST", ["api", "integration", _, "connect", "command"]) => (200, envelope(json!({ "attemptID": "cmd_1", "time": { "created": 1, "expires": 2 } }))),
        ("GET", ["api", "integration", _, "connect", "command", _]) => {
            let next = if s.command.len() > 1 { s.command.remove(0) } else { s.command.first().cloned().unwrap_or(json!({ "status": "pending" })) };
            (200, envelope(next))
        }
        ("POST", ["api", "credential", id, "activate"]) => {
            let id = id.to_string();
            if let Some(i) = s.accounts.iter().position(|a| a["id"] == id.as_str()) {
                let a = s.accounts.remove(i);
                s.accounts.insert(0, a);
            }
            (204, Value::Null)
        }
        ("PATCH", ["api", "credential", id]) => {
            let id = id.to_string();
            for a in s.accounts.iter_mut().filter(|a| a["id"] == id.as_str()) {
                a["label"] = body["label"].clone();
            }
            (204, Value::Null)
        }
        ("DELETE", ["api", "credential", id]) => {
            let id = id.to_string();
            s.accounts.retain(|a| a["id"] != id.as_str());
            (204, Value::Null)
        }
        _ => (404, json!({ "_tag": "NotFound", "message": format!("no route {method} {path}") })),
    }
}

async fn serve(state: Shared) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0u8; 8192];
                let (head, body) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        while buf.len() < end + 4 + len {
                            let n = sock.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break (head, buf[end + 4..].to_vec());
                    }
                };
                let line = head.lines().next().unwrap_or("").to_string();
                let mut it = line.split(' ');
                let method = it.next().unwrap_or("").to_string();
                let target = it.next().unwrap_or("").to_string();
                let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target, String::new()));
                let path = path.replace("%2F", "/");
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, out) = route(&state, &method, &path, &query, body);
                let text = if out.is_null() { String::new() } else { out.to_string() };
                let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    url
}

/// Apply queued results until `done` holds (or the timeout passes).
async fn drive_until(a: &mut App, rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>, ms: u64, done: impl Fn(&App) -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
    while !done(a) {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(AppMsg::Apply(f))) => f(a),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
}

async fn flow_app(state: &Shared) -> (App, tokio::sync::mpsc::UnboundedReceiver<AppMsg>) {
    let url = serve(state.clone()).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut a = app();
    a.tx = tx;
    a.client = crate::api::Client::new(&url, None, "/work/proj");
    let list = a.client.integrations(Some("/work/proj")).await.unwrap();
    a.store.location_mut("/work/proj").integrations = Some(list);
    state.lock().unwrap().reads.clear();
    (a, rx)
}

fn accounts() -> Vec<Value> {
    vec![
        json!({ "type": "credential", "method": "key", "id": "cred_personal", "label": "Personal" }),
        json!({ "type": "credential", "method": "key", "id": "cred_work", "label": "Work" }),
    ]
}

fn requests(state: &Shared) -> Vec<(String, String)> {
    state.lock().unwrap().log.iter().filter(|r| !(r.method == "GET" && matches!(r.path.as_str(), "/api/integration" | "/api/model" | "/api/provider"))).map(|r| (r.method.clone(), r.path.clone())).collect()
}

fn event(kind: &str, data: Value) -> Event {
    Event { id: format!("evt_{}", crate::util::id_body(false)), created: 1, kind: kind.into(), data, location: Some(LocationRef { directory: "/work/proj".into(), workspace_id: None }), ..Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opens_the_key_prompt_from_the_add_row_and_sends_hidden_defaults() {
    let state: Shared = Arc::new(Mutex::new(MockState { accounts: accounts(), ..Default::default() }));
    state.lock().unwrap().form = Some(json!([
        { "type": "string", "key": "server", "title": "Console URL", "hidden": true, "default": "https://example.com/console" },
        { "type": "string", "key": "optional", "hidden": true },
    ]));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("openai".into()), true);
    a.on_key(Stroke::key("return"));
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("API key") && !frame.contains("Connected accounts") && !frame.contains("Console URL"), "{frame}");
    assert!(requests(&state).is_empty());
    for c in "test-key".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 3000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Connected OpenAI")).await;
    let log = state.lock().unwrap().log.clone();
    let key = log.iter().find(|r| r.path == "/api/integration/openai/connect/key").unwrap();
    assert_eq!(key.body, json!({ "key": "test-key", "answer": { "server": "https://example.com/console" } }));
    assert_eq!(key.query, "location%5Bdirectory%5D=%2Fwork%2Fproj");
    // Without `onConnected` the dialog closes; the catalogs were reloaded.
    assert!(a.dialogs.is_empty());
    let reads = state.lock().unwrap().reads.clone();
    assert_eq!((reads.get("integration"), reads.get("model"), reads.get("provider")), (Some(&1), Some(&1), Some(&1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switches_rename_and_delete_accounts() {
    let state: Shared = Arc::new(Mutex::new(MockState { accounts: accounts(), ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("openai".into()), true);

    // Selecting the active account does nothing.
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 300, |_| false).await;
    assert!(requests(&state).is_empty());

    // Enter on another account activates it; `credential.switched` moves the marker without a refetch.
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 2000, |_| requests(&state).len() == 1).await;
    assert_eq!(requests(&state), [("POST".to_string(), "/api/credential/cred_work/activate".to_string())]);
    assert_eq!(state.lock().unwrap().log.last().unwrap().query, "", "credential routes are not location scoped");
    a.on_event(event("credential.switched", json!({ "integrationID": "openai", "credentialID": "cred_work" })));
    drive_until(&mut a, &mut rx, 2000, |_| state.lock().unwrap().reads.contains_key("provider")).await;
    let lines = render(&mut a, 100, 30);
    assert!(row(&lines, "Work").contains('●') && !row(&lines, "Personal").contains('●'), "{}", lines.join("\n"));
    assert_eq!(state.lock().unwrap().reads.get("integration"), None);

    // Rename through a prefilled prompt; the account manager comes back.
    a.on_key(Stroke::ctrl("r"));
    match &a.dialogs.last().unwrap().body {
        crate::ui::dialog::Body::Prompt(p) => assert_eq!((p.title.as_str(), p.value.as_str()), ("Rename account", "Work")),
        other => panic!("{other:?}"),
    }
    for c in " Account".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 2000, |a| matches!(a.dialogs.last().map(|d| &d.body), Some(crate::ui::dialog::Body::Select(_)))).await;
    assert_eq!(state.lock().unwrap().log.iter().find(|r| r.method == "PATCH").unwrap().body, json!({ "label": "Work Account" }));
    a.on_event(event("credential.updated", json!({})));
    drive_until(&mut a, &mut rx, 2000, |a| titles(a).iter().any(|t| t == "Work Account")).await;

    // Delete needs a second press and keeps the manager while an account remains; renaming during the
    // confirmation renames the label, not the message.
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::ctrl("d"));
    a.on_key(Stroke::ctrl("r"));
    match &a.dialogs.last().unwrap().body {
        crate::ui::dialog::Body::Prompt(p) => assert_eq!(p.value, "Work Account"),
        other => panic!("{other:?}"),
    }
    a.on_key(Stroke::key("escape"));
    a.open_integrations(false, Some("openai".into()), true);
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("down"));
    let selected = a.dialogs.last_mut().and_then(|d| d.sel()).and_then(|s| s.selected_value());
    assert_eq!(selected.as_deref(), Some("cred_work"));
    a.on_key(Stroke::ctrl("d"));
    assert!(!requests(&state).iter().any(|r| r.0 == "DELETE"));
    a.on_key(Stroke::ctrl("d"));
    drive_until(&mut a, &mut rx, 2000, |_| requests(&state).iter().any(|r| r.0 == "DELETE")).await;
    a.on_event(event("credential.updated", json!({})));
    // Under load the list can reload once more after the entry is gone, so also wait for the selection to settle.
    drive_until(&mut a, &mut rx, 5000, |a| {
        !titles(a).iter().any(|t| t.starts_with("Work"))
            && matches!(a.dialogs.last().map(|d| &d.body), Some(crate::ui::dialog::Body::Select(s))
                if s.selected_value().as_deref() == Some("cred_personal"))
    })
    .await;
    let shown = render(&mut a, 100, 30).join("\n");
    assert!(shown.contains("Add account") && shown.contains("Personal") && !shown.contains("Work"), "{shown}");

    // Deleting the last account says so and closes.
    let selected = a.dialogs.last_mut().and_then(|d| d.sel()).and_then(|s| s.selected_value());
    assert_eq!(selected.as_deref(), Some("cred_personal"));
    a.on_key(Stroke::ctrl("d"));
    a.on_key(Stroke::ctrl("d"));
    drive_until(&mut a, &mut rx, 2000, |a| a.dialogs.is_empty()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Disconnected OpenAI"));
}

/// A shared identity's sign-in (2.5.1): `experimental.identity` names it.
fn acme() -> Value {
    json!({ "type": "credential", "method": "oauth", "id": "cred_acme", "label": "alice@acme.test · Acme SSO", "experimental": { "identity": "Acme SSO" } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_neither_another_account_nor_a_rename_for_an_identity_sign_in() {
    let state: Shared = Arc::new(Mutex::new(MockState { accounts: vec![acme()], ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("openai".into()), true);
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(!frame.contains("Add account"), "{frame}");
    assert!(frame.contains("alice@acme.test · Acme SSO") && frame.contains("delete") && !frame.contains("rename"), "{frame}");

    a.on_key(Stroke::ctrl("r"));
    drive_until(&mut a, &mut rx, 300, |_| false).await;
    assert!(!render(&mut a, 100, 30).join("\n").contains("Rename account"));
    assert!(requests(&state).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn says_that_removing_an_identity_shared_sign_in_signs_out_everywhere() {
    let state: Shared = Arc::new(Mutex::new(MockState { accounts: vec![acme()], ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("openai".into()), true);

    a.on_key(Stroke::ctrl("d"));
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("Press ctrl+d again to sign out of Acme SSO"), "{frame}");
    assert!(requests(&state).is_empty());

    a.on_key(Stroke::ctrl("d"));
    drive_until(&mut a, &mut rx, 2000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Signed out of Acme SSO everywhere")).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Signed out of Acme SSO everywhere"));
    assert_eq!(requests(&state), [("DELETE".to_string(), "/api/credential/cred_acme".to_string())]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_sign_in_shows_the_link_copies_the_code_and_cancels_when_closed() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Device login")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "Starting authorization…");
    assert!(inner(&lines[y + 3]).is_empty() && inner(&lines[y + 4]).is_empty());
    drive_until(&mut a, &mut rx, 2000, |a| a.integration_top_step() == Some("auto")).await;
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Device login")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "https://example.test/device");
    assert_eq!(inner(&lines[y + 4]), "Enter code: ABCD-12345");
    assert_eq!(inner(&lines[y + 6]), "Waiting for authorization…");
    assert_eq!(inner(&lines[y + 8]), "open o  copy c");
    crate::clipboard::TEST_CLIPBOARD.with(|c| *c.borrow_mut() = None);
    a.on_key(Stroke::key("c"));
    assert_eq!(crate::clipboard::TEST_CLIPBOARD.with(|c| c.borrow().clone()).as_deref(), Some("ABCD-12345"));
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Copied to clipboard"));
    a.on_key(Stroke::key("escape"));
    let _ = render(&mut a, 100, 30);
    drive_until(&mut a, &mut rx, 2000, |_| requests(&state).iter().any(|r| r.0 == "DELETE")).await;
    assert!(requests(&state).contains(&("DELETE".to_string(), "/api/integration/device/connect/oauth/att_1".to_string())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_sign_in_continues_to_the_models() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), oauth: vec![json!({ "status": "pending" }), json!({ "status": "complete" })], ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 4000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Connected Device")).await;
    assert_eq!(a.dialogs.last().map(|d| d.purpose.as_str()), Some("model"));
    // Settled: closing the model list cancels nothing.
    a.dialogs.clear();
    let _ = render(&mut a, 100, 30);
    drive_until(&mut a, &mut rx, 300, |_| false).await;
    assert!(!requests(&state).iter().any(|r| r.0 == "DELETE"));

    // A failed or expired attempt closes with a toast.
    state.lock().unwrap().oauth = vec![json!({ "status": "failed", "message": "Denied by the user" })];
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 3000, |a| a.dialogs.is_empty()).await;
    assert_eq!(a.toast.as_ref().map(|t| (t.variant.as_str(), t.message.as_str())), Some(("error", "Denied by the user")));
    state.lock().unwrap().oauth = vec![json!({ "status": "expired" })];
    a.toast = None;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 3000, |a| a.dialogs.is_empty()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Authorization expired"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selects_gemini_helium_at_high_right_after_a_google_ai_plan_sign_in() {
    let model = |id: &str| json!({ "id": id, "providerID": "google-ai-plan", "name": id, "variants": [{ "id": "low" }, { "id": "high" }] });
    let state: Shared = Arc::new(Mutex::new(MockState {
        oauth_mode: "auto".into(),
        oauth: vec![json!({ "status": "pending" }), json!({ "status": "complete" })],
        extra: vec![json!({ "id": "google-ai-plan", "name": "Google AI Ultra plan", "methods": [{ "type": "oauth", "id": "google", "label": "Sign in with Google (AI Ultra)" }], "connections": [] })],
        models: vec![model("gemini-4-neon"), model("gemini-4-hydrogen"), model("gemini-helium")],
        ..Default::default()
    }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("google-ai-plan".into()), true);
    drive_until(&mut a, &mut rx, 4000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Connected Google AI Ultra plan")).await;
    let current = a.current_model().unwrap();
    assert_eq!((current.provider_id.as_str(), current.id.as_str()), ("google-ai-plan", "gemini-helium"));
    assert_eq!(a.current_variant().as_deref(), Some("high"));
    assert!(a.dialogs.is_empty());

    // Without the recommended model, the sign-in lists the models as before.
    state.lock().unwrap().models = vec![model("gemini-4-neon")];
    state.lock().unwrap().oauth = vec![json!({ "status": "pending" }), json!({ "status": "complete" })];
    a.open_integrations(true, Some("google-ai-plan".into()), true);
    drive_until(&mut a, &mut rx, 4000, |a| a.dialogs.last().is_some_and(|d| d.purpose == "model")).await;
    assert_eq!(a.dialogs.last().map(|d| d.purpose.as_str()), Some("model"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_attempt_asks_for_the_code_and_shows_errors() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "code".into(), ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("paste".into()), true);
    drive_until(&mut a, &mut rx, 2000, |a| matches!(a.dialogs.last().map(|d| &d.body), Some(crate::ui::dialog::Body::Prompt(_)))).await;
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Paste a code")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "Enter code: ABCD-12345");
    assert_eq!(inner(&lines[y + 4]), "https://example.test/paste");
    assert_eq!(inner(&lines[y + 6]), "Authorization code");
    for c in "bad".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 2000, |a| texts(a).contains("Authentication failed")).await;
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 6]), "Authentication failed");
    assert_eq!(inner(&lines[y + 8]), "bad");
    a.on_key(Stroke::ctrl("u"));
    for c in "good".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 2000, |a| a.dialogs.is_empty()).await;
    assert_eq!(state.lock().unwrap().log.iter().filter(|r| r.path.ends_with("/complete")).map(|r| r.body.clone()).collect::<Vec<_>>(), [json!({ "code": "bad" }), json!({ "code": "good" })]);
    assert!(!requests(&state).iter().any(|r| r.0 == "DELETE"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_command_shows_its_output_until_it_finishes() {
    let state: Shared = Arc::new(Mutex::new(MockState {
        command: vec![json!({ "status": "pending" }), json!({ "status": "pending", "message": "Open the page to continue.\n" }), json!({ "status": "complete" })],
        ..Default::default()
    }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("cmd".into()), true);
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Log in")).unwrap();
    assert_eq!(col(&lines[y], "Log in"), 9);
    assert_eq!(col(&lines[y], "esc close") + "esc close".len(), 91);
    assert_eq!(lines[y + 6].trim(), "Starting command…");
    drive_until(&mut a, &mut rx, 3000, |a| texts(a).contains("Open the page")).await;
    let lines = render(&mut a, 100, 30);
    assert_eq!(lines[y + 3].trim(), "Open the page to continue.");
    assert_eq!(lines[y + 6].trim(), "Waiting for command to finish…");
    let t = a.theme().clone();
    let buf = frame(&mut a, 100, 30);
    assert_eq!(buf[(6, y as u16 + 2)].bg, t.background.raised.high.tui());
    drive_until(&mut a, &mut rx, 3000, |a| a.dialogs.is_empty()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Connected Cmd"));
}

// ---- 2.2.7 -----------------------------------------------------------------------------------

/// #61706, #62929: an auto attempt with `paste: true` is a prompt for the redirect URL; the status poll still
/// settles it. Enter on an empty prompt opens the link; a failed completion shows its error and keeps waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paste_attempt_takes_the_redirect_url() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), paste: true, ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(false, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 2000, |a| matches!(a.dialogs.last().map(|d| &d.body), Some(crate::ui::dialog::Body::Prompt(_)))).await;
    assert_eq!(a.integration_top_step(), Some("auto"));
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Device login")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "Enter code: ABCD-12345");
    assert_eq!(inner(&lines[y + 4]), "https://example.test/device");
    assert_eq!(inner(&lines[y + 6]), "Waiting for authorization… Press enter to open the");
    assert_eq!(inner(&lines[y + 7]), "link. If the browser can't reach this machine, paste");
    assert_eq!(inner(&lines[y + 8]), "the URL it was redirected to.");
    assert_eq!(inner(&lines[y + 10]), "Redirect URL");
    assert_eq!(inner(&lines[y + 12]), "submit enter  copy link tab");
    // `o` and `c` type into the prompt; tab copies the link's code (or the link).
    crate::clipboard::TEST_CLIPBOARD.with(|c| *c.borrow_mut() = None);
    a.on_key(Stroke::key("tab"));
    assert_eq!(crate::clipboard::TEST_CLIPBOARD.with(|c| c.borrow().clone()).as_deref(), Some("ABCD-12345"));
    // Enter on an empty prompt opens the link (no request).
    a.on_key(Stroke::key("return"));
    assert!(!requests(&state).iter().any(|r| r.1.ends_with("/complete")));
    for c in "bad".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    drive_until(&mut a, &mut rx, 2000, |a| texts(a).contains("Authentication failed")).await;
    let lines = render(&mut a, 100, 30);
    assert_eq!(inner(&lines[y + 10]), "Authentication failed");
    assert_eq!(inner(&lines[y + 12]), "bad");
    a.on_key(Stroke::ctrl("u"));
    for c in "http://127.0.0.1:1/callback?code=x".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.on_key(Stroke::key("return"));
    state.lock().unwrap().oauth = vec![json!({ "status": "complete" })];
    drive_until(&mut a, &mut rx, 4000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Connected Device")).await;
    let completes: Vec<Value> = state.lock().unwrap().log.iter().filter(|r| r.path.ends_with("/complete")).map(|r| r.body.clone()).collect();
    assert_eq!(completes, [json!({ "code": "bad" }), json!({ "code": "http://127.0.0.1:1/callback?code=x" })]);
    assert!(a.dialogs.is_empty());
    assert!(!requests(&state).iter().any(|r| r.0 == "DELETE"));
}

/// #62245: after an MCP server's sign-in the `/mcp` list comes back with that server selected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_sign_in_returns_to_the_server_list() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), oauth: vec![json!({ "status": "complete" })], ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.store.location_mut("/work/proj").mcp = Some(vec![
        McpServer { name: "alpha".into(), status: McpStatus { status: "connected".into(), error: None }, integration_id: None },
        McpServer { name: "device".into(), status: McpStatus { status: "needs_auth".into(), error: None }, integration_id: Some("device".into()) },
        McpServer { name: "zeta".into(), status: McpStatus { status: "connected".into(), error: None }, integration_id: None },
    ]);
    a.run_command("mcp.list", None);
    a.on_key(Stroke::key("down"));
    a.on_key(Stroke::key("return"));
    assert_eq!(a.dialogs.len(), 1, "the sign-in takes the list's place");
    drive_until(&mut a, &mut rx, 4000, |a| a.toast.as_ref().is_some_and(|t| t.message == "Connected Device")).await;
    let d = a.dialogs.last_mut().unwrap();
    assert_eq!(d.purpose, "mcp");
    assert_eq!(d.sel().unwrap().selected_value().as_deref(), Some("device"));
}

// ---- 2.6.4: the local agent CLI under Anthropic, sign-in notices, retry and cancel -------------------------------

fn anthropic_rows(agent_connections: Value) -> Vec<Value> {
    vec![
        integration("anthropic", "Anthropic", json!({ "methods": [{ "type": "key", "label": "API key" }] })),
        integration("claude-agent", "Claude Agent", json!({ "methods": [{ "type": "external", "id": "claude-login", "label": "Claude Agent" }], "connections": agent_connections })),
    ]
}

// integration-options.test.ts: "offers Claude Agent's sign-in from Anthropic's row, ahead of the API key"
#[test]
fn offers_the_local_agent_cli_sign_in_from_anthropics_row_ahead_of_the_api_key() {
    let list = anthropic_rows(json!([]));
    let (anthropic, agent) = (list[0].clone(), list[1].clone());
    let choices: Vec<(String, String)> = connect_choices(&integration_members(&anthropic, &[agent.clone(), anthropic.clone()]))
        .iter()
        .map(|c| (c.integration["id"].as_str().unwrap().to_string(), c.method["type"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(choices, [("claude-agent".to_string(), "external".to_string()), ("anthropic".to_string(), "key".to_string())]);
    assert_eq!(ids(&integration_options(&list)), ["anthropic"]);
    // Without Anthropic to list it under, it keeps its own row.
    assert_eq!(ids(&integration_options(&[agent])), ["claude-agent"]);
}

// dialog-integration.test.tsx: "lists Claude Agent's account and sign-in under Anthropic"
#[test]
fn lists_the_local_agent_cli_account_and_sign_in_under_anthropic() {
    let mut a = app();
    let mut list = menu_catalog();
    list.extend(anthropic_rows(json!([{ "type": "credential", "id": "cred_claude", "label": "Claude Agent", "method": "external" }])));
    a.store.location_mut("/work/proj").integrations = Some(list);
    a.open_integrations(false, None, false);
    let frame = render(&mut a, 100, 30);
    assert!(frame.iter().any(|l| l.contains("Anthropic")), "{}", frame.join("\n"));
    assert!(!frame.iter().any(|l| l.contains("Claude Agent") && !l.contains("Anthropic")), "{}", frame.join("\n"));
    // Searching for the plan finds the row it is listed under.
    for c in "agent".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(!frame.contains("OpenAI"), "{frame}");
    a.on_key(Stroke::key("return"));
    let frame = render(&mut a, 100, 30);
    assert!(frame.iter().any(|l| l.contains("Connected accounts")), "{}", frame.join("\n"));
    let row = frame.iter().find(|l| l.contains("Claude Agent")).unwrap();
    assert!(row.contains('\u{25cf}'), "{row}");
    a.on_key(Stroke::key("return"));
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("Connect Anthropic"), "{frame}");
    let (agent, key) = (frame.find("Claude Agent").unwrap(), frame.find("API key").unwrap());
    assert!(agent < key, "{frame}");
}

// Each member's own account is current: an Anthropic API key and the local agent CLI's login are both in use.
#[test]
fn marks_each_members_active_account() {
    let mut a = app();
    let mut list = anthropic_rows(json!([{ "type": "credential", "id": "cred_claude", "label": "Claude Agent", "method": "external" }]));
    list[0]["connections"] = json!([{ "type": "credential", "id": "cred_key", "label": "Work key", "method": "key" }, { "type": "credential", "id": "cred_old", "label": "Old key", "method": "key" }]);
    a.store.location_mut("/work/proj").integrations = Some(list);
    a.open_integrations(true, Some("anthropic".into()), true);
    let lines = render(&mut a, 100, 30);
    let marked = |needle: &str| lines.iter().find(|l| l.contains(needle)).is_some_and(|l| l.contains('\u{25cf}'));
    assert!(marked("Work key") && marked("Claude Agent") && !marked("Old key"), "{}", lines.join("\n"));
}

#[test]
fn breaks_a_long_sign_in_link_into_two_rows() {
    assert_eq!(link_rows("https://example.test/a", 40), ["https://example.test/a"]);
    let url = "https://auth.example.test/oauth/authorize?client_id=abc&redirect_uri=http%3A%2F%2Flocalhost&scope=all";
    let rows = link_rows(url, 50);
    assert_eq!(rows[0], "https://auth.example.test/oauth/authorize?");
    assert!(rows[1].starts_with("client_id=abc&redirect_uri") && rows[1].chars().count() <= 50, "{rows:?}");
    // The break may come early, and without one the first row is cut at the width.
    assert_eq!(link_rows(&format!("https://{}", "x".repeat(80)), 30)[0], "https://");
    let rows = link_rows(&"x".repeat(80), 30);
    assert_eq!(rows[0].chars().count(), 30);
    assert_eq!(rows.len(), 2);
}

#[test]
fn names_the_account_a_sign_in_added() {
    let before = json!({ "id": "openai", "name": "OpenAI", "connections": [{ "type": "credential", "id": "cred_1", "label": "Personal" }] });
    let after = |label: &str| vec![json!({ "id": "openai", "name": "OpenAI", "connections": [{ "type": "credential", "id": "cred_1", "label": "Personal" }, { "type": "credential", "id": "cred_2", "label": label }] })];
    assert_eq!(connected_as(&before, &after("dev@example.test")).as_deref(), Some("dev@example.test"));
    // A connection nothing named is labeled after the integration, which the message already says.
    assert_eq!(connected_as(&before, &after("OpenAI 2")), None);
    assert_eq!(connected_as(&before, &[before.clone()]), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shows_the_sign_in_notice_and_says_who_signed_in() {
    let state: Shared = Arc::new(Mutex::new(MockState {
        oauth_mode: "auto".into(),
        notice: Some("Uses your Device plan's usage.".into()),
        oauth: vec![json!({ "status": "pending" })],
        ..Default::default()
    }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 2000, |a| a.integration_top_step() == Some("auto")).await;
    let lines = render(&mut a, 100, 30);
    let y = lines.iter().position(|l| l.contains("Device login")).unwrap();
    assert_eq!(inner(&lines[y + 2]), "https://example.test/device");
    assert_eq!(inner(&lines[y + 4]), "Enter code: ABCD-12345");
    assert_eq!(inner(&lines[y + 6]), "Uses your Device plan's usage.");
    assert_eq!(inner(&lines[y + 8]), "Waiting for authorization…");
    // The sign-in completes and adds an account with its own name.
    {
        let mut s = state.lock().unwrap();
        s.added = vec![("device".into(), json!({ "type": "credential", "id": "cred_dev", "label": "dev@example.test", "method": "oauth" }))];
        s.oauth = vec![json!({ "status": "complete" })];
    }
    drive_until(&mut a, &mut rx, 4000, |a| a.toast.as_ref().is_some_and(|t| t.message.starts_with("Connected"))).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Connected Device as dev@example.test"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_check_before_the_integration_loads_asks_again() {
    let state: Shared = Arc::new(Mutex::new(MockState {
        oauth_mode: "auto".into(),
        missing: 2,
        expires: Some(i64::MAX / 2),
        oauth: vec![json!({ "status": "complete" })],
        ..Default::default()
    }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 6000, |a| a.toast.is_some()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Connected Device"));
    assert_eq!(state.lock().unwrap().missing, 0);

    // Once the attempt has expired, a missing integration ends it with the error.
    {
        let mut s = state.lock().unwrap();
        s.missing = 1;
        s.expires = Some(2);
    }
    a.toast = None;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 3000, |a| a.toast.is_some()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Integration not found: device"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_status_check_still_cancels_the_attempt() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), broken: true, ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    drive_until(&mut a, &mut rx, 3000, |a| a.toast.is_some()).await;
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Status check failed"));
    let _ = render(&mut a, 100, 30);
    drive_until(&mut a, &mut rx, 2000, |_| requests(&state).iter().any(|r| r.0 == "DELETE")).await;
    assert!(requests(&state).contains(&("DELETE".to_string(), "/api/integration/device/connect/oauth/att_1".to_string())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_before_the_attempt_starts_cancels_it() {
    let state: Shared = Arc::new(Mutex::new(MockState { oauth_mode: "auto".into(), ..Default::default() }));
    let (mut a, mut rx) = flow_app(&state).await;
    a.open_integrations(true, Some("device".into()), true);
    a.on_key(Stroke::key("escape"));
    let _ = render(&mut a, 100, 30);
    drive_until(&mut a, &mut rx, 2000, |_| requests(&state).iter().any(|r| r.0 == "DELETE")).await;
    assert!(requests(&state).contains(&("DELETE".to_string(), "/api/integration/device/connect/oauth/att_1".to_string())));
    assert!(a.dialogs.is_empty());
}
