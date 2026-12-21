//! The 2.6.4 catch-up of sign-in and OpenCode Go in the terminal UI: Go notices with the steps OpenCode Console offers
//! (#68523, #69619, #69629, #70456), the Go-active refusal (#69828), no free-tier reset time (#70967), the first Go
//! model a new workspace may use (#70524), sending a prompt for a provider that uses an identity (#69657) and the model
//! picker waiting for a sign-in's models (#70165, #71258). `app-lifecycle.test.tsx`, `usage-limits.test.tsx`,
//! `prompt-identity-model.test.tsx` and `dialog-model.test.tsx`.

use super::tests::{app, render};
use super::*;
use crate::keymap::Stroke;
use serde_json::{Value, json};

const GO_PAGE: &str = "https://opencode.ai/console/wrk_go/go";

fn contains(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|l| l.contains(needle))
}

/// `goNoticeFrame`: a Go session whose turn stopped with `error`, rendered at 100 columns.
fn go_notice_frame(kind: &str, status: i64, body: Value, provider: &str) -> Vec<String> {
    let mut a = app();
    let loc = a.store.location_mut("/work/proj");
    loc.providers = Some(vec![
        ProviderInfo { id: "opencode-go".into(), name: "OpenCode Go".into(), integration_id: Some("opencode".into()), ..Default::default() },
        ProviderInfo { id: "acme".into(), name: "Acme".into(), ..Default::default() },
    ]);
    let id = "ses_go_notice".to_string();
    a.store.remember(SessionInfo {
        id: id.clone(),
        title: Some("Go notice".into()),
        agent: Some("build".into()),
        location: LocationRef { directory: "/work/proj".into(), workspace_id: None },
        ..Default::default()
    });
    let msgs: Vec<Message> = serde_json::from_value(json!([
        { "id": "msg_go_user", "type": "user", "text": "Refactor the parser", "time": { "created": 1 } },
        { "id": "msg_go_assistant", "type": "assistant", "agent": "build", "model": { "id": "glm-5-go", "providerID": provider }, "content": [], "finish": "error",
          "error": { "type": kind, "message": "Refused", "status": status, "response": { "body": body.to_string() }, "retryAfterMs": 3_600_000.0 },
          "time": { "created": 2, "completed": 3 } }
    ]))
    .unwrap();
    a.store.messages.insert(id.clone(), msgs);
    a.store.loaded.insert(format!("session.message:{id}"));
    a.store.loaded.insert(format!("session.pending:{id}"));
    a.route = Route::Session(id);
    render(&mut a, 100, 40)
}

fn go_limit(metadata: Value) -> Vec<String> {
    let body = json!({ "type": "error", "error": { "type": "GoUsageLimitError", "message": "OpenCode Go usage limit reached" }, "metadata": metadata });
    go_notice_frame("provider.go-limit", 429, body, "opencode-go")
}

fn go_ended(metadata: Value) -> Vec<String> {
    let body = json!({ "error": { "type": "permission_error", "message": "An active OpenCode Go subscription is required." }, "metadata": metadata });
    go_notice_frame("provider.go-access", 403, body, "opencode-go")
}

fn empty_balance(metadata: Value, provider: &str) -> Vec<String> {
    let body = json!({ "type": "error", "error": { "type": "CreditsError", "message": "Your OpenCode Go limit is used up." }, "metadata": metadata });
    go_notice_frame("provider.quota", 402, body, provider)
}

#[test]
fn a_go_usage_limit_links_use_balance_and_go_plus_from_the_gateways_metadata() {
    let lines = go_limit(json!({
        "workspace": "wrk_go", "limitName": "5 hour", "product": "go",
        "action": { "kind": "extra_usage", "url": format!("{GO_PAGE}?use_balance=1") },
        "secondary": { "kind": "upgrade", "url": format!("{GO_PAGE}?upgrade=1") },
    }));
    let joined = lines.join("\n");
    assert!(contains(&lines, "OpenCode Go 5-hour limit reached"), "{joined}");
    assert!(contains(&lines, "Resets "), "{joined}");
    assert!(contains(&lines, "Switch to a free model with"), "{joined}");
    assert!(contains(&lines, "Turn on Use balance:") && contains(&lines, &format!("{GO_PAGE}?use_balance=1")), "{joined}");
    assert!(contains(&lines, "Upgrade to Go Plus:") && contains(&lines, &format!("{GO_PAGE}?upgrade=1")), "{joined}");
    // A blank line keeps each step's label with its own link.
    let at = lines.iter().position(|l| l.contains("Upgrade to Go Plus:")).unwrap();
    assert_eq!(lines[at - 1].trim(), "┃", "{joined}");
    assert!(!joined.contains("Error:"), "{joined}");
}

#[test]
fn a_member_at_a_usage_limit_hears_an_owner_or_admin_can_turn_on_use_balance() {
    for (product, plan) in [("go", "Go"), ("go-teams", "Go Teams")] {
        let lines = go_limit(json!({ "workspace": "wrk_go", "limitName": "monthly", "product": product }));
        let joined = lines.join("\n");
        assert!(contains(&lines, &format!("OpenCode {plan} monthly limit reached")), "{joined}");
        assert!(contains(&lines, "An owner or admin can turn on Use balance."), "{joined}");
        assert!(!joined.contains("https://"), "{joined}");
    }
}

