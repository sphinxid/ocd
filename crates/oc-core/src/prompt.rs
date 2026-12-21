//! System prompt assembly (`session/system-prompt.ts`, `plugin/optimize.ts`, `plugin/identity.ts`)
//! and request shaping (`session/model-request.ts` output limit + media rules).

use oc_ai::types::{ContentPart, Message, ToolContent, ToolResultValue};

pub const SYSTEM: &str = include_str!("../../../assets/prompt/system/default.txt");
const GPT: &str = include_str!("../../../assets/prompt/system/gpt.txt");
const ASTRA: &str = include_str!("../../../assets/prompt/system/gpt-astra.txt");
const GPT_6_2: &str = include_str!("../../../assets/prompt/system/gpt-6.2.txt");
const META: &str = include_str!("../../../assets/prompt/system/meta.txt");
const TRINITY: &str = include_str!("../../../assets/prompt/system/trinity.txt");
const ANTHROPIC: &str = include_str!("../../../assets/prompt/system/anthropic.txt");
const KIMI: &str = include_str!("../../../assets/prompt/system/kimi.txt");

/// Model ids that take the GPT-6.2 prompt (`GPT_6_2` in `plugin/optimize.ts`), matched anywhere in the id.
const GPT_6_2_IDS: &[&str] = &["gpt-6.2", "gpt-6-2", "gpt-62", "gpt-latest", "gpt-sol-latest", "gpt-astra-latest", "gpt-terra-latest"];

/// `SessionSystemPrompt.render`: replaces the first `${OPENCODE_TOOL_GUIDANCE}`.
pub fn render(prompt: &str, tools: &[&str]) -> String {
    let mut lines: Vec<&str> = Vec::new();
    if tools.contains(&"shell") {
        lines.push("- Prefer dedicated tools over shell commands; fall back to the shell when a tool cannot do what you need.");
        lines.push("- Do not chain shell commands with separators like `echo \"====\";` or `printf '---'`; the output becomes noisy in a way that makes the user's side of the conversation worse.");
    }
    if tools.contains(&"write") {
        lines.push("- Use the write tool to create files or completely replace their content. Prefer using the edit tool for targeted changes.");
    }
    if tools.contains(&"edit") {
        lines.push("- Use the edit tool for targeted changes to existing text files. It replaces the exact text in `oldString` with `newString`, and the values must differ. By default, `oldString` must occur exactly once. If it occurs multiple times, include more surrounding context to make it unique or set `replaceAll` to true to replace every occurrence.");
    }
    if tools.contains(&"question") {
        lines.push("- When a decision or clarification genuinely needs the user's input, including at the end of a turn (such as choosing a direction, picking between plan options, or confirming an action that needs approval), use the `question` tool instead of asking in plain text. Do not ask unnecessary questions that you can resolve from the codebase or context.");
    }
    prompt.replacen("${OPENCODE_TOOL_GUIDANCE}", &lines.join("\n"), 1)
}

pub struct ModelIdentity<'a> {
    /// Catalog model id (`Model.Info.id`).
    pub id: &'a str,
    pub name: &'a str,
    pub provider_id: &'a str,
    /// The catalog's model family (`Model.Info.family`), when it has one.
    pub family: Option<&'a str>,
}

impl<'a> ModelIdentity<'a> {
    /// The request's model as the prompt plugins see it (`OptimizePlugin.resolveModel`): its listed info, or
    /// `Model.Info.default` (named after its id) for a model hidden from the list, such as the one Copilot Auto
    /// picked.
    pub fn of(model: &'a oc_ai::catalog::types::ModelInfo) -> Self {
        let name = if model.enabled { model.name.as_str() } else { model.id.as_str() };
        let family = if model.enabled { model.family.as_deref() } else { None };
        ModelIdentity { id: &model.id, name, provider_id: &model.provider_id, family }
    }
}

/// System parts for primary/compaction/generate requests:
/// `[base (agent.system || system.txt, then model-family hooks), identity, baseline]`.
pub fn system_parts(agent_system: Option<&str>, tools: &[&str], model: &ModelIdentity, baseline: &str) -> Vec<String> {
    let base = match agent_system {
        Some(s) => s.to_string(),
        None => family(render(SYSTEM, tools), tools, model),
    };
    let guidance = oc_tools::tools::opencode::system_hint(tools).unwrap_or_default().to_string();
    [base, identity(model), baseline.to_string(), guidance].into_iter().filter(|p| !p.is_empty()).collect()
}

/// The system parts of a request without history (Code Mode's `llm()`, `SessionGenerate` with `history: false`):
/// the caller's `system` text, which the model-family hooks rewrite when the agent has no system prompt of its own
/// (`OptimizePlugin` changes `event.system[0]` only when there is one), then the identity inserted at index 1.
pub fn stateless_parts(system: Option<&str>, agent_system: bool, tools: &[&str], model: &ModelIdentity) -> Vec<String> {
    let mut parts: Vec<String> = system.map(|s| s.to_string()).into_iter().collect();
    if !agent_system && let Some(first) = parts.first_mut() {
        *first = family(std::mem::take(first), tools, model);
    }
    parts.insert(parts.len().min(1), identity(model));
    parts
}

/// `IdentityPlugin.identity`.
fn identity(model: &ModelIdentity) -> String {
    identity_text(model.name, model.provider_id, model.id)
}

/// `IdentityPlugin.identity({name, ref})`.
pub fn identity_text(name: &str, provider_id: &str, model_id: &str) -> String {
    format!("# Your Model\n- Name: {name}\n- Provider ID: {provider_id}\n- Model ID: {model_id}")
}

/// `OptimizePlugin.apply` (2.4.6, #68429): the model-family hooks applied to `base` for `model` (its id, name and
/// family).
pub fn optimize(base: String, model: &ModelIdentity, tools: &[&str]) -> String {
    family(base, tools, model)
}

/// `opencode.prompt.kimi` (2.6.4, #70123): models.dev families are kimi, kimi-code, kimi-pro and kimi-free. Some Kimi
/// ids (k3, k3.1-pro, nw-large) carry no "kimi", while a model outside the family can (kimiko). A catalogued model is
/// decided by its family alone; the id or name only covers models without one, such as custom providers.
fn is_kimi(model: &ModelIdentity) -> bool {
    match model.family.map(str::to_lowercase).filter(|family| !family.is_empty()) {
        Some(family) => family.starts_with("kimi"),
        None => format!("{} {}", model.id, model.name).to_lowercase().contains("kimi"),
    }
}

