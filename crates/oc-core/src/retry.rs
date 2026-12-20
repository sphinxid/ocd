//! Retry policy (`core/session/runner/retry.ts`).

use std::time::Duration;

use oc_ai::{AIError, ErrorKind};
use oc_schema::event::SessionEvent;
use oc_schema::types::SessionError;

use crate::bus::Bus;

const RETRY_AFTER_MAX: f64 = 15.0 * 60.0 * 1000.0;
const MAX_TIMEOUT_RETRIES: u32 = 3;
const MAX_RETRIES: u32 = 10;

#[derive(Debug, Clone, Copy)]
pub struct Decision {
    pub attempt: u32,
    pub delay: u64,
}

/// One instance per logical step.
pub struct Policy {
    attempt: u32,
    timeouts: u32,
    recurrences: u32,
    /// The unreachable schedule's own state: when its first step ran and how many steps it took.
    unreachable: Option<(tokio::time::Instant, u32)>,
}

fn is_timeout(e: &AIError) -> bool {
    matches!(&e.kind, ErrorKind::Transport { code: Some(c), .. } if c == "Timeout")
}

// This machine has no network path to the provider: the host name didn't resolve, or there is no route or
// interface. While that lasts every attempt fails before reaching the provider, and the outage behind it (a router
// restart, a dropped VPN, a laptop between networks) usually outlasts the general allowance, so these retry on their
// own budget: exponential from 2s capped at 30s per gap, for up to an hour after the first one. A refused connection
// is left out: something answered, so it is the server's state.
const UNREACHABLE_CODES: &[&str] = &["ENOTFOUND", "EAI_AGAIN", "ENETUNREACH", "EHOSTUNREACH", "ENETDOWN"];
const UNREACHABLE_WINDOW: Duration = Duration::from_secs(60 * 60);
const UNREACHABLE_GAP_MAX: f64 = 30_000.0;

/// `ModelRetry.isUnreachable`: whether the failure says this machine has no network path to the provider's host.
pub fn is_unreachable(error: &AIError) -> bool {
    matches!(&error.kind, ErrorKind::Transport { code: Some(c), .. } if UNREACHABLE_CODES.contains(&c.as_str()))
}

// A certificate failure is permanent until the trust store changes, so another attempt cannot fix it (2.6.4,
// #70010). Upstream matches Bun's codes and messages; ocd's transport reports rustls's `invalid peer certificate`
// (UnknownIssuer, Expired, NotValidForName and the rest), matched too.
static CERTIFICATE_FAILURE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(
        r"(?i)(?:ERR_CERT_|ERR_TLS_CERT_|DEPTH_ZERO_SELF_SIGNED_CERT|SELF_SIGNED_CERT_IN_CHAIN|UNABLE_TO_VERIFY_LEAF_SIGNATURE|UNABLE_TO_GET_ISSUER_CERT|CERT_HAS_EXPIRED|CERT_NOT_YET_VALID|CERT_SIGNATURE_FAILURE|CERT_REVOKED|HOSTNAME_MISMATCH|UNKNOWN_CA|certificate verify failed|self[ -]signed certificate|invalid peer certificate)",
    )
    .unwrap()
});

/// `ModelRetry.isCertificateFailure`: certificate validation that another attempt cannot fix.
pub fn is_certificate_failure(error: &AIError) -> bool {
    match &error.kind {
        ErrorKind::Transport { code, .. } => {
            CERTIFICATE_FAILURE.is_match(&format!("{} {}", code.as_deref().unwrap_or(""), error.message))
        }
        _ => false,
    }
}

impl Default for Policy {
    fn default() -> Self {
        Policy { attempt: 1, timeouts: 0, recurrences: 0, unreachable: None }
    }
}

impl Policy {
    /// `exponential(2s) min spaced(10s)`, jittered ×[0.8,1.2], raised to retry-after, ceil.
    pub fn decide(&mut self, cause: &AIError, retryable: bool) -> Option<Decision> {
        self.decide_raw(cause, retryable).and_then(|(d, retry)| retry.then_some(d))
    }

