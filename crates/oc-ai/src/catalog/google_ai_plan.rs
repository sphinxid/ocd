//! The provider and model transforms of the Google AI plan sign-in (`opencode.provider.google-ai-plan`,
//! `packages/core/src/plugin/provider/google-ai-plan.ts`).
//!
//! When the catalog has Google's provider, a `google-ai-plan` provider serves the plan's models from it on Google's
//! Interactions package, through the per-user quota endpoint (whose requests may take up to 60 minutes). It is
//! available once a sign-in connects its integration. New sessions default to Gemini 4 Hydrogen, Google's
//! recommendation, unless the configuration names a default.

use serde_json::{Value, json};

use super::registry::{CatalogPlugin, ModelEditor, ProviderEditor};
use super::types::{ModelInfo, ProviderInfo};
use super::variant::{self, Support};
use crate::credentials::flows::google_ai_plan::{BASE_URL, DEFAULT_MODEL, INTEGRATION_ID, MODEL_PACKAGE, MODELS, NAME, PROVIDER_ID};

/// Google requires clients to allow requests on this endpoint up to 60 minutes.
pub const TIMEOUT_MS: u64 = 3_600_000;

pub struct GoogleAiPlan;

impl CatalogPlugin for GoogleAiPlan {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        let Some(google) = editor.get("google") else { return };
        let mut info = ProviderInfo::empty(PROVIDER_ID);
        info.name = NAME.into();
        info.integration_id = Some(INTEGRATION_ID.into());
        info.package = MODEL_PACKAGE.into();
        info.settings = Some(
            json!({ "baseURL": BASE_URL, "headerTimeout": TIMEOUT_MS, "chunkTimeout": TIMEOUT_MS })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        // In the order of `MODELS`, so Hydrogen, Google's recommended default, is the first choice after sign-in.
        let models: Vec<ModelInfo> = MODELS
            .iter()
            .filter_map(|(id, display)| {
                let model = google.models.get(*id)?;
                let mut plan = model.clone();
                plan.provider_id = PROVIDER_ID.into();
                plan.name = (*display).into();
                plan.package = Some(MODEL_PACKAGE.into());
                // The catalog may have spelled the efforts for generateContent; respell them for Interactions.
                let efforts = Support::Effort { values: Some(model.variants.iter().map(|v| v.id.clone()).collect()) };
                plan.variants = variant::resolve(&plan, &[efforts]);
                // Show thinking with Google's default thinking level too, not only with a named effort.
                let mut settings = model.settings.clone().unwrap_or_default();
                settings.insert("thinkingSummaries".into(), Value::String("auto".into()));
                plan.settings = Some(settings);
                // Usage counts against the plan.
                plan.cost = vec![];
                Some(plan)
            })
            .collect();
        editor.add(info, models, None);
    }

    fn models(&mut self, editor: &mut ModelEditor<'_>) {
        // Google's recommended default for new sessions, unless the user configured one.
        if editor.default_model().is_some() || editor.get(PROVIDER_ID, DEFAULT_MODEL).is_none() {
            return;
        }
        editor.set_default(PROVIDER_ID, DEFAULT_MODEL);
    }
}
