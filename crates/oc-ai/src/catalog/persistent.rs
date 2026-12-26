//! The catalog half of Persistent mode (`core/src/plugin/persistent.ts`, 2.6.7 #74258). Persistent mode is the
//! `persistent` variant of a Responses model whose API declares `disabled` effort (the variant
//! [`super::variant`] builds for it); its session side is `oc_core::openai_persistent`.
//!
//! Older catalogs predate API-specific effort support, so the plugin keeps the original OpenAI picker until they
//! refresh: the `openai` provider's [`MODEL`] gets the variant unless it already has one or runs on a Chat
//! Completions package.

use super::registry::{CatalogPlugin, ModelEditor};
use super::types::Variant;

/// `opencode.provider.openai.persistent-reminders`: the instruction sync, the reminders and this transform. The ID is
/// the one the 2.6.4 reminders plugin had.
pub const PLUGIN_ID: &str = "opencode.provider.openai.persistent-reminders";
/// The model older catalogs offer Persistent mode on.
pub const MODEL: &str = "gpt-6.3-astra";
/// The variant that turns Persistent mode on.
pub const VARIANT: &str = "persistent";
/// The provider whose [`MODEL`] gets the variant from this plugin, and whose `persistent` variant is Persistent mode
/// whatever its settings.
pub const PROVIDER_ID: &str = super::openai::PROVIDER_ID;

/// `Variant.persistent()`: effort `disabled` on a Responses request.
pub fn variant() -> Variant {
    super::variant::persistent()
}

/// The bundled entrypoints whose generated `api` is `chat-completions` (`ProviderPackages.get(specifier)?.api`, the
/// 2.6.7 registry).
const CHAT_COMPLETIONS_PACKAGES: &[&str] = &[
    "@opencode/ai/providers/alibaba",
    "@opencode/ai/providers/alibaba/chat",
    "@opencode/ai/providers/amazon-bedrock/mantle/chat",
    "@opencode/ai/providers/azure/chat",
    "@opencode/ai/providers/baseten",
    "@opencode/ai/providers/cerebras",
    "@opencode/ai/providers/cloudflare-ai-gateway",
    "@opencode/ai/providers/cloudflare-workers-ai",
    "@opencode/ai/providers/cohere/chat",
    "@opencode/ai/providers/deepinfra",
    "@opencode/ai/providers/deepseek",
    "@opencode/ai/providers/digitalocean",
    "@opencode/ai/providers/fireworks",
    "@opencode/ai/providers/google-vertex/chat",
    "@opencode/ai/providers/groq",
    "@opencode/ai/providers/meta/chat",
    "@opencode/ai/providers/minimax/chat",
    "@opencode/ai/providers/moonshot",
    "@opencode/ai/providers/moonshot/chat",
    "@opencode/ai/providers/openai-compatible",
    "@opencode/ai/providers/openai/chat",
    "@opencode/ai/providers/opencode",
    "@opencode/ai/providers/openrouter",
    "@opencode/ai/providers/togetherai",
    "@opencode/ai/providers/venice",
    "@opencode/ai/providers/vercel-ai-gateway/chat",
    "@opencode/ai/providers/zai",
    "@opencode/ai/providers/zai-coding-plan",
    "@opencode/ai/providers/zai-coding-plan/chat",
    "@opencode/ai/providers/zai/chat",
];

/// Whether a package specifier is a bundled Chat Completions entrypoint (an exact name, as `ProviderPackages.get`
/// matches).
pub fn is_chat_completions(specifier: &str) -> bool {
    CHAT_COMPLETIONS_PACKAGES.contains(&specifier)
}

/// The plugin's model transform, after the OpenAI plugin's.
pub struct LegacyPicker;

impl CatalogPlugin for LegacyPicker {
    fn models(&mut self, editor: &mut ModelEditor<'_>) {
        for (pid, mid) in editor.list(Some(PROVIDER_ID)) {
            let Some(model) = editor.get(&pid, &mid) else { continue };
            let api_id = if model.model_id.is_empty() { &model.id } else { &model.model_id };
            if api_id != MODEL || model.variants.iter().any(|v| v.id == VARIANT) {
                continue;
            }
            let specifier = model.package.clone().or_else(|| editor.provider(&pid).map(|record| record.provider.package.clone()));
            if specifier.as_deref().is_some_and(is_chat_completions) {
                continue;
            }
            editor.update(&pid, &mid, |model| model.variants.push(variant()));
        }
    }
}
