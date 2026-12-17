//! The built-in Google AI plan plugin's session hooks (`core/src/plugin/provider/google-ai-plan.ts`), for requests of
//! the `google-ai-plan` provider. The sign-in itself is `oc_ai::credentials::flows::google_ai_plan`, the provider and
//! its default model `oc_ai::catalog::google_ai_plan`.
//!
//! * `http.request`: the per-user quota endpoint with a bearer token and a plain `opencode/<version>` User-Agent.
//! * `http.response`: Google's plan, allowance and burst errors in Google's copy (only 400, 402, 403 and 429 are
//!   read, so successful streams pass through).
//! * `retry`: a 503 or 504 that would be retried gets Google's two retries, 2s then 4s; a 401 on the first attempt
//!   refreshes the token and replays the request at once.

use std::collections::HashMap;
use std::sync::Arc;

use oc_ai::credentials::flows::google_ai_plan::{self as plan, INTEGRATION_ID, METHOD_ID};
use oc_ai::credentials::{ConnectionInfo, CredentialValue, Integrations};
use parking_lot::Mutex;
use serde_json::{Value, json};

pub use plan::{PLUGIN_ID, PROVIDER_ID};

/// Each location's integration registry, where the 401 hook finds and refreshes the sign-in.
#[derive(Default)]
pub struct GoogleAiPlan {
    integrations: Mutex<HashMap<String, Arc<Integrations>>>,
}

impl GoogleAiPlan {
    pub fn register(&self, key: &str, integrations: Arc<Integrations>) {
        self.integrations.lock().insert(key.to_string(), integrations);
    }

    pub fn remove(&self, key: &str) {
        self.integrations.lock().remove(key);
    }

    /// The plugin's `retry` hooks, in registration order: the decision they leave.
    pub async fn retry(&self, key: &str, status: Option<u16>, attempt: u32, decision: Value) -> Value {
        let decision = plan::transient_retry(status, attempt, &decision).unwrap_or(decision);
        // Google's guidance: on a 401, refresh the access token and replay the request once.
        if status == Some(401) && attempt == 2 && self.refresh(key).await {
            return json!({ "retry": true, "delay": 0 });
        }
        decision
    }

    /// Refreshes the active plan sign-in whose access token Google just rejected; false when there is none or the
    /// refresh failed.
    async fn refresh(&self, key: &str) -> bool {
        let Some(integrations) = self.integrations.lock().get(key).cloned() else { return false };
        let Some(ConnectionInfo::Credential { id, .. }) = integrations.active(INTEGRATION_ID).await.ok().flatten() else { return false };
        let Some(current) = integrations.store().get(&id).await.ok().flatten() else { return false };
        let CredentialValue::Oauth { method_id, access: rejected, .. } = &current.value else { return false };
        if method_id != METHOD_ID {
            return false;
        }
        let rejected = rejected.clone();
        let stale: oc_ai::credentials::integration::Stale = Arc::new(move |value, _| value.access == rejected);
        matches!(integrations.refresh_credential(&id, stale).await, Ok(Some(_)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oc_ai::credentials::form::FormAnswer;
    use oc_ai::credentials::integration::{AuthorizeResult, FlowResult, OAuthMethod, OAuthMethodInfo};
    use oc_ai::credentials::{CreateCredential, CredentialStore, MemoryCredentialStore, OAuthValue};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    /// The plan's sign-in method, refreshing to `refreshed-access`.
    #[derive(Default)]
    struct Refreshing(AtomicUsize);

    #[async_trait::async_trait]
    impl OAuthMethod for Refreshing {
        fn integration_id(&self) -> String {
            INTEGRATION_ID.into()
        }
        fn info(&self) -> OAuthMethodInfo {
            OAuthMethodInfo::new(METHOD_ID, plan::LABEL)
        }
        async fn authorize(&self, _: FormAnswer, _: CancellationToken) -> FlowResult<AuthorizeResult> {
            unreachable!()
        }
        fn can_refresh(&self) -> bool {
            true
        }
        async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(OAuthValue { access: "refreshed-access".into(), ..value })
        }
    }

    #[tokio::test]
    async fn refreshes_the_token_and_replays_the_request_once_after_a_401() {
        let store = Arc::new(MemoryCredentialStore::default());
        let integrations = Integrations::new(store.clone());
        let method = Arc::new(Refreshing::default());
        integrations.register_oauth(method.clone());
        let value = OAuthValue { method_id: METHOD_ID.into(), access: "access".into(), refresh: "refresh".into(), expires: 0, metadata: None };
        let created = store.create(CreateCredential::new(INTEGRATION_ID, value.into_value())).await.unwrap();
        let hooks = GoogleAiPlan::default();
        hooks.register("loc", integrations);
        let stop = json!({ "retry": false });
        assert_eq!(hooks.retry("loc", Some(401), 2, stop.clone()).await, json!({ "retry": true, "delay": 0 }));
        assert_eq!(method.0.load(Ordering::SeqCst), 1);
        let saved = store.get(&created.id).await.unwrap().unwrap().value.as_oauth().unwrap();
        assert_eq!(saved.access, "refreshed-access");
        // Only the first retry refreshes.
        assert_eq!(hooks.retry("loc", Some(401), 3, stop.clone()).await, stop);
        assert_eq!(method.0.load(Ordering::SeqCst), 1);
        // Another location, or no sign-in, keeps the decision.
        assert_eq!(hooks.retry("other", Some(401), 2, stop.clone()).await, stop);
    }

    #[tokio::test]
    async fn retries_transient_errors_twice_2s_then_4s() {
        let hooks = GoogleAiPlan::default();
        let retry = json!({ "retry": true, "delay": 1000 });
        assert_eq!(hooks.retry("loc", Some(503), 2, retry.clone()).await, json!({ "retry": true, "delay": 2000 }));
        assert_eq!(hooks.retry("loc", Some(503), 3, retry.clone()).await, json!({ "retry": true, "delay": 4000 }));
        assert_eq!(hooks.retry("loc", Some(503), 4, retry.clone()).await, json!({ "retry": false }));
        assert_eq!(hooks.retry("loc", Some(429), 2, retry.clone()).await, retry);
    }
}