    /// Like [`Policy::decide`], but also returns a decision when the schedule continues and the
    /// error is not retryable (`retry == false`), for the `session.retry` hook to override.
    /// `None` when the schedule is exhausted.
    pub fn decide_raw(&mut self, cause: &AIError, retryable: bool) -> Option<(Decision, bool)> {
        if is_certificate_failure(cause) {
            return None;
        }
        // Unreachable failures don't spend the general allowance, so a flaky link that also drops streams keeps it.
        let delay = if retryable && is_unreachable(cause) { self.unreachable_step()? } else { self.general_step(cause)? };
        self.attempt += 1;
        if is_timeout(cause) {
            self.timeouts += 1;
        }
        Some((Decision { attempt: self.attempt, delay }, retryable && self.timeouts <= MAX_TIMEOUT_RETRIES))
    }

    /// Exponential from 2s capped at 10s per gap, for 10 retries, jittered, raised to the retry-after.
    fn general_step(&mut self, cause: &AIError) -> Option<u64> {
        if self.recurrences >= MAX_RETRIES {
            return None;
        }
        let base = (2000.0 * 2f64.powi(self.recurrences as i32)).min(10_000.0);
        self.recurrences += 1;
        let jitter: f64 = rand::random_range(0.8..=1.2);
        let mut delay = base * jitter;
        if let Some(after) = cause.retry_after_ms() {
            delay = delay.max(after.min(RETRY_AFTER_MAX));
        }
        Some(delay.ceil() as u64)
    }

    /// Exponential from 2s capped at 30s per gap, during an hour from its first step, jittered and capped again
    /// (jitter scales the capped gap by up to 1.2).
    fn unreachable_step(&mut self) -> Option<u64> {
        let now = tokio::time::Instant::now();
        let (start, steps) = self.unreachable.get_or_insert((now, 0));
        if now.duration_since(*start) > UNREACHABLE_WINDOW {
            return None;
        }
        let base = (2000.0 * 2f64.powi(*steps as i32)).min(UNREACHABLE_GAP_MAX);
        *steps += 1;
        let jitter: f64 = rand::random_range(0.8..=1.2);
        Some((base * jitter).ceil().min(UNREACHABLE_GAP_MAX) as u64)
    }
}

/// `ModelRetry.retry`: retries a buffered model call (session generate, `Generate.text`) from scratch under
/// the shared policy; failed attempts never contribute to its output.
pub async fn buffered<T, F, Fut>(mut call: F) -> Result<T, AIError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, AIError>>,
{
    let mut policy = Policy::default();
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(cause) => {
                let Some(decision) = policy.decide(&cause, cause.is_retryable()) else { return Err(cause) };
                tokio::time::sleep(Duration::from_millis(decision.delay)).await;
            }
        }
    }
}

/// One-shot generations can be billed per attempt, so they retry at most this many times.
const ONE_SHOT_RETRIES: u32 = 3;
const NOT_SENT_CODES: &[&str] = &["ECONNREFUSED", "ENOTFOUND", "EAI_AGAIN"];

/// `notRun`: whether the provider clearly did not run the call (`x-should-retry` on a failed response decides when present).
pub fn not_run(error: &AIError) -> bool {
    // A content filter refusal is never retried, whatever the response says (2.6.4, #69774).
    if matches!(error.kind, ErrorKind::ContentPolicy) {
        return false;
    }
    if let Some(hint) = error.retry_hint() {
        return hint;
    }
    match &error.kind {
        ErrorKind::RateLimit { .. } => true,
        ErrorKind::ProviderInternal { .. } => matches!(error.http.as_ref().map(|h| h.status), Some(503 | 529)),
        ErrorKind::Transport { delivery, code, .. } => {
            // Only codes that fail before a connection exists (oc-ai reports Bun's codes for reqwest's connect
            // errors): a dropped interface or route can also fail a response already being read.
            delivery.as_deref() == Some("not-sent") || code.as_deref().is_some_and(|c| NOT_SENT_CODES.contains(&c))
        }
        _ => false,
    }
}

