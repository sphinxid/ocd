//! `toSessionError` for provider errors (`core/session/to-session-error.ts`).

use oc_ai::{AIError, ErrorKind};
use oc_schema::types::{ErrorResponse, SessionError};
use once_cell::sync::Lazy;
use regex::Regex;

const TOKEN_SHARING: &[(&str, &str)] = &[
    ("subscription_sharing_user_not_eligible", "ChatGPT token sharing isn't available for this account. Connect with an API key or choose another provider."),
    ("subscription_sharing_usage_limit_exceeded", "ChatGPT usage limit reached. Check ChatGPT Settings → Usage for details."),
    (
        "subscription_sharing_workplace_individual_usage_limit_exceeded",
        "You've reached the usage limit your ChatGPT workspace admin set for you. Ask them to raise it in the OpenAI Admin Console.",
    ),
    ("subscription_sharing_usage_unavailable", "ChatGPT usage can't be checked right now. Try again later."),
    ("subscription_sharing_unsupported_capability", "This request uses a feature ChatGPT token sharing doesn't support. Remove the unsupported feature and try again."),
    ("subscription_sharing_route_not_supported", "ChatGPT token sharing doesn't support this API route. Check the configured endpoint and HTTP method."),
    ("subscription_sharing_invalid_user", "This ChatGPT connection is no longer valid. Reconnect to ChatGPT."),
    ("subscription_sharing_user_unavailable", "Your ChatGPT account is temporarily unavailable. Try again later."),
    ("chatpass_v2_scope_not_authorized", "This ChatGPT connection isn't authorized for this request. Reconnect to ChatGPT or choose another connection."),
    ("chatpass_v2_invalid_authorization_context", "This ChatGPT connection isn't authorized for this request. Reconnect to ChatGPT or choose another connection."),
];