/// The model-family hooks (`OptimizePlugin`): each matching family's template overrides or is appended to `base`.
fn family(mut base: String, tools: &[&str], model: &ModelIdentity) -> String {
    let id = model.id.to_lowercase();
    // Derived from Codex's prompts, where GPT-6.2 Sol and Astra share the same core instructions.
    let gpt_6_2 = GPT_6_2_IDS.iter().any(|prefix| id.contains(prefix));
    let gpt = if gpt_6_2 {
        GPT_6_2
    } else if id.contains("astra") {
        ASTRA
    } else {
        GPT
    };
    let hooks: [(bool, &str, bool); 5] = [
        (gpt_6_2 || id.contains("gpt"), gpt, false),
        (id.contains("claude"), ANTHROPIC, true),
        (id.contains("trinity"), TRINITY, false),
        (id.contains("muse"), META, true),
        (is_kimi(model), KIMI, true),
    ];
    for (matched, template, append) in hooks {
        if !matched {
            continue;
        }
        let rendered = render(template, tools);
        base = if append { format!("{base}\n\n{rendered}") } else { rendered };
    }
    base
}

/// The request's system parts: the instruction baseline carries its sources as
/// `metadata.experimental.instructions` (`[{key, text}]`, `model-request.ts` `baseTranscript`), for
/// request hooks; no protocol sends the metadata.
pub fn system_request(parts: Vec<String>, initial: &str, rendered: &[(String, String)]) -> Vec<oc_ai::types::SystemPart> {
    let mut tagged = false;
    parts
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let mut part = oc_ai::types::SystemPart::text(text);
            if i > 0 && !tagged && !initial.is_empty() && part.text == initial {
                tagged = true;
                let sources: Vec<serde_json::Value> = rendered.iter().map(|(key, text)| serde_json::json!({ "key": key, "text": text })).collect();
                part.metadata = serde_json::json!({ "experimental": { "instructions": sources } }).as_object().cloned();
            }
            part
        })
        .collect()
}

/// System part the built-in `opencode.tools` plugin appends on every `context`, `compaction` and
/// `generate` hook (core/src/tool/plugin/opencode.ts) where the request offers `execute`; see
/// [`oc_tools::tools::opencode::system_hint`] for the direct-tool variant.
pub const SESSION_MOVE_GUIDANCE: &str = oc_tools::tools::opencode::SYSTEM_HINT;

/// Whether a system part is the `opencode.tools` worktree hint, in either variant.
pub fn is_session_move_guidance(text: &str) -> bool {
    text == oc_tools::tools::opencode::SYSTEM_HINT || text == oc_tools::tools::opencode::SYSTEM_HINT_DIRECT
}

/// Share of the window a primary turn leaves unused when its output limit is fitted to the room left
/// (`WINDOW_HEADROOM`). Providers count a few tokens more than we do (chat template, tool schemas), and strict ones
/// reject input plus output past the window. Compaction sizes its summary against its own reserve instead.
pub const WINDOW_HEADROOM: f64 = 0.01;

/// `outputLimit` (`model-request.ts`): the catalog limit, fitted to the room the prompt leaves in the context
/// window less `headroom`. `input` is `(measured, estimated)`.
pub fn output_limit(limit_output: u64, limit_context: u64, input: Option<(u64, u64)>, headroom: f64) -> u64 {
    let requested = (if limit_output > 0 { limit_output } else { 32_000 }).min(256_000);
    let Some((measured, estimated)) = input else { return requested };
    if limit_context == 0 {
        return requested;
    }
    let window = (limit_context as f64 * (1.0 - headroom)).floor() as i64;
    let room = window - measured as i64 - (estimated as f64 * 1.15).ceil() as i64;
    requested.min(room.max(1_024) as u64)
}

use crate::media_limit::{Bounds, MediaKind};

/// `mimeToModality`, over a bare type.
fn modality(mime: &str) -> Option<MediaKind> {
    if mime.starts_with("image/") {
        Some(MediaKind::Image)
    } else if mime.starts_with("audio/") {
        Some(MediaKind::Audio)
    } else if mime.starts_with("video/") {
        Some(MediaKind::Video)
    } else if mime == "application/pdf" {
        Some(MediaKind::Pdf)
    } else {
        None
    }
}

fn modality_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Pdf => "pdf",
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
    }
}

/// xAI rejects any other image type (e.g. GIF) with invalid_image, and the stored image would fail every later turn.
const XAI_IMAGE_MIMES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// Which APIs can carry audio and video at all; whether a model accepts them comes from its input modalities. Other
/// APIs reject them, even for a model that lists the modality (e.g. a Gemini model behind an OpenAI Chat-compatible
/// route). Responses carries audio since 2.6.4 (#70188).
const AUDIO_APIS: [&str; 3] = ["generate-content", "interactions", "responses"];
const VIDEO_APIS: [&str; 2] = ["generate-content", "interactions"];

/// What `replaceMedia`'s callback does with an item: replace it with text, or relabel it.
enum MediaUpdate {
    Text(String),
    Mime(String),
}

/// An inline payload: a base64 string, or bytes.
enum Inline<'a> {
    Base64(&'a str),
    Bytes(&'a [u8]),
}

/// A media item as `replaceMedia` hands it to its callback.
struct MediaItem<'a> {
    mime: String,
    name: Option<&'a str>,
    inline: Option<Inline<'a>>,
}

impl MediaItem<'_> {
    /// The decoded payload (`Buffer.from(data, "base64")`, which skips what isn't base64).
    fn data(&self) -> Option<std::borrow::Cow<'_, [u8]>> {
        match self.inline.as_ref()? {
            Inline::Base64(data) => Some(std::borrow::Cow::Owned(oc_tools::mime::decode_base64_lenient(data))),
            Inline::Bytes(data) => Some(std::borrow::Cow::Borrowed(data)),
        }
    }
}