/// `ModelRetry.retryOneShot`: retries a one-shot call (stateless text, images, decisions) only when the provider
/// clearly didn't run it (rate limits, overload, unreachable hosts), at most three times, with the shared
/// backoff and retry-after handling.
pub async fn one_shot<T, F, Fut>(mut call: F) -> Result<T, AIError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, AIError>>,
{
    let mut policy = Policy::default();
    let mut retries = 0;
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(cause) => {
                let Some(decision) = policy.decide(&cause, not_run(&cause)) else { return Err(cause) };
                if retries >= ONE_SHOT_RETRIES {
                    return Err(cause);
                }
                retries += 1;
                tokio::time::sleep(Duration::from_millis(decision.delay)).await;
            }
        }
    }
}

/// Publish `session.retry.scheduled` and sleep until `at`, or until the execution is interrupted (the
/// caller checks `cancel` afterwards; upstream interrupts the sleeping fiber).
pub async fn wait(
    bus: &Bus,
    session: &str,
    assistant: &str,
    d: Decision,
    error: SessionError,
    cancel: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let scheduled = oc_schema::id::now_ms();
    bus.commit_one(SessionEvent::RetryScheduled {
        session_id: session.into(),
        assistant_message_id: assistant.into(),
        attempt: d.attempt,
        at: scheduled + d.delay,
        error,
    })?;
    let remaining = (scheduled + d.delay).saturating_sub(oc_schema::id::now_ms());
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(remaining)) => {}
        _ = cancel.cancelled() => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // generate.test.ts: a buffered generation that fails retryably is regenerated from scratch with the same
    // request; one that cannot be retried fails after a single attempt.
    #[tokio::test]
    async fn buffered_generations_retry() {
        let calls = AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let out = buffered(|| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 { Err(AIError::new(ErrorKind::ProviderInternal { retry_after_ms: None }, "busy")) } else { Ok("Fresh answer") }
            }
        })
        .await;
        assert_eq!(out.unwrap(), "Fresh answer");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The first gap is 2s with ±20% jitter.
        assert!(started.elapsed() >= Duration::from_millis(1_600));

        let calls = AtomicUsize::new(0);
        let out: Result<(), AIError> = buffered(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(AIError::new(ErrorKind::Authentication, "bad key")) }
        })
        .await;
        assert_eq!(out.unwrap_err().message, "bad key");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn http_error(kind: ErrorKind, status: u16, headers: &[(&str, &str)]) -> AIError {
        let mut e = AIError::new(kind, "failed");
        e.http = Some(oc_ai::error::HttpContext {
            url: "http://x".into(),
            status,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        });
        e
    }

    fn transport(delivery: Option<&str>, code: Option<&str>) -> AIError {
        AIError::new(
            ErrorKind::Transport {
                transport: oc_ai::error::TransportType::Http,
                operation: oc_ai::error::TransportOperation::Request,
                code: code.map(Into::into),
                url: None,
                phase: None,
                delivery: delivery.map(Into::into),
                recovery: None,
            },
            "transport",
        )
    }

    // model-retry.test.ts: one-shot calls retry only failures the provider never ran.
    #[test]
    fn one_shot_retries_only_calls_the_provider_did_not_run() {
        let internal = || ErrorKind::ProviderInternal { retry_after_ms: None };
        assert!(not_run(&AIError::new(ErrorKind::RateLimit { retry_after_ms: None, rate_limit: None }, "slow down")));
        assert!(not_run(&http_error(internal(), 503, &[])));
        assert!(not_run(&http_error(internal(), 529, &[])));
        assert!(!not_run(&http_error(internal(), 500, &[])));
        assert!(not_run(&transport(Some("not-sent"), None)));
        assert!(not_run(&transport(None, Some("ECONNREFUSED"))));
        assert!(not_run(&transport(None, Some("EAI_AGAIN"))));
        assert!(!not_run(&transport(Some("accepted"), Some("ECONNRESET"))));
        // A dropped interface or route can also fail a response already being read, so it may have run.
        assert!(!not_run(&transport(None, Some("ENETDOWN"))));
        assert!(!not_run(&transport(None, Some("ENETUNREACH"))));
        let mut tls = transport(None, Some("ConnectionError"));
        tls.message = "error sending request: invalid peer certificate: UnknownIssuer".into();
        assert!(!not_run(&tls));
        assert!(!not_run(&AIError::new(ErrorKind::Authentication, "bad key")));
        // `x-should-retry` decides when present.
        assert!(!not_run(&http_error(ErrorKind::RateLimit { retry_after_ms: None, rate_limit: None }, 429, &[("x-should-retry", "false")])));
        assert!(not_run(&http_error(internal(), 500, &[("x-should-retry", "true")])));
        // A stream cut off after a successful response that said to retry is not replayed.
        let mut cut_off = transport(None, Some("ECONNRESET"));
        cut_off.http = Some(oc_ai::error::HttpContext {
            url: "https://example.com".into(),
            status: 200,
            headers: [("x-should-retry".to_string(), "true".to_string())].into_iter().collect(),
        });
        assert!(!not_run(&cut_off));
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_gives_up_after_three_retries() {
        let calls = AtomicUsize::new(0);
        let out: Result<(), AIError> = one_shot(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(AIError::new(ErrorKind::RateLimit { retry_after_ms: None, rate_limit: None }, "slow down")) }
        })
        .await;
        assert_eq!(out.unwrap_err().message, "slow down");
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let calls = AtomicUsize::new(0);
        let out: Result<(), AIError> = one_shot(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(http_error(ErrorKind::ProviderInternal { retry_after_ms: None }, 500, &[])) }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn timeouts_retry_at_most_three_times() {
        let timeout = AIError::new(
            ErrorKind::Transport {
                transport: oc_ai::error::TransportType::Http,
                operation: oc_ai::error::TransportOperation::Request,
                code: Some("Timeout".into()),
                url: None,
                phase: None,
                delivery: None,
                recovery: None,
            },
            "timed out",
        );
        let mut policy = Policy::default();
        let retries: Vec<bool> = (0..5).map(|_| policy.decide(&timeout, true).is_some()).collect();
        assert_eq!(retries, vec![true, true, true, false, false]);
        // At most ten retries in all.
        let mut policy = Policy::default();
        let busy = AIError::new(ErrorKind::ProviderInternal { retry_after_ms: Some(60_000.0) }, "busy");
        let decisions: Vec<_> = std::iter::from_fn(|| policy.decide(&busy, true)).take(20).collect();
        assert_eq!(decisions.len(), 10);
        // Retry-After raises the delay.
        assert!(decisions.iter().all(|d| d.delay >= 60_000));
    }
}