pub fn from_ai(e: &AIError) -> SessionError {
    let kind = match &e.kind {
        ErrorKind::RateLimit { .. } => "provider.rate-limit",
        ErrorKind::Authentication => "provider.auth",
        ErrorKind::QuotaExceeded { .. } => "provider.quota",
        ErrorKind::ContentPolicy => "provider.content-filter",
        ErrorKind::Transport { .. } => "provider.transport",
        ErrorKind::ProviderInternal { .. } => "provider.internal",
        ErrorKind::InvalidProviderOutput { .. } => "provider.invalid-output",
        ErrorKind::InvalidRequest { .. } => "provider.invalid-request",
        ErrorKind::UnsupportedOperation { .. } => "provider.unsupported-operation",
        ErrorKind::NoRoute { .. } => "provider.no-route",
        ErrorKind::UnknownProvider => "provider.unknown",
        ErrorKind::Timeout { .. } => "provider.timeout",
        // Only media job results fail this way, and sessions don't read them.
        ErrorKind::JobIncomplete { .. } => "provider.invalid-request",
    };
    let message = e
        .body
        .as_deref()
        .and_then(|b| TOKEN_SHARING.iter().find(|(code, _)| b.contains(code)).map(|(_, m)| m.to_string()))
        .unwrap_or_else(|| e.message.clone());
    // A certificate failure suggests the background service started before the trust store changed (2.6.4, #70010),
    // with ocd's own commands.
    let message = if crate::retry::is_certificate_failure(e) { message + CERTIFICATE_HINT } else { message };
    let retry_after_ms = match &e.kind {
        ErrorKind::RateLimit { retry_after_ms, .. }
        | ErrorKind::QuotaExceeded { retry_after_ms }
        | ErrorKind::ProviderInternal { retry_after_ms } => {
            retry_after_ms.filter(|ms| ms.is_finite() && *ms >= 0.0).map(|ms| ms.ceil() as u64)
        }
        _ => None,
    };
    let error = SessionError {
        kind: kind.into(),
        message,
        status: e.http.as_ref().map(|h| h.status),
        response: e.body.clone().map(|body| ErrorResponse { body }),
        retry_after_ms,
    };
    let body = e.body.as_deref().unwrap_or_default();
    // OpenCode Console refuses a lapsed, paused or ended Go subscription with 403 and says why in its metadata, so it
    // reads as Go's standing, not as a credential to replace (2.4.6, #68522).
    if matches!(e.kind, ErrorKind::Authentication)
        && !body.contains("subscription_sharing_usage_limit_exceeded")
        && !body.contains("subscription_sharing_workplace_individual_usage_limit_exceeded")
        && e.http.as_ref().is_some_and(|h| h.status == 403)
        && GoRefusal::decode(e.body.as_deref()).is_some_and(|r| r.reason.is_some() && r.workspace.is_some())
    {
        return SessionError { kind: "provider.go-access".into(), ..error };
    }
    // ChatGPT's usage limit arrives in HTTP and stream errors alike, whatever their reason, so its code decides the type.
    if body.contains("subscription_sharing_usage_limit_exceeded") {
        return SessionError { kind: "provider.chatgpt-limit".into(), ..error };
    }
    if body.contains("subscription_sharing_workplace_individual_usage_limit_exceeded") {
        return SessionError { kind: "provider.chatgpt-workspace-limit".into(), ..error };
    }
    // Names the network as the problem, so a DNS outage doesn't read like a broken model or provider.
    if let ErrorKind::Transport { url, .. } = &e.kind
        && crate::retry::is_unreachable(e)
    {
        let host = url.as_deref().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(String::from)).filter(|h| !h.is_empty());
        let host = host.as_deref().unwrap_or("the provider");
        return SessionError { message: format!("Can't reach {host}. Check the network connection. ({})", e.message), ..error };
    }
    if !matches!(e.kind, ErrorKind::QuotaExceeded { .. }) {
        return error;
    }
    // Console says the workspace has Go when its free limit refuses a client still on a free model. The refusal is
    // about which model is selected, not Go's standing, so it gets its own type and a step the client can offer (2.6.4,
    // #69823).
    if body.contains("FreeLimitGoActiveError") {
        return SessionError { kind: "provider.go-active".into(), message: GO_ACTIVE_MESSAGE.into(), ..error };
    }
    // The OpenCode free tier's quota error asks the user to connect a provider or subscribe.
    if body.contains("FreeUsageLimitError") {
        return SessionError { kind: "provider.free-limit".into(), message: FREE_USAGE_LIMIT_MESSAGE.into(), ..error };
    }
    // OpenCode Console names what a refusing budget covers, in its envelope's metadata or, for Google
    // clients, ErrorInfo.
    if body.contains("BudgetLimitError") {
        static COVERAGE_MODELS: Lazy<Regex> = Lazy::new(|| Regex::new(r#""coverage"\s*:\s*"models""#).unwrap());
        return if COVERAGE_MODELS.is_match(body) {
            SessionError { kind: "provider.model-budget-limit".into(), message: MODEL_BUDGET_LIMIT_MESSAGE.into(), ..error }
        } else {
            SessionError { kind: "provider.budget-limit".into(), message: BUDGET_LIMIT_MESSAGE.into(), ..error }
        };
    }
    // OpenCode Console names the Go limit that refused the request (5 hour, weekly or monthly) in its envelope's
    // metadata.
    if body.contains("GoUsageLimitError") {
        static LIMIT_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r#""limitName"\s*:\s*"([^"]+)""#).unwrap());
        let name = LIMIT_NAME.captures(body).map(|c| format!("{} ", &c[1])).unwrap_or_default();
        return SessionError {
            kind: "provider.go-limit".into(),
            message: format!(
                "OpenCode Go {name}usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going."
            ),
            ..error
        };
    }
    error
}

const CERTIFICATE_HINT: &str = "\n\nIf this certificate is trusted elsewhere, the ocd background service may have started before it changed. Set the CA with `ocd service set env NODE_EXTRA_CA_CERTS <pem>`, then run `ocd service restart`.";
const FREE_USAGE_LIMIT_MESSAGE: &str =
    "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.";
const GO_ACTIVE_MESSAGE: &str = "OpenCode Go is active. Switch to an OpenCode Go model to keep going.";
const BUDGET_LIMIT_MESSAGE: &str = "Workspace usage limit reached. Model use is paused until the limit resets.";
const MODEL_BUDGET_LIMIT_MESSAGE: &str = "You've reached the spend limit for this model. Switch models to keep going.";

/// `GoRefusal.decode`: what OpenCode Console's Go refusal says in its envelope's top-level `metadata`. 2.6.4 reads
/// every field (when Go resumes, the window, plan and funding source, Console's offered steps), shared with the TUI's
/// Go notices.
pub use oc_util::go_refusal::GoRefusal;

/// Generic fallback (`{type:"unknown", message}`).
pub fn unknown(e: &anyhow::Error) -> SessionError {
    if let Some(ai) = e.downcast_ref::<AIError>() {
        return from_ai(ai);
    }
    if let Some(step) = e.downcast_ref::<StepFailed>() {
        return step.0.clone();
    }
    SessionError::new("unknown", e.to_string())
}

/// `StepFailedError`
#[derive(Debug, Clone, thiserror::Error)]
#[error("{}", .0.message)]
pub struct StepFailed(pub SessionError);

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use serde_json::json;

    fn ai(kind: ErrorKind, message: &str) -> AIError {
        AIError::new(kind, message)
    }

    // session-error.test.ts (2.6.4, #70010): "points a certificate failure at the background service trust store", with
    // ocd's commands.
    #[test]
    fn certificate_failures_point_at_the_service_trust_store() {
        let network = |message: &str, code: Option<&str>| {
            AIError::transport(oc_ai::error::TransportOperation::Request, message, code, None)
        };
        let message = from_ai(&network("DEPTH_ZERO_SELF_SIGNED_CERT: self signed certificate", Some("DEPTH_ZERO_SELF_SIGNED_CERT"))).message;
        assert!(message.starts_with("DEPTH_ZERO_SELF_SIGNED_CERT: self signed certificate\n\nIf this certificate"), "{message}");
        assert!(message.contains("`ocd service set env NODE_EXTRA_CA_CERTS <pem>`"), "{message}");
        assert!(message.contains("ocd service restart"), "{message}");
        assert!(from_ai(&network("self signed certificate in certificate chain", None)).message.contains("ocd service restart"));
        assert!(from_ai(&network("error sending request: invalid peer certificate: Expired", Some("ConnectionError"))).message.contains("ocd service restart"));
        assert!(!from_ai(&network("ECONNRESET", Some("ECONNRESET"))).message.contains("ocd service restart"));
    }

    // session-error.test.ts: provider session errors carry `retryAfterMs` when the AI error has it.
    #[test]
    fn retry_after_on_provider_errors() {
        let json = |e: SessionError| serde_json::to_value(e).unwrap();
        assert_eq!(
            json(from_ai(&ai(ErrorKind::RateLimit { retry_after_ms: Some(123.0), rate_limit: None }, "rate"))),
            json!({"type": "provider.rate-limit", "message": "rate", "retryAfterMs": 123})
        );
        assert_eq!(
            json(from_ai(&ai(ErrorKind::QuotaExceeded { retry_after_ms: Some(456.0) }, "quota"))),
            json!({"type": "provider.quota", "message": "quota", "retryAfterMs": 456})
        );
        assert_eq!(
            json(from_ai(&ai(ErrorKind::ProviderInternal { retry_after_ms: Some(789.0) }, "internal"))),
            json!({"type": "provider.internal", "message": "internal", "retryAfterMs": 789})
        );
        assert_eq!(json(from_ai(&ai(ErrorKind::Authentication, "auth"))), json!({"type": "provider.auth", "message": "auth"}));
    }

    // "separates the free usage limit from paid rate limits, Go quota, and other providers' 429s"
    #[test]
    fn free_usage_limit() {
        let fail = |url: &str, body: serde_json::Value, retry_after: &str| {
            let mut headers = IndexMap::new();
            headers.insert("retry-after".to_string(), retry_after.to_string());
            oc_ai::error::http_failure(
                "Rate limit exceeded. Please try again later.".into(),
                Some(url),
                Some(429),
                &headers,
                Some(body.to_string()),
            )
        };
        let free_body = json!({"type": "error", "error": {"type": "FreeUsageLimitError", "message": "Rate limit exceeded. Please try again later."}});
        let free = fail("https://opencode.ai/inference/openai/v1/chat/completions", free_body.clone(), "3600");
        assert!(!free.is_retryable());
        assert_eq!(
            serde_json::to_value(from_ai(&free)).unwrap(),
            json!({
                "type": "provider.free-limit",
                "message": "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.",
                "status": 429,
                "response": {"body": free_body.to_string()},
                "retryAfterMs": 3_600_000,
            })
        );
        let paid = fail(
            "https://opencode.ai/inference/openai/v1/chat/completions",
            json!({"error": {"type": "server_error", "message": "Upstream request failed: Rate limit exceeded."}}),
            "45",
        );
        assert!(paid.is_retryable());
        let e = from_ai(&paid);
        assert_eq!((e.kind.as_str(), e.retry_after_ms), ("provider.rate-limit", Some(45_000)));
        let go_body = json!({
            "type": "error",
            "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"},
            "metadata": {"workspace": "wrk_go_limit", "limitName": "5 hour"},
        });
        let go = fail("https://opencode.ai/inference/go/openai/v1/chat/completions", go_body.clone(), "120");
        assert!(!go.is_retryable());
        assert_eq!(
            serde_json::to_value(from_ai(&go)).unwrap(),
            json!({
                "type": "provider.go-limit",
                "message": "OpenCode Go 5 hour usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
                "status": 429,
                "response": {"body": go_body.to_string()},
                "retryAfterMs": 120_000,
            })
        );
        let unnamed = fail(
            "https://opencode.ai/inference/go/openai/v1/chat/completions",
            json!({"type": "error", "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"}}),
            "120",
        );
        assert_eq!(
            from_ai(&unnamed).message,
            "OpenCode Go usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going."
        );
        let credit = oc_ai::error::http_failure(
            "Credit limit exceeded.".into(),
            Some("https://opencode.ai/inference/openai/v1/chat/completions"),
            Some(402),
            &IndexMap::new(),
            Some(json!({"type": "error", "error": {"type": "CreditLimitExceeded", "message": "Credit limit exceeded."}}).to_string()),
        );
        assert_eq!(from_ai(&credit).kind, "provider.quota");
        let other = fail(
            "https://api.openai.com/v1/chat/completions",
            json!({"error": {"type": "rate_limit_error", "message": "Too many requests"}}),
            "10",
        );
        assert!(other.is_retryable());
        let e = from_ai(&other);
        assert_eq!((e.kind.as_str(), e.retry_after_ms), ("provider.rate-limit", Some(10_000)));
    }

    // "tells a budget on the requested model from one pausing all model use"
    #[test]
    fn budget_limits() {
        let refuse = |body: &serde_json::Value| {
            oc_ai::error::http_failure(
                "A budget policy for this model has been reached.".into(),
                Some("https://opencode.ai/inference/openai/v1/chat/completions"),
                Some(429),
                &IndexMap::new(),
                Some(body.to_string()),
            )
        };
        let model_body = json!({
            "type": "error",
            "error": {"type": "BudgetLimitError", "message": "A budget policy for this model has been reached."},
            "metadata": {"coverage": "models", "resetsAt": "2026-11-01T00:00:00.000Z"},
        });
        let model = refuse(&model_body);
        assert!(!model.is_retryable());
        assert_eq!(
            serde_json::to_value(from_ai(&model)).unwrap(),
            json!({
                "type": "provider.model-budget-limit",
                "message": "You've reached the spend limit for this model. Switch models to keep going.",
                "status": 429,
                "response": {"body": model_body.to_string()},
            })
        );
        // Google clients get Google's envelope, with the same metadata in its ErrorInfo.
        let all = refuse(&json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "Policy budget exceeded",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "BudgetLimitError",
                    "domain": "opencode.ai",
                    "metadata": {"coverage": "all", "resetsAt": "2026-11-01T00:00:00.000Z"},
                }],
            }
        }));
        assert!(!all.is_retryable());
        let e = from_ai(&all);
        assert_eq!(e.kind, "provider.budget-limit");
        assert_eq!(e.message, "Workspace usage limit reached. Model use is paused until the limit resets.");
    }

    // 2.6.4 (#69823): Console's free limit naming the workspace's Go is its own type, never retried.
    #[test]
    fn go_active_refusals() {
        let body = json!({
            "type": "error",
            "error": {
                "type": "FreeLimitGoActiveError",
                "message": "Free usage limit reached. This workspace has OpenCode Go: switch to an OpenCode Go model to keep going.",
            },
            "metadata": {"workspace": "wrk_go_active", "reason": "go_active"},
        });
        let headers: IndexMap<String, String> = [("retry-after".to_string(), "3600".to_string()), ("x-should-retry".to_string(), "true".to_string())].into_iter().collect();
        let go_active = oc_ai::error::http_failure(
            "Free usage limit reached.".into(),
            Some("https://opencode.ai/inference/openai/v1/chat/completions"),
            Some(429),
            &headers,
            Some(body.to_string()),
        );
        // A sampled retry hint never makes a Go-active refusal retryable: switching models is the fix.
        assert!(!go_active.is_retryable());
        let e = serde_json::to_value(from_ai(&go_active)).unwrap();
        assert_eq!(e["type"], "provider.go-active");
        assert_eq!(e["message"], "OpenCode Go is active. Switch to an OpenCode Go model to keep going.");
        assert_eq!(e["status"], 429);
        assert_eq!(e["response"], json!({"body": body.to_string()}));
        assert_eq!(e["retryAfterMs"], 3_600_000);
    }

    // "types the ChatGPT usage limit whichever way the failure arrives"
    #[test]
    fn chatgpt_limit() {
        let body = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "Limit"}}).to_string();
        for kind in [ErrorKind::RateLimit { retry_after_ms: None, rate_limit: None }, ErrorKind::UnknownProvider] {
            let mut error = AIError::new(kind, "Request failed");
            error.body = Some(body.clone());
            assert_eq!(
                serde_json::to_value(from_ai(&error)).unwrap(),
                json!({
                    "type": "provider.chatgpt-limit",
                    "message": "ChatGPT usage limit reached. Check ChatGPT Settings → Usage for details.",
                    "response": {"body": body},
                })
            );
        }
    }

    // "types the ChatGPT workspace usage limit" (2.4.1) and "explains ChatGPT token-sharing failures".
    #[test]
    fn workspace_individual_limit() {
        let mut error = AIError::new(ErrorKind::RateLimit { retry_after_ms: None, rate_limit: None }, "Too many requests");
        error.body = Some(json!({"error": {"code": "subscription_sharing_workplace_individual_usage_limit_exceeded", "message": "Limit"}}).to_string());
        let e = from_ai(&error);
        assert_eq!(e.kind, "provider.chatgpt-workspace-limit");
        assert!(e.message.contains("workspace admin"));
        assert_eq!(e.message, "You've reached the usage limit your ChatGPT workspace admin set for you. Ask them to raise it in the OpenAI Admin Console.");
        assert!(oc_ai::catalog::openai::token_sharing_forbids_retry(error.body.as_deref()));
    }

    // 2.4.6 (#68522): "types OpenCode Go's refusals for its subscription's standing apart from bad credentials"
    #[test]
    fn go_access_refusals() {
        let message = "An active OpenCode Go subscription is required to use OpenCode Go models.";
        let refuse = |body: &serde_json::Value| {
            from_ai(&oc_ai::error::http_failure(
                message.into(),
                Some("https://opencode.ai/zen/go/v1/chat/completions"),
                Some(403),
                &IndexMap::new(),
                Some(body.to_string()),
            ))
        };
        let metadata = json!({
            "workspace": "wrk_go",
            "reason": "ended",
            "action": {"kind": "renew", "url": "https://opencode.ai/console/wrk_go/go?comeback=1"},
        });
        let openai = json!({"error": {"type": "permission_error", "message": message}, "metadata": metadata});
        assert_eq!(
            serde_json::to_value(refuse(&openai)).unwrap(),
            json!({"type": "provider.go-access", "message": message, "status": 403, "response": {"body": openai.to_string()}})
        );
        let anthropic = json!({"type": "error", "error": {"type": "permission_error", "message": message}, "metadata": metadata});
        assert_eq!(refuse(&anthropic).kind, "provider.go-access");
        let google = json!({"error": {"code": 403, "status": "UNKNOWN", "message": message}, "metadata": metadata});
        assert_eq!(refuse(&google).kind, "provider.go-access");
        // A Go Teams caller mismatch carries no standing, and any other 403 stays a credential problem.
        assert_eq!(refuse(&json!({"error": {"type": "permission_error", "message": message}})).kind, "provider.auth");
        let no_reason = json!({"error": {"type": "permission_error", "message": message}, "metadata": {"workspace": "wrk_go"}});
        assert_eq!(refuse(&no_reason).kind, "provider.auth");
        // A generic third-party 403 with metadata.reason but no Console workspace ID stays an auth error.
        let no_workspace = json!({"error": {"type": "permission_error", "message": message}, "metadata": {"reason": "ended"}});
        assert_eq!(refuse(&no_workspace).kind, "provider.auth");
        // A field of the wrong shape is absent; the others still count.
        assert_eq!(
            GoRefusal::decode(Some(&json!({"metadata": {"workspace": "org_1", "reason": 3}}).to_string())),
            Some(GoRefusal { workspace: Some("org_1".into()), reason: None, ..Default::default() })
        );
        assert_eq!(GoRefusal::decode(Some(&json!({"metadata": {"workspace": "acct 1", "reason": "paused"}}).to_string())).unwrap().workspace, None);
        assert_eq!(GoRefusal::decode(Some("[]")), None);
    }
}