/// `unsupportedMedia`: media the model can't read, an inline image that isn't one, and a PDF that needs a password
/// become an error note; an image labelled with the wrong type is relabelled with the type its bytes have.
fn unsupported_media(media: &MediaItem, capabilities_input: &[String], provider: &str, api: Option<&str>) -> Option<MediaUpdate> {
    // Stored media can carry any case or parameters (MCP servers report them as-is), so classify the bare type.
    let declared = oc_tools::mime::essence(&media.mime);
    let md = modality(&declared)?;
    let label = media.name.map(|n| format!("\"{n}\"")).unwrap_or_else(|| modality_name(md).to_string());
    let mut mime = declared.clone();
    if md == MediaKind::Image
        && let Some(inline) = &media.inline
    {
        let valid = match inline {
            Inline::Base64(data) => oc_tools::mime::is_valid_base64(data),
            Inline::Bytes(data) => !data.is_empty(),
        };
        if !valid {
            return Some(MediaUpdate::Text(format!("ERROR: Cannot read {label} (the image data is empty or not valid base64). Inform the user.")));
        }
        let detected = match inline {
            Inline::Base64(data) => oc_tools::mime::detect_media_from_base64(data),
            Inline::Bytes(data) => oc_tools::mime::detect_media(&data[..data.len().min(64)]),
        };
        if let Some(detected) = detected {
            if !detected.starts_with("image/") {
                return Some(MediaUpdate::Text(format!("ERROR: Cannot read {label} (unsupported image format: {detected}). Inform the user.")));
            }
            mime = detected.to_string();
        }
    }
    let name = modality_name(md);
    let unsupported = if !capabilities_input.iter().any(|c| c.starts_with(name))
        || match md {
            MediaKind::Audio => api.is_some_and(|api| !AUDIO_APIS.contains(&api)),
            MediaKind::Video => api.is_some_and(|api| !VIDEO_APIS.contains(&api)),
            _ => false,
        }
    {
        Some(name.to_string())
    } else if provider == "xai" && md == MediaKind::Image && !XAI_IMAGE_MIMES.contains(&mime.as_str()) {
        Some(mime.clone())
    } else {
        None
    };
    if let Some(input) = unsupported {
        return Some(MediaUpdate::Text(format!("ERROR: Cannot read {label} (this model does not support {input} input). Inform the user.")));
    }
    // Providers reject a PDF that needs a password, and the stored one would fail every later turn.
    if md == MediaKind::Pdf && media.data().is_some_and(|bytes| oc_util::pdf::needs_password(&bytes)) {
        let what = media.name.map(|n| format!("\"{n}\"")).unwrap_or_else(|| "pdf".into());
        return Some(MediaUpdate::Text(format!(
            "ERROR: Cannot read {what} (the PDF is password protected). Inform the user and ask for a copy without a password."
        )));
    }
    (mime != declared).then_some(MediaUpdate::Mime(mime))
}

/// The base64 payload of a `data:…;base64,` URI.
fn data_uri_base64(uri: &str) -> Option<&str> {
    static DATA: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^data:[^,]*;base64,").unwrap());
    DATA.is_match(uri).then(|| &uri[uri.find(',').map_or(uri.len(), |i| i + 1)..])
}