#[cfg(test)]
mod unreachable_tests {
    use super::*;

    fn dns_failure() -> AIError {
        AIError::transport(
            oc_ai::error::TransportOperation::Request,
            "getaddrinfo ENOTFOUND opencode.ai",
            Some("ENOTFOUND"),
            Some("https://opencode.ai/zen/v1/responses"),
        )
    }

    fn refused() -> AIError {
        AIError::transport(oc_ai::error::TransportOperation::Request, "Unable to connect", Some("ECONNREFUSED"), None)
    }

    fn internal() -> AIError {
        AIError::new(ErrorKind::ProviderInternal { retry_after_ms: None }, "busy")
    }

    // session-runner-retry.test.ts "keeps retrying an unreachable host for an hour with gaps of at most 30 seconds".
    #[tokio::test(start_paused = true)]
    async fn unreachable_hosts_retry_for_an_hour() {
        let mut policy = Policy::default();
        let started = tokio::time::Instant::now();
        let mut delays = vec![];
        while let Some(decision) = policy.decide(&dns_failure(), true) {
            delays.push(decision.delay);
            tokio::time::advance(Duration::from_millis(decision.delay)).await;
        }
        let waited = started.elapsed();
        assert!(delays.len() > 100, "{}", delays.len());
        assert!(delays.iter().all(|d| *d <= 30_000));
        assert!(waited >= UNREACHABLE_WINDOW && waited <= UNREACHABLE_WINDOW + Duration::from_secs(30), "{waited:?}");
    }

