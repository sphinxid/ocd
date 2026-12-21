//! `GoRefusal` (`schema/src/go-refusal.ts`): what OpenCode Console's Go refusal says in its envelope's top-level
//! `metadata`, from a provider error body. Core reads it to tell Go's standing from a credential to replace, and the
//! TUI's Go notices read the rest: when Go resumes, the window and plan a limit names, what an empty balance needed,
//! and the steps Console offers.
//!
//! A field of the wrong shape (or one the gateway adds later) decodes as absent instead of discarding the rest; only
//! a Console workspace ID counts as a workspace, and only an action that opens OpenCode Console over HTTPS is offered.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// The next step OpenCode Console offers on a Go refusal; clients label it by kind and open its URL.
pub const ACTION_KINDS: [&str; 7] = ["renew", "pay", "update_payment", "resume", "extra_usage", "upgrade", "add_balance"];
/// Why a Go subscription refused: none without one, otherwise the access phase that refused.
pub const REASONS: [&str; 5] = ["none", "upcoming", "lapsed", "paused", "ended"];
/// What an empty-balance refusal (402) needed balance for: Go's Use balance fallback, or OpenCode API billing.
pub const FUNDING_SOURCES: [&str; 2] = ["go_balance", "balance"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    /// One of [`ACTION_KINDS`].
    pub kind: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GoRefusal {
    pub workspace: Option<String>,
    /// One of [`REASONS`].
    pub reason: Option<String>,
    /// When a paused Go resumes, in epoch milliseconds.
    pub resumes_at: Option<f64>,
    /// The usage window that refused: "5 hour", "weekly" or "monthly".
    pub limit_name: Option<String>,
    /// The plan: `go`, `go-plus` or `go-teams`.
    pub product: Option<String>,
    /// One of [`FUNDING_SOURCES`].
    pub source: Option<String>,
    pub action: Option<Action>,
    pub secondary: Option<Action>,
}

impl GoRefusal {
    /// `GoRefusal.decode(body)`: `None` without a body, for one that isn't a JSON object, or without an object
    /// `metadata`.
    pub fn decode(body: Option<&str>) -> Option<Self> {
        static WORKSPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:org|wrk)_[A-Za-z0-9_-]+$").unwrap());
        let value: Value = serde_json::from_str(body?).ok()?;
        let metadata = value.as_object()?.get("metadata")?.as_object()?;
        let text = |key: &str| metadata.get(key).and_then(Value::as_str);
        let one_of = |key: &str, allowed: &[&str]| text(key).filter(|v| allowed.contains(v)).map(String::from);
        Some(GoRefusal {
            workspace: text("workspace").filter(|w| WORKSPACE.is_match(w)).map(String::from),
            reason: one_of("reason", &REASONS),
            resumes_at: text("resumesAt").and_then(js_date_parse),
            limit_name: text("limitName").map(String::from),
            product: text("product").map(String::from),
            source: one_of("source", &FUNDING_SOURCES),
            action: metadata.get("action").and_then(console_action),
            secondary: metadata.get("secondary").and_then(console_action),
        })
    }
}

/// `Action` decoded leniently, then `consoleAction`: any provider can send an error body, so only an action that
/// opens OpenCode Console (`opencode.ai` or a subdomain, HTTPS, no credentials) is offered, with its URL normalized.
fn console_action(value: &Value) -> Option<Action> {
    let kind = value.get("kind")?.as_str().filter(|k| ACTION_KINDS.contains(k))?;
    let url = url::Url::parse(value.get("url")?.as_str()?).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    (host == "opencode.ai" || host.ends_with(".opencode.ai")).then(|| Action { kind: kind.into(), url: url.to_string() })
}

/// `GoRefusal.planName`: the plan a refusal's `product` names, as notices and steps say it.
pub fn plan_name(product: Option<&str>) -> &'static str {
    match product {
        Some("go-teams") => "Go Teams",
        Some("go-plus") => "Go Plus",
        _ => "Go",
    }
}

/// `GoRefusal.goPage`: the workspace's Go page in OpenCode Console, or Console's own Go page without a workspace.
pub fn go_page(workspace: Option<&str>) -> String {
    match workspace {
        Some(w) => format!("https://opencode.ai/console/{}/go", encode_uri_component(w)),
        None => "https://opencode.ai/console/go".into(),
    }
}

fn encode_uri_component(s: &str) -> String {
    const KEEP: &str = "-_.!~*'()";
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || KEEP.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `Date.parse` for the ISO forms an error envelope carries: date-only strings are UTC, date-times without an offset
/// are local time.
pub fn js_date_parse(s: &str) -> Option<f64> {
    use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis() as f64);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            return Local.from_local_datetime(&n).earliest().map(|d| d.timestamp_millis() as f64);
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis() as f64);
    }
    None
}

#[cfg(test)]
mod tests {
    //! `go-refusal.test.ts` (2.6.4).
    use super::*;
    use serde_json::json;

    fn body(metadata: Value) -> String {
        json!({ "error": { "type": "permission_error", "message": "…" }, "metadata": metadata }).to_string()
    }