#[test]
fn an_empty_balance_behind_use_balance_links_add_balance() {
    let billing = "https://opencode.ai/console/wrk_go/billing?credits=1";
    let lines = empty_balance(json!({ "workspace": "wrk_go", "source": "go_balance", "action": { "kind": "add_balance", "url": billing } }), "opencode-go");
    let joined = lines.join("\n");
    assert!(contains(&lines, "OpenCode Go limit used up") && contains(&lines, "Your balance has run out."), "{joined}");
    assert!(contains(&lines, "Add balance:") && contains(&lines, billing), "{joined}");
    assert!(!joined.contains("Error:"), "{joined}");
    // Another provider's 402 never reads as Go's empty balance.
    let lines = empty_balance(json!({ "workspace": "wrk_go", "source": "go_balance", "action": { "kind": "add_balance", "url": billing } }), "acme");
    let joined = lines.join("\n");
    assert!(!contains(&lines, "OpenCode Go limit used up") && !contains(&lines, "Add balance:"), "{joined}");
    // A member hears who can add balance.
    let lines = empty_balance(json!({ "workspace": "wrk_go", "source": "go_balance" }), "opencode-go");
    let joined = lines.join("\n");
    assert!(contains(&lines, "An owner or admin can add balance."), "{joined}");
    assert!(!joined.contains("https://"), "{joined}");
}

#[test]
fn an_ended_go_subscription_offers_to_renew_instead_of_an_error() {
    let lines = go_ended(json!({ "workspace": "wrk_go", "reason": "ended", "action": { "kind": "renew", "url": format!("{GO_PAGE}?comeback=1") } }));
    let joined = lines.join("\n");
    assert!(contains(&lines, "OpenCode Go has ended") && contains(&lines, "Your sessions and settings are unchanged."), "{joined}");
    assert!(contains(&lines, "Renew Go:") && contains(&lines, &format!("{GO_PAGE}?comeback=1")), "{joined}");
    assert!(!joined.contains("Error:"), "{joined}");
    for (product, plan) in [("go-teams", "Go Teams"), ("go-plus", "Go Plus")] {
        let lines = go_ended(json!({ "workspace": "wrk_go", "reason": "ended", "product": product, "action": { "kind": "renew", "url": GO_PAGE } }));
        let joined = lines.join("\n");
        assert!(contains(&lines, &format!("OpenCode {plan} has ended")) && contains(&lines, &format!("Renew {plan}:")), "{joined}");
    }
    // Without a step, as a Go Teams member or service key gets, it stays an error.
    let lines = go_ended(json!({ "workspace": "wrk_go", "reason": "ended", "product": "go-teams" }));
    let joined = lines.join("\n");
    assert!(joined.contains("Error:") && !joined.contains("Renew Go"), "{joined}");
}

#[test]
fn a_paused_go_subscription_says_the_day_it_resumes() {
    let resumes = "2027-01-10T12:00:00.000Z";
    let lines = go_ended(json!({ "workspace": "wrk_go", "reason": "paused", "resumesAt": resumes, "action": { "kind": "resume", "url": GO_PAGE } }));
    let joined = lines.join("\n");
    let day = crate::util::usage_limits::format_day(oc_util::go_refusal::js_date_parse(resumes).unwrap());
    assert_eq!(day, chrono::DateTime::parse_from_rfc3339(resumes).unwrap().with_timezone(&chrono::Local).format("%b %-d").to_string());
    assert!(contains(&lines, &format!("OpenCode Go is paused until {day}")), "{joined}");
    assert!(contains(&lines, "It resumes on its own then.") && contains(&lines, "Resume Go:"), "{joined}");
    // A lapsed renewal says what brings Go back.
    let lines = go_ended(json!({ "workspace": "wrk_go", "reason": "lapsed", "action": { "kind": "pay", "url": GO_PAGE } }));
    let joined = lines.join("\n");
    assert!(contains(&lines, "OpenCode Go is waiting for its renewal") && contains(&lines, "Go comes back as soon as next month is paid."), "{joined}");
    assert!(contains(&lines, "Pay for next month:"), "{joined}");
}

// usage-limits.test.tsx: "a Go-active refusal points at the model picker"
#[test]
fn a_go_active_refusal_points_at_the_model_picker() {
    let lines = go_notice_frame("provider.go-active", 429, json!({}), "opencode");
    let joined = lines.join("\n");
    assert!(contains(&lines, "OpenCode Go is active"), "{joined}");
    assert!(contains(&lines, "Switch to an OpenCode Go model with") && contains(&lines, "to continue."), "{joined}");
    assert!(!joined.contains("Error:"), "{joined}");
}

// ---- #70524: the first Go model a new workspace may use -------------------------------------------------------------