    // "keeps a refused connection on the general allowance" and "doesn't spend the general allowance on an
    // unreachable host".
    #[test]
    fn unreachable_failures_keep_the_general_allowance() {
        assert!(!is_unreachable(&refused()));
        let mut policy = Policy::default();
        let refusals: Vec<bool> = (0..11).map(|_| policy.decide(&refused(), true).is_some()).collect();
        assert_eq!(refusals, [vec![true; 10], vec![false]].concat());
        let mut policy = Policy::default();
        for _ in 0..20 {
            assert!(policy.decide(&dns_failure(), true).is_some());
        }
        let internal: Vec<bool> = (0..11).map(|_| policy.decide(&internal(), true).is_some()).collect();
        assert_eq!(internal, [vec![true; 10], vec![false]].concat());
    }

    // session-runner-retry.test.ts (2.6.4, #70010): "doesn't retry a certificate failure even when the transport marks
    // it retryable".
    #[test]
    fn certificate_failures_are_not_retried() {
        let certificate = AIError::transport(
            oc_ai::error::TransportOperation::Request,
            "DEPTH_ZERO_SELF_SIGNED_CERT: self signed certificate",
            Some("DEPTH_ZERO_SELF_SIGNED_CERT"),
            None,
        );
        assert!(certificate.is_retryable());
        assert!(is_certificate_failure(&certificate));
        assert!(Policy::default().decide(&certificate, true).is_none());
        assert!(Policy::default().decide_raw(&certificate, true).is_none());
        // ocd's own transport reports rustls's wording.
        let rustls = AIError::transport(
            oc_ai::error::TransportOperation::Request,
            "error sending request: invalid peer certificate: UnknownIssuer",
            Some("ConnectionError"),
            None,
        );
        assert!(is_certificate_failure(&rustls));
        assert!(Policy::default().decide(&rustls, true).is_none());
        assert!(!is_certificate_failure(&refused()));
        assert!(Policy::default().decide(&refused(), true).is_some());
        // Only a network failure counts.
        assert!(!is_certificate_failure(&AIError::new(ErrorKind::ProviderInternal { retry_after_ms: None }, "self signed certificate")));
    }

    // model-retry.ts (2.6.4, #69774): a content filter refusal is never replayed, even when the response says to.
    #[test]
    fn content_filter_refusals_are_never_one_shot_retried() {
        let mut e = AIError::new(ErrorKind::ContentPolicy, "blocked");
        e.http = Some(oc_ai::error::HttpContext {
            url: "http://x".into(),
            status: 400,
            headers: [("x-should-retry".to_string(), "true".to_string())].into_iter().collect(),
        });
        assert!(!not_run(&e));
    }

    // "doesn't replay a call whose response was cut off by the network going down".
    #[tokio::test(start_paused = true)]
    async fn one_shot_calls_cut_off_by_the_network_are_not_replayed() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cut_off = AIError::transport(oc_ai::error::TransportOperation::Read, "Network is down", Some("ENETDOWN"), None);
        let out: Result<(), AIError> = one_shot(|| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let cut_off = cut_off.clone();
            async move { Err(cut_off) }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // toSessionError "names the network when the provider's host can't be reached".
    #[test]
    fn unreachable_session_errors_name_the_network() {
        let error = crate::errors::from_ai(&dns_failure());
        assert_eq!((error.kind.as_str(), error.message.as_str()), ("provider.transport", "Can't reach opencode.ai. Check the network connection. (getaddrinfo ENOTFOUND opencode.ai)"));
        let error = crate::errors::from_ai(&refused());
        assert_eq!((error.kind.as_str(), error.message.as_str()), ("provider.transport", "Unable to connect"));
        // Without a URL, "the provider".
        let bare = AIError::transport(oc_ai::error::TransportOperation::Request, "x", Some("EAI_AGAIN"), None);
        assert_eq!(crate::errors::from_ai(&bare).message, "Can't reach the provider. Check the network connection. (x)");
    }
}