    fn action(kind: &str, url: &str) -> Option<Action> {
        Some(Action { kind: kind.into(), url: url.into() })
    }

    #[test]
    fn reads_the_standing_when_go_resumes_and_the_action_console_offers() {
        let refusal = GoRefusal::decode(Some(&body(json!({
            "workspace": "wrk_go",
            "reason": "paused",
            "resumesAt": "2027-01-10T00:00:00.000Z",
            "action": { "kind": "resume", "url": "https://opencode.ai/console/wrk_go/go" }
        }))));
        assert_eq!(
            refusal,
            Some(GoRefusal {
                workspace: Some("wrk_go".into()),
                reason: Some("paused".into()),
                resumes_at: Some(1_799_539_200_000.0),
                action: action("resume", "https://opencode.ai/console/wrk_go/go"),
                ..Default::default()
            })
        );
    }

    #[test]
    fn reads_a_usage_limits_window_plan_and_both_actions() {
        let refusal = GoRefusal::decode(Some(&body(json!({
            "workspace": "wrk_go",
            "limitName": "5 hour",
            "product": "go",
            "action": { "kind": "extra_usage", "url": "https://opencode.ai/console/wrk_go/go" },
            "secondary": { "kind": "upgrade", "url": "https://opencode.ai/console/wrk_go/go?upgrade=1" }
        }))))
        .unwrap();
        assert_eq!(refusal.limit_name.as_deref(), Some("5 hour"));
        assert_eq!(refusal.product.as_deref(), Some("go"));
        assert_eq!(refusal.action.unwrap().kind, "extra_usage");
        assert_eq!(refusal.secondary, action("upgrade", "https://opencode.ai/console/wrk_go/go?upgrade=1"));
    }

    #[test]
    fn reads_an_empty_balances_source_and_its_add_balance_action() {
        let refusal = GoRefusal::decode(Some(&body(json!({
            "workspace": "wrk_go",
            "source": "go_balance",
            "action": { "kind": "add_balance", "url": "https://opencode.ai/console/wrk_go/billing?credits=1" }
        }))))
        .unwrap();
        assert_eq!(refusal.source.as_deref(), Some("go_balance"));
        assert_eq!(refusal.action, action("add_balance", "https://opencode.ai/console/wrk_go/billing?credits=1"));
    }

    #[test]
    fn drops_an_unknown_or_malformed_field_and_keeps_the_rest() {
        let refusal = GoRefusal::decode(Some(&body(
            json!({ "workspace": "wrk_go", "reason": "later", "resumesAt": "soon", "action": { "kind": "teleport", "url": "x" } }),
        )));
        assert_eq!(refusal, Some(GoRefusal { workspace: Some("wrk_go".into()), ..Default::default() }));
        let wrong = GoRefusal::decode(Some(&body(json!({ "workspace": "org_1", "reason": 3, "source": "card", "product": 1 }))));
        assert_eq!(wrong, Some(GoRefusal { workspace: Some("org_1".into()), ..Default::default() }));
    }

    #[test]
    fn offers_only_actions_that_open_console_over_https() {
        let url = |u: &str| GoRefusal::decode(Some(&body(json!({ "reason": "ended", "action": { "kind": "renew", "url": u } })))).unwrap().action.map(|a| a.url);
        assert_eq!(url("https://opencode.ai/console/wrk_go/go?comeback=1").as_deref(), Some("https://opencode.ai/console/wrk_go/go?comeback=1"));
        assert_eq!(url("https://dev.opencode.ai/console/wrk_go/go").as_deref(), Some("https://dev.opencode.ai/console/wrk_go/go"));
        assert_eq!(url("https://opencode.ai.example.com/go"), None);
        assert_eq!(url("https://user:pass@opencode.ai/console/wrk_go/go"), None);
        assert_eq!(url("http://opencode.ai/console/wrk_go/go"), None);
        assert_eq!(url("javascript:alert(1)"), None);
    }

    #[test]
    fn ignores_bodies_without_metadata_and_workspace_ids_that_arent_one() {
        assert_eq!(GoRefusal::decode(None), None);
        assert_eq!(GoRefusal::decode(Some("not json")), None);
        assert_eq!(GoRefusal::decode(Some("[]")), None);
        assert_eq!(GoRefusal::decode(Some(&json!({ "error": { "message": "nope" } }).to_string())), None);
        assert_eq!(GoRefusal::decode(Some(&body(json!({ "workspace": "../../evil" })))).unwrap().workspace, None);
        assert_eq!(GoRefusal::decode(Some(&body(json!({ "workspace": "acct 1" })))).unwrap().workspace, None);
    }

    #[test]
    fn go_page_links_the_workspaces_go_page_or_consoles_own() {
        assert_eq!(go_page(Some("wrk_go")), "https://opencode.ai/console/wrk_go/go");
        assert_eq!(go_page(None), "https://opencode.ai/console/go");
        assert_eq!(plan_name(Some("go-plus")), "Go Plus");
        assert_eq!(plan_name(Some("go-teams")), "Go Teams");
        assert_eq!(plan_name(Some("go")), "Go");
        assert_eq!(plan_name(None), "Go");
    }
}