fn go_model(id: &str, status: &str) -> ModelInfo {
    ModelInfo { id: id.into(), model_id: id.into(), provider_id: "opencode-go".into(), name: id.into(), status: status.into(), enabled: true, ..Default::default() }
}

#[test]
fn picks_the_first_go_model_the_default_regions_allow() {
    use crate::util::usage_limits::first_allowed_go_model;
    let list = vec![go_model("old", "deprecated"), go_model("deepseek-v4-pro", "active"), go_model("deepseek-flash", "active"), go_model("kimi-k3", "active"), go_model("glm-5", "active")];
    assert_eq!(first_allowed_go_model(&list).map(|m| m.id.as_str()), Some("kimi-k3"));
    assert_eq!(first_allowed_go_model(&list[..3]), None);
}

// ---- #69657: a provider that uses an identity --------------------------------------------------------------------

fn signed_out(identity: bool) -> App {
    let mut a = app();
    let loc = a.store.location_mut("/work/proj");
    loc.models = Some(vec![go_model("glm-5", "active")]);
    let experimental = identity.then(|| json!({ "identity": "acme" }));
    loc.providers = Some(vec![ProviderInfo { id: "litellm".into(), name: "LiteLLM".into(), experimental, ..Default::default() }]);
    a.set_model(ModelRef { provider_id: "litellm".into(), id: "chat".into(), variant: None }, false);
    for c in "hello".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    a.submit("steer");
    a
}

// prompt-identity-model.test.tsx
#[test]
fn sends_the_prompt_when_the_unavailable_models_provider_uses_an_identity() {
    let a = signed_out(true);
    assert!(a.toast.as_ref().is_none_or(|t| t.title.as_deref() != Some("Model unavailable")), "{:?}", a.toast);
    assert!(a.editor.text.is_empty());
    let a = signed_out(false);
    assert_eq!(a.toast.as_ref().and_then(|t| t.title.as_deref()), Some("Model unavailable"));
    assert_eq!(a.editor.text, "hello");
}

// ---- #70165, #71258: the model picker waits for a sign-in's models ------------------------------------------------

fn litellm(a: &mut App, provider: bool) {
    let loc = a.store.location_mut("/work/proj");
    loc.models = Some(vec![go_model("glm-5", "active")]);
    loc.integrations = Some(vec![json!({ "id": "litellm", "name": "LiteLLM", "methods": [], "connections": [{ "type": "credential", "id": "cred_1", "label": "LiteLLM" }] })]);
    loc.providers = Some(if provider { vec![ProviderInfo { id: "litellm".into(), name: "LiteLLM".into(), integration_id: Some("litellm".into()), ..Default::default() }] } else { vec![] });
}

// dialog-model.test.tsx: "says the models are loading right after a sign-in until the provider discovers them"
#[test]
fn says_the_models_are_loading_right_after_a_sign_in_until_the_provider_discovers_them() {
    for new_designs in [false, true] {
        let mut a = if new_designs { super::tests::app_new_designs() } else { app() };
        litellm(&mut a, true);
        a.open_model_dialog(Some("litellm".into()));
        let frame = render(&mut a, 100, 30).join("\n");
        assert!(frame.contains("Loading models…") && !frame.contains("No items available"), "{frame}");
        // The provider discovers its models: the open picker lists them.
        let mut proxy = go_model("proxy-model", "active");
        proxy.provider_id = "litellm".into();
        proxy.name = "Proxy Model".into();
        a.store.location_mut("/work/proj").models.as_mut().unwrap().push(proxy);
        a.refresh_model_dialog(Some("litellm".into()));
        let frame = render(&mut a, 100, 30).join("\n");
        assert!(frame.contains("Proxy Model") && !frame.contains("Loading models…"), "{frame}");
    }
}

// dialog-model.test.tsx: "says the list is empty when the provider discovers no models in time"
#[test]
fn says_the_list_is_empty_when_the_provider_discovers_no_models_in_time() {
    let mut a = app();
    litellm(&mut a, true);
    a.open_model_dialog(Some("litellm".into()));
    let (id, wait) = a.model_discovering.clone().unwrap();
    a.model_discovery_ended(&id, wait);
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(!frame.contains("Loading models…") && frame.contains("No items available"), "{frame}");
    // An earlier wait ending changes nothing.
    a.open_model_dialog(Some("litellm".into()));
    a.model_discovery_ended(&id, wait);
    assert!(render(&mut a, 100, 30).join("\n").contains("Loading models…"));
}

// A gateway still without a provider once the wait ends lists every model (#71258).
#[test]
fn an_integration_still_without_a_provider_lists_every_model() {
    let mut a = app();
    litellm(&mut a, false);
    a.open_model_dialog(Some("litellm".into()));
    let (id, wait) = a.model_discovering.clone().unwrap();
    a.model_discovery_ended(&id, wait);
    let frame = render(&mut a, 100, 30).join("\n");
    assert!(frame.contains("glm-5"), "{frame}");
    assert_eq!(a.dialogs.last().and_then(|d| d.data.get("provider").cloned()), Some(Value::Null));
}