/// `replaceMedia`: replaces media parts, and the file items of tool results, with text or a repaired type.
fn replace_media(messages: &mut [Message], mut replace: impl FnMut(&MediaItem) -> Option<MediaUpdate>) {
    for msg in messages.iter_mut() {
        for part in msg.content.iter_mut() {
            match part {
                ContentPart::Media(m) => {
                    let inline = match &m.media.source {
                        oc_ai::media::MediaSource::Base64 { data, .. } => Some(Inline::Base64(data)),
                        oc_ai::media::MediaSource::Bytes { data, .. } => Some(Inline::Bytes(data)),
                        _ => None,
                    };
                    let item = MediaItem { mime: m.media.media_type(), name: m.filename.as_deref(), inline };
                    match replace(&item) {
                        None => {}
                        Some(MediaUpdate::Text(text)) => *part = ContentPart::text(text),
                        Some(MediaUpdate::Mime(mime)) => match &mut m.media.source {
                            oc_ai::media::MediaSource::Base64 { media_type, .. } | oc_ai::media::MediaSource::Bytes { media_type, .. } => *media_type = mime,
                            _ => {}
                        },
                    }
                }
                ContentPart::ToolResult(r) => {
                    let ToolResultValue::Content(items) = &mut r.result else { continue };
                    for item in items.iter_mut() {
                        let ToolContent::File { mime, name, uri } = item else { continue };
                        let base64 = data_uri_base64(uri).map(str::to_string);
                        let media = MediaItem { mime: mime.clone(), name: name.as_deref(), inline: base64.as_deref().map(Inline::Base64) };
                        match replace(&media) {
                            None => {}
                            Some(MediaUpdate::Text(text)) => *item = ToolContent::Text { text },
                            Some(MediaUpdate::Mime(next)) => {
                                if let Some(base64) = base64 {
                                    *uri = format!("data:{next};base64,{base64}");
                                }
                                *mime = next;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// `unsupportedParts`: replace media the model cannot read. `api` is the route's API name (`api.name`).
pub fn unsupported_parts(messages: &mut [Message], capabilities_input: &[String], provider: &str, api: Option<&str>) {
    replace_media(messages, |m| unsupported_media(m, capabilities_input, provider, api));
}

/// `mediaBytes`: the inline budget counts base64 characters. Remote and provider-referenced media carry no local
/// payload and never count toward the inline budget.
pub fn media_bytes(m: &oc_ai::media::MediaAsset) -> usize {
    match &m.source {
        oc_ai::media::MediaSource::Base64 { data, .. } => data.len(),
        oc_ai::media::MediaSource::Bytes { data, .. } => data.len().div_ceil(3) * 4,
        _ => 0,
    }
}

pub const REMOVED_IMAGE: &str = "[This image was removed to reduce the request size and is no longer visible. Do not make claims about its contents from memory. If needed, retrieve it again with an available tool or ask the user to attach it again.]";
const IMAGE_BYTES_TRIGGER: u64 = 25 * 1024 * 1024;
const IMAGE_BYTES_TARGET: u64 = 15 * 1024 * 1024;
/// Audio and video are larger and fewer, so they keep a few of the newest within a budget of their own. Together
/// with the image budget a request stays under Gemini's 100 MB inline limit.
const AUDIO_VIDEO_TRIGGER: Budget = Budget { bytes: 60 * 1024 * 1024, count: Some(4) };
const AUDIO_VIDEO_TARGET: Budget = Budget { bytes: 30 * 1024 * 1024, count: Some(2) };

/// `mediaKind`: the kind of a stored type, by its bare type.
fn media_kind(mime: &str) -> Option<MediaKind> {
    modality(&oc_tools::mime::essence(mime))
}

/// `removedNote`: what replaces media dropped to fit a budget.
fn removed_note(mime: &str, name: Option<&str>) -> String {
    let kind = media_kind(mime);
    if kind == Some(MediaKind::Image) {
        return REMOVED_IMAGE.to_string();
    }
    let label = match kind {
        Some(MediaKind::Pdf) => "PDF",
        Some(kind) => modality_name(kind),
        None => "attachment",
    };
    format!(
        "[This {label} was removed to reduce the request size and is no longer available. Do not make claims about its contents from memory. If needed, read {} again or ask the user to attach it again.]",
        name.unwrap_or("the file")
    )
}

/// `forEachMedia`: every media part and tool-result file in order, with its inline size (0 for a file that isn't a
/// data URI).
fn for_each_media(messages: &[Message], mut visit: impl FnMut(&str, usize)) {
    for part in messages.iter().flat_map(|m| m.content.iter()) {
        match part {
            ContentPart::Media(m) => visit(&m.media.media_type(), media_bytes(&m.media)),
            ContentPart::ToolResult(r) => {
                if let ToolResultValue::Content(items) = &r.result {
                    for item in items {
                        if let ToolContent::File { uri, mime, .. } = item {
                            visit(mime, if uri.starts_with("data:") { uri.len() } else { 0 });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// `measureMedia`: sendable media parts per kind, and their inline size in `boundMedia` units.
pub fn measure_media(messages: &[Message]) -> (crate::media_limit::MediaCounts, u64) {
    let mut counts = [0usize; 4];
    let mut bytes = 0u64;
    for_each_media(messages, |mime, size| {
        if let Some(kind) = media_kind(mime) {
            counts[kind.index()] += 1;
            bytes += size as u64;
        }
    });
    (counts, bytes)
}

/// A budget: bytes (`u64::MAX` for none) and an optional item count.
#[derive(Clone, Copy)]
struct Budget {
    bytes: u64,
    count: Option<usize>,
}

/// `bound`: the matching media are replayed in order, and whenever the kept payload passes the trigger the oldest
/// are dropped down to the target. A new item then moves the cut only every (trigger - target) instead of on every
/// request, so the replaced prefix, and with it the provider's prompt cache, stays the same between cuts.
fn bound(messages: &mut [Message], matches: impl Fn(&str) -> bool, trigger: Budget, target: Budget) {
    let mut sizes: Vec<u64> = Vec::new();
    for_each_media(messages, |mime, size| {
        if matches(mime) {
            sizes.push(size as u64);
        }
    });
    let (mut cut, mut kept) = (0usize, 0u64);
    for index in 0..sizes.len() {
        kept += sizes[index];
        if kept <= trigger.bytes && trigger.count.is_none_or(|c| index + 1 - cut <= c) {
            continue;
        }
        while kept > target.bytes || target.count.is_some_and(|c| index + 1 - cut > c) {
            kept -= sizes[cut];
            cut += 1;
        }
    }
    if cut == 0 {
        return;
    }
    let mut index = 0usize;
    replace_media(messages, |m| {
        if !matches(&m.mime) {
            return None;
        }
        let position = index;
        index += 1;
        if position >= cut {
            return None;
        }
        // Remote media in the trimmed prefix only helps satisfy a count limit (2.6.4, #70868).
        if trigger.count.is_none() && sizes[position] == 0 {
            return None;
        }
        Some(MediaUpdate::Text(removed_note(&m.mime, m.name)))
    });
}

/// `boundMedia`: keeps the newest media within the default budgets (images 25 → 15 MiB; audio and video 60 MiB or 4
/// items → 30 MiB or 2) and any learned ones (`MediaLimit`), replacing older items with a note to read them again.
pub fn bound_media(messages: &mut [Message], overrides: Option<&Bounds>) {
    bound(
        messages,
        |mime| media_kind(mime) == Some(MediaKind::Image),
        Budget { bytes: IMAGE_BYTES_TRIGGER, count: None },
        Budget { bytes: IMAGE_BYTES_TARGET, count: None },
    );
    bound(messages, |mime| matches!(media_kind(mime), Some(MediaKind::Audio | MediaKind::Video)), AUDIO_VIDEO_TRIGGER, AUDIO_VIDEO_TARGET);
    let Some(overrides) = overrides else { return };
    if let Some(counts) = &overrides.counts {
        for kind in crate::media_limit::KINDS {
            let Some(cap) = counts[kind.index()] else { continue };
            bound(
                messages,
                |mime| media_kind(mime) == Some(kind),
                Budget { bytes: u64::MAX, count: Some(cap.trigger as usize) },
                Budget { bytes: u64::MAX, count: Some(cap.target as usize) },
            );
        }
    }
    if let Some(total) = overrides.total_bytes {
        bound(
            messages,
            |mime| media_kind(mime).is_some(),
            Budget { bytes: total.trigger, count: None },
            Budget { bytes: total.target, count: None },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits() {
        assert_eq!(output_limit(0, 0, None, 0.0), 32_000);
        assert_eq!(output_limit(400_000, 0, None, 0.0), 256_000);
        // Summaries no longer have their own 32k cap.
        assert_eq!(output_limit(64_000, 200_000, None, 0.0), 64_000);
        assert_eq!(output_limit(64_000, 100_000, Some((90_000, 10_000)), 0.0), 1_024);
        // Primary requests leave 1% of the window unused (#59934).
        assert_eq!(output_limit(64_000, 200_000, Some((150_000, 0)), 0.0), 50_000);
        assert_eq!(output_limit(64_000, 200_000, Some((150_000, 0)), WINDOW_HEADROOM), 48_000);
        assert_eq!(output_limit(64_000, 200_000, Some((140_000, 1_000)), WINDOW_HEADROOM), 56_850);
    }

    fn image(bytes: usize) -> ContentPart {
        ContentPart::Media(oc_ai::types::MediaPart {
            media: oc_ai::MediaAsset::base64("a".repeat(bytes), "image/png".to_string()),
            filename: None,
            cache: None,
            metadata: None,
            provider_metadata: None,
        })
    }

    fn tool_image(bytes: usize) -> ContentPart {
        ContentPart::ToolResult(oc_ai::types::ToolResultPart {
            id: "call".into(),
            name: "read".into(),
            namespace: None,
            result: ToolResultValue::Content(vec![
                ToolContent::Text { text: "Image read successfully".into() },
                ToolContent::File { uri: format!("data:image/png;base64,{}", "u".repeat(bytes.saturating_sub(22))), mime: "image/png".into(), name: None },
            ]),
            provider_executed: None,
            cache: None,
            metadata: None,
            provider_metadata: None,
        })
    }

    fn removed(messages: &[Message]) -> Vec<bool> {
        messages
            .iter()
            .flat_map(|m| m.content.iter())
            .map(|p| match p {
                ContentPart::Text(t) => t.text == REMOVED_IMAGE,
                ContentPart::ToolResult(r) => matches!(&r.result, ToolResultValue::Content(items) if items.iter().any(|i| matches!(i, ToolContent::Text { text } if text == REMOVED_IMAGE))),
                _ => false,
            })
            .collect()
    }

    // session-model-request.test.ts "image budget": the cut is stable as images are added, and tool-result
    // images count and are removed too.
    #[test]
    fn bound_images_cut_is_stable() {
        const MIB: usize = 1024 * 1024;
        let build = |n: usize| -> Vec<Message> { (0..n).map(|i| Message::user(vec![if i % 2 == 0 { image(4 * MIB) } else { tool_image(4 * MIB) }])).collect() };
        // 6 × 4 MiB = 24 MiB: under the trigger, nothing removed.
        let mut six = build(6);
        bound_media(&mut six, None);
        assert_eq!(removed(&six), vec![false; 6]);
        // The 7th passes 25 MiB: the oldest go until at most 15 MiB is kept (28 → 12 MiB: 4 dropped).
        let mut seven = build(7);
        bound_media(&mut seven, None);
        assert_eq!(removed(&seven), vec![true, true, true, true, false, false, false]);
        // Adding more keeps the same cut until the kept payload passes the trigger again.
        for n in 8..=9 {
            let mut more = build(n);
            bound_media(&mut more, None);
            let mut expected = vec![true; 4];
            expected.extend(vec![false; n - 4]);
            assert_eq!(removed(&more), expected, "{n} images");
        }
        // 10 images: kept 12 + 3 × 4 = 24, still ≤ 25; 11: 28 → cut moves.
        let mut eleven = build(11);
        bound_media(&mut eleven, None);
        assert_eq!(removed(&eleven).iter().filter(|r| **r).count(), 8);
    }

    // Upstream: "keeps the replaced prefix stable as new images arrive, so the prompt cache survives".
    #[test]
    fn bound_images_keeps_replaced_prefix_stable() {
        let count = |n: usize| {
            let mut history: Vec<Message> = (0..n).map(|_| Message::user(vec![image(3 * 1024 * 1024)])).collect();
            bound_media(&mut history, None);
            history.iter().filter(|m| matches!(m.content[0], ContentPart::Text(_))).count()
        };
        assert_eq!(count(9), 4);
        assert_eq!(count(10), 4);
        assert_eq!(count(12), 4);
        assert_eq!(count(13), 8);
    }

    #[test]
    fn unsupported_tool_result_media() {
        let mut messages = vec![Message::user(vec![tool_image(26)])];
        unsupported_parts(&mut messages, &["text".to_string()], "", None);
        let ContentPart::ToolResult(r) = &messages[0].content[0] else { panic!() };
        assert_eq!(
            r.result,
            ToolResultValue::Content(vec![
                ToolContent::Text { text: "Image read successfully".into() },
                ToolContent::Text { text: "ERROR: Cannot read image (this model does not support image input). Inform the user.".into() },
            ])
        );
        // xAI: a supported modality with an unsupported image type names the type.
        let mut gif = vec![Message::user(vec![ContentPart::Media(oc_ai::types::MediaPart {
            media: oc_ai::MediaAsset::base64("aa".to_string(), "image/gif".to_string()),
            filename: Some("a.gif".into()),
            cache: None,
            metadata: None,
            provider_metadata: None,
        })])];
        unsupported_parts(&mut gif, &["image".to_string()], "xai", None);
        assert_eq!(
            gif[0].content[0],
            ContentPart::text("ERROR: Cannot read \"a.gif\" (this model does not support image/gif input). Inform the user.")
        );
    }
    fn media(data: &str, mime: &str, name: &str) -> ContentPart {
        ContentPart::Media(oc_ai::types::MediaPart {
            media: oc_ai::MediaAsset::base64(data.to_string(), mime.to_string()),
            filename: Some(name.into()),
            cache: None,
            metadata: None,
            provider_metadata: None,
        })
    }

    fn tool_files(files: Vec<ToolContent>) -> ContentPart {
        ContentPart::ToolResult(oc_ai::types::ToolResultPart {
            id: "call_1".into(),
            name: "read".into(),
            namespace: None,
            result: ToolResultValue::Content(files),
            provider_executed: None,
            cache: None,
            metadata: None,
            provider_metadata: None,
        })
    }

    fn file(uri: String, mime: &str, name: &str) -> ToolContent {
        ToolContent::File { uri, mime: mime.into(), name: Some(name.into()) }
    }

    fn text(t: &str) -> ToolContent {
        ToolContent::Text { text: t.into() }
    }

    fn caps(input: &[&str]) -> Vec<String> {
        input.iter().map(|s| s.to_string()).collect()
    }

    fn values(part: &ContentPart) -> &Vec<ToolContent> {
        let ContentPart::ToolResult(r) = part else { panic!("{part:?}") };
        let ToolResultValue::Content(items) = &r.result else { panic!() };
        items
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// session-model-request.test.ts (2.4.6, #68390): "classifies stored media by its bare type, ignoring case and
    /// parameters".
    #[test]
    fn classifies_stored_media_by_its_bare_type() {
        let mut messages = vec![Message::user(vec![tool_files(vec![
            file("data:IMAGE/PNG;base64,aGVsbG8=".into(), "IMAGE/PNG", "chart.png"),
            file("data:application/pdf;name=Report.PDF;base64,JVBERg==".into(), "application/pdf;name=Report.PDF", "Report.PDF"),
        ])])];
        unsupported_parts(&mut messages, &caps(&["text"]), "", None);
        assert_eq!(
            values(&messages[0].content[0]),
            &vec![
                text("ERROR: Cannot read \"chart.png\" (this model does not support image input). Inform the user."),
                text("ERROR: Cannot read \"Report.PDF\" (this model does not support pdf input). Inform the user."),
            ]
        );
    }

    /// session-model-request.test.ts (2.4.6, #68911): "replaces PDFs that need a password and keeps permissions-only
    /// ones".
    #[test]
    fn replaces_pdfs_that_need_a_password_and_keeps_permissions_only_ones() {
        let pdf = |name: &str| {
            b64(&std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../oc-util/tests/fixtures/pdf").join(format!("{name}.pdf"))).unwrap())
        };
        let owner = media(&pdf("owner-rc4"), "application/pdf", "terms.pdf");
        let mut messages = vec![
            Message::user(vec![media(&pdf("user-rc4"), "application/pdf", "statement.pdf"), owner.clone()]),
            Message::user(vec![tool_files(vec![file(format!("data:application/pdf;base64,{}", pdf("user-aes256")), "application/pdf", "payslip.pdf")])]),
        ];
        unsupported_parts(&mut messages, &caps(&["text", "pdf"]), "", None);
        assert_eq!(
            messages[0].content,
            vec![
                ContentPart::text("ERROR: Cannot read \"statement.pdf\" (the PDF is password protected). Inform the user and ask for a copy without a password."),
                owner,
            ]
        );
        assert_eq!(
            values(&messages[1].content[0]),
            &vec![text("ERROR: Cannot read \"payslip.pdf\" (the PDF is password protected). Inform the user and ask for a copy without a password.")]
        );
    }

    /// session-model-request.test.ts (2.4.6, #69008): "repairs mismatched image MIME from magic bytes and rejects
    /// empty, invalid base64, or unsupported formats".
    #[test]
    fn repairs_mismatched_image_mime_and_rejects_empty_invalid_or_unsupported_images() {
        let jpeg = b64(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10]);
        let gif = b64(b"GIF89a");
        let pdf = b64(b"%PDF-1.7");
        let mut messages = vec![
            Message::user(vec![
                media(&jpeg, "image/png", "photo.png"),
                media(&gif, "image/png", "anim.png"),
                media("", "image/png", "empty.png"),
                media("not!valid!b64", "image/png", "bad.png"),
            ]),
            Message::user(vec![tool_files(vec![
                file(format!("data:image/png;base64,{jpeg}"), "image/png", "shot.png"),
                file(format!("data:image/png;base64,{pdf}"), "image/png", "fake.png"),
            ])]),
        ];
        // A valid BMP stays intact on models that accept image/bmp.
        let mut bmp = vec![0u8; 18];
        bmp[0..2].copy_from_slice(&[0x42, 0x4d]);
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        let mut bmp_messages = vec![Message::user(vec![media(&b64(&bmp), "image/bmp", "ok.bmp")])];
        let before = bmp_messages.clone();
        unsupported_parts(&mut bmp_messages, &caps(&["text", "image/bmp"]), "", None);
        assert_eq!(bmp_messages, before);

        unsupported_parts(&mut messages, &caps(&["text", "image"]), "xai", None);
        assert_eq!(messages[0].content[0], media(&jpeg, "image/jpeg", "photo.png"));
        assert_eq!(
            messages[0].content[1..],
            [
                ContentPart::text("ERROR: Cannot read \"anim.png\" (this model does not support image/gif input). Inform the user."),
                ContentPart::text("ERROR: Cannot read \"empty.png\" (the image data is empty or not valid base64). Inform the user."),
                ContentPart::text("ERROR: Cannot read \"bad.png\" (the image data is empty or not valid base64). Inform the user."),
            ]
        );
        assert_eq!(
            values(&messages[1].content[0]),
            &vec![
                file(format!("data:image/jpeg;base64,{jpeg}"), "image/jpeg", "shot.png"),
                text("ERROR: Cannot read \"fake.png\" (unsupported image format: application/pdf). Inform the user."),
            ]
        );
    }

    /// session-model-request.test.ts (2.4.6, #68388): "refuses audio and video on protocols that cannot carry them,
    /// even when the model lists them"; tool-read.test.ts: audio reaches only models accepting audio.
    #[test]
    fn refuses_audio_and_video_on_protocols_that_cannot_carry_them() {
        let original = vec![Message::user(vec![media("AAAA", "audio/wav", "clip.wav"), media("AAAA", "video/mp4", "clip.mp4")])];
        let accepts = caps(&["text", "audio", "video"]);
        let mut gemini = original.clone();
        unsupported_parts(&mut gemini, &accepts, "google", Some("generate-content"));
        assert_eq!(gemini, original);
        let mut interactions = original.clone();
        unsupported_parts(&mut interactions, &accepts, "google", Some("interactions"));
        assert_eq!(interactions, original);
        let mut chat = original.clone();
        unsupported_parts(&mut chat, &accepts, "openrouter", Some("chat-completions"));
        assert_eq!(
            chat[0].content,
            vec![
                ContentPart::text("ERROR: Cannot read \"clip.wav\" (this model does not support audio input). Inform the user."),
                ContentPart::text("ERROR: Cannot read \"clip.mp4\" (this model does not support video input). Inform the user."),
            ]
        );
        let audio = || vec![Message::user(vec![tool_files(vec![text("Audio read successfully"), file("data:audio/mp4;base64,AAAA".into(), "audio/mp4", "clip.m4a")])])];
        let mut sent = audio();
        unsupported_parts(&mut sent, &caps(&["text", "audio"]), "", None);
        assert_eq!(sent, audio());
        unsupported_parts(&mut sent, &caps(&["text", "image", "pdf"]), "", None);
        assert_eq!(
            values(&sent[0].content[0])[1],
            text("ERROR: Cannot read \"clip.m4a\" (this model does not support audio input). Inform the user.")
        );
    }

    /// session-model-request.test.ts (2.6.4, #70188): "carries audio but not video on Responses, as the model's
    /// modalities allow".
    #[test]
    fn carries_audio_but_not_video_on_responses() {
        let audio = vec![Message::user(vec![media("AAAA", "audio/wav", "clip.wav")])];
        let video = vec![Message::user(vec![media("AAAA", "video/mp4", "clip.mp4")])];
        let mut sent = audio.clone();
        unsupported_parts(&mut sent, &caps(&["text", "audio/wav"]), "openai", Some("responses"));
        assert_eq!(sent, audio);
        let mut refused = audio.clone();
        unsupported_parts(&mut refused, &caps(&["text", "image"]), "openai", Some("responses"));
        assert_eq!(
            refused[0].content,
            vec![ContentPart::text("ERROR: Cannot read \"clip.wav\" (this model does not support audio input). Inform the user.")]
        );
        let mut refused = video.clone();
        unsupported_parts(&mut refused, &caps(&["text", "video"]), "openai", Some("responses"));
        assert_eq!(
            refused[0].content,
            vec![ContentPart::text("ERROR: Cannot read \"clip.mp4\" (this model does not support video input). Inform the user.")]
        );
    }

    /// session-model-request.test.ts (2.4.6, #68388): "keeps the newest audio and video and asks the model to read
    /// older ones again".
    #[test]
    fn keeps_the_newest_audio_and_video() {
        let clip = |name: &str, mime: &str| Message::user(vec![tool_files(vec![file(format!("data:{mime};base64,AAAA"), mime, name)])]);
        let image = Message::user(vec![media("aGVsbG8=", "image/png", "logo.png")]);
        let history = vec![clip("a.wav", "audio/wav"), image.clone(), clip("b.mp4", "video/mp4"), clip("c.wav", "audio/wav")];
        let mut four = [history.clone(), vec![clip("d.mp4", "video/mp4")]].concat();
        let before = four.clone();
        bound_media(&mut four, None);
        assert_eq!(four, before);
        let mut five = [history, vec![clip("d.mp4", "video/mp4"), clip("e.wav", "audio/wav")]].concat();
        bound_media(&mut five, None);
        assert_eq!(five[1], image);
        let note = |m: &Message| match &values(&m.content[0])[0] {
            ToolContent::Text { text } => text.clone(),
            ToolContent::File { name, .. } => format!("file {}", name.as_deref().unwrap_or("")),
        };
        assert!(note(&five[0]).starts_with("[This audio was removed to reduce the request size and is no longer available."), "{}", note(&five[0]));
        assert!(note(&five[2]).contains("This video was removed") && note(&five[2]).contains("read b.mp4 again"));
        assert!(note(&five[3]).contains("read c.wav again"));
        assert_eq!(note(&five[4]), "file d.mp4");
        assert_eq!(note(&five[5]), "file e.wav");
    }

    fn removed_count(messages: &[Message]) -> usize {
        messages.iter().filter(|m| matches!(m.content[0], ContentPart::Text(_))).count()
    }

    /// media-limit.test.ts (2.4.6, #68824): "applies count hysteresis so following turns keep a stable trimmed
    /// prefix".
    #[test]
    fn applies_count_hysteresis() {
        use crate::media_limit::{Bounds, Window};
        let img = |n: usize| Message::user(vec![media("AAAA", "image/png", &format!("{n}.png"))]);
        let mut counts = [None; 4];
        counts[0] = Some(Window { trigger: 4, target: 3 });
        let overrides = Bounds { counts: Some(counts), total_bytes: None };
        for (n, removed, kept) in [(5, 2, 3), (6, 2, 4), (7, 4, 3)] {
            let mut history: Vec<Message> = (0..n).map(img).collect();
            bound_media(&mut history, Some(&overrides));
            assert_eq!(removed_count(&history), removed, "{n} images");
            assert_eq!(measure_media(&history).0[0], kept, "{n} images");
        }
    }

    /// media-limit.test.ts (2.4.6, #68824): "totalBytes drops a single oversized file while keeping a smaller
    /// follow-up file".
    #[test]
    fn total_bytes_drops_a_single_oversized_file() {
        use crate::media_limit::{Bounds, Window};
        let huge = Message::user(vec![media(&"a".repeat(1000), "application/pdf", "big.pdf")]);
        let small = Message::user(vec![media(&"a".repeat(100), "image/png", "small.png")]);
        let overrides = Bounds { counts: None, total_bytes: Some(Window { trigger: 999, target: 499 }) };
        let mut first = vec![huge.clone()];
        bound_media(&mut first, Some(&overrides));
        assert_eq!(measure_media(&first).1, 0);
        assert!(matches!(&first[0].content[0], ContentPart::Text(t) if t.text.contains("PDF was removed") && t.text.contains("read big.pdf again")));
        let mut second = vec![huge, small.clone()];
        bound_media(&mut second, Some(&overrides));
        assert!(matches!(second[0].content[0], ContentPart::Text(_)));
        assert_eq!(second[1], small);
        assert_eq!(measure_media(&second).1, 100);
    }

    /// media-limit.test.ts "remote images count toward image limits but not inline byte limits" (2.6.4, #70868).
    #[test]
    fn remote_images_count_toward_image_limits_but_not_inline_bytes() {
        use crate::media_limit::{Bounds, Window};
        let asset = |media: oc_ai::MediaAsset| {
            Message::user(vec![ContentPart::Media(oc_ai::types::MediaPart { media, filename: None, cache: None, metadata: None, provider_metadata: None })])
        };
        let url = asset(oc_ai::MediaAsset::url("https://example.com/a.png", Some("image/png".into())));
        let reference = asset(oc_ai::MediaAsset::reference("openai", "file-1", Some("image/png".into())));
        let first = asset(oc_ai::MediaAsset::base64("AAAA".to_string(), "image/png".to_string()));
        let last = asset(oc_ai::MediaAsset::base64("BBBB".to_string(), "image/png".to_string()));
        let messages = vec![url.clone(), reference.clone(), first.clone(), last.clone()];

        let mut bytes = messages.clone();
        bound_media(&mut bytes, Some(&Bounds { counts: None, total_bytes: Some(Window { trigger: 7, target: 4 }) }));
        assert_eq!(bytes[0], url);
        assert_eq!(bytes[1], reference);
        assert!(matches!(bytes[2].content[0], ContentPart::Text(_)));
        assert_eq!(bytes[3], last);

        let mut counts = [None; 4];
        counts[0] = Some(Window { trigger: 3, target: 2 });
        let mut count = messages.clone();
        bound_media(&mut count, Some(&Bounds { counts: Some(counts), total_bytes: None }));
        assert!(matches!(count[0].content[0], ContentPart::Text(_)));
        assert!(matches!(count[1].content[0], ContentPart::Text(_)));
        assert_eq!(count[2..], [first, last]);
    }

    #[test]
    fn question_guidance_follows_the_question_tool() {
        // session-system-prompt.test.ts (2.6.4, #71301)
        let plain = render(SYSTEM, &["edit", "read", "shell"]);
        assert!(!plain.contains("${OPENCODE_TOOL_GUIDANCE}"));
        assert!(plain.contains("Use the edit tool for targeted changes to existing text files"));
        assert!(!plain.contains("use the `question` tool"));
        let with = render(SYSTEM, &["execute", "question"]);
        assert!(with.contains("use the `question` tool instead of asking in plain text"));
        assert!(with.contains("at the end of a turn"));
        let without = render(SYSTEM, &["execute", "subagent"]);
        assert!(!without.contains("${OPENCODE_TOOL_GUIDANCE}"));
        assert!(!without.contains("use the `question` tool"));
        // optimize.test.ts (2.6.4) "gates question guidance on question tool availability across override and append
        // prompts", for the family prompts ocd has.
        for id in ["gpt-5", "gpt-6.2-sol", "gpt-6-astra", "trinity", "claude-sonnet-4", "meta/muse-spark-1.1", "muse-ember-1.1"] {
            let m = ModelIdentity { id, name: id, provider_id: "test", family: None };
            let with = system_parts(None, &["execute", "question"], &m, "");
            assert!(with[0].contains("use the `question` tool instead of asking in plain text"), "{id}");
            assert!(!with[0].contains("${OPENCODE_TOOL_GUIDANCE}"), "{id}");
            let without = system_parts(None, &["execute"], &m, "");
            assert!(!without[0].to_lowercase().contains("question tool") && !without[0].contains("`question` tool"), "{id}");
            assert!(!without[0].contains("${OPENCODE_TOOL_GUIDANCE}"), "{id}");
        }
    }

    #[test]
    fn family_prompts() {
        let m = ModelIdentity { id: "claude-sonnet", name: "Claude", provider_id: "anthropic", family: None };
        let parts = system_parts(None, &["shell", "edit", "execute"], &m, "");
        assert_eq!(parts.len(), 3);
        assert!(parts[0].ends_with(&format!("\n\n{ANTHROPIC}")));
        assert!(parts[1].starts_with("# Your Model\n- Name: Claude"));
        assert_eq!(parts[2], SESSION_MOVE_GUIDANCE);
        // 2.4.1 (#65080): the hint names the direct tool without Code Mode, and is left out when neither is offered.
        let direct = system_parts(None, &["opencode_session_move", "shell"], &m, "");
        assert_eq!(direct[2], oc_tools::tools::opencode::SYSTEM_HINT_DIRECT);
        assert_eq!(system_parts(None, &["shell", "edit"], &m, "").len(), 2);
    }

    /// `generate` hooks on a request without history (`llm()`): the identity goes second, or alone, and the
    /// family prompt rewrites the caller's system text only when the agent has none.
    #[test]
    fn stateless_system() {
        let mock = ModelIdentity { id: "m1", name: "Mock One", provider_id: "mock", family: None };
        let identity = "# Your Model\n- Name: Mock One\n- Provider ID: mock\n- Model ID: m1";
        assert_eq!(stateless_parts(Some("Be brief."), false, &["respond"], &mock), ["Be brief.", identity]);
        assert_eq!(stateless_parts(None, false, &[], &mock), [identity]);
        let claude = ModelIdentity { id: "claude-sonnet", name: "Claude", provider_id: "anthropic", family: None };
        let parts = stateless_parts(Some("Be brief."), false, &[], &claude);
        assert_eq!(parts[0], format!("Be brief.\n\n{}", render(ANTHROPIC, &[])));
        assert_eq!(stateless_parts(Some("Be brief."), true, &[], &claude)[0], "Be brief.");
        assert_eq!(stateless_parts(None, false, &[], &claude).len(), 1);
    }

    /// optimize.test.ts "matches Kimi by models.dev family and falls back to the id only without one" (2.6.4, #70123).
    #[test]
    fn matches_kimi_by_family_then_by_id_or_name() {
        let tools: &[&str] = &[];
        let fallback = render(SYSTEM, tools);
        // id, family, display name, and whether the model is Kimi
        let cases: &[(&str, Option<&str>, Option<&str>, bool)] = &[
            ("k3.1-pro", Some("kimi-pro"), None, true),
            ("nw-large", Some("kimi-pro"), None, true),
            ("kimi-latest", None, None, true),
            ("kimi-k2", None, None, true),
            ("custom-deployment", None, Some("Kimi Latest"), true),
            ("qwen/qwen3.8-27b-kimiko", Some("qwen"), None, false),
            ("orca/orcacyber-k3.1-pro", None, None, false),
            ("krea/k3-edit", None, None, false),
            ("gpt-5", Some("gpt"), None, false),
        ];
        for (id, family, name, kimi) in cases {
            let m = ModelIdentity { id, name: name.unwrap_or(id), provider_id: "test", family: *family };
            let text = system_parts(None, tools, &m, "").remove(0);
            let appended = text.starts_with(&fallback) && text.len() > fallback.len();
            if *id == "gpt-5" {
                assert!(!text.contains(KIMI.trim_end()), "{id}");
            } else {
                assert!(text.starts_with(&fallback), "{id}");
                assert_eq!(appended, *kimi, "{id}");
            }
        }
        assert_eq!(
            system_parts(None, tools, &ModelIdentity { id: "kimi-k2", name: "kimi-k2", provider_id: "test", family: None }, "")[0],
            format!("{fallback}\n\n{}", render(KIMI, tools))
        );
    }

    /// optimize.test.ts "selects model-lab prompts through session context hooks" and "appends the Meta prompt for
    /// Muse model IDs" (2.4.3: the GPT-6.2 prompt, Meta's appended; 2.6.4: Kimi's appended).
    #[test]
    fn selects_model_lab_prompts() {
        let tools: &[&str] = &[];
        let base = |id: &str| {
            let family = match id {
                "k3.1-pro" => Some("kimi-pro"),
                "qwen/qwen3.8-27b-kimiko" => Some("qwen"),
                _ => None,
            };
            let m = ModelIdentity { id, name: "Some Model", provider_id: "test", family };
            system_parts(None, tools, &m, "").remove(0)
        };
        let fallback = render(SYSTEM, tools);
        let cases: &[(&str, String)] = &[
            ("gpt-5", render(GPT, tools)),
            ("gpt-4.1", render(GPT, tools)),
            ("gpt-6-astra", render(ASTRA, tools)),
            ("gpt-35-turbo", render(GPT, tools)),
            ("chatgpt-4o-latest", render(GPT, tools)),
            ("gpt-6.1-sol", render(GPT, tools)),
            ("gpt-6-1-sol", render(GPT, tools)),
            ("openai-gpt-61-sol", render(GPT, tools)),
            ("gpt-oss-120b", render(GPT, tools)),
            ("gpt-6.2-sol", render(GPT_6_2, tools)),
            ("gpt-6-2-sol", render(GPT_6_2, tools)),
            ("openai-gpt-62-sol", render(GPT_6_2, tools)),
            ("gpt-6.2-astra", render(GPT_6_2, tools)),
            ("gpt-sol-latest", render(GPT_6_2, tools)),
            ("gpt-latest", render(GPT_6_2, tools)),
            ("gpt-6.3-sol", render(GPT, tools)),
            ("gpt-7", render(GPT, tools)),
            ("gemini-2.5-pro", fallback.clone()),
            ("claude-sonnet-4", format!("{fallback}\n\n{}", render(ANTHROPIC, tools))),
            // 2.6.4 (#70123): Kimi's prompt is appended, by family, else by id.
            ("kimi-k2", format!("{fallback}\n\n{}", render(KIMI, tools))),
            ("k3.1-pro", format!("{fallback}\n\n{}", render(KIMI, tools))),
            ("qwen/qwen3.8-27b-kimiko", fallback.clone()),
            ("orca/orcacyber-k3.1-pro", fallback.clone()),
            ("trinity", render(TRINITY, tools)),
            ("meta/muse-spark-1.1", format!("{fallback}\n\n{}", render(META, tools))),
            ("muse-ember-1.0", format!("{fallback}\n\n{}", render(META, tools))),
            ("llama-3.3", fallback.clone()),
        ];
        for (id, expected) in cases {
            assert_eq!(&base(id), expected, "{id}");
        }
        assert!(!META.contains("{{MODEL_NAME}}"));
    }
}
