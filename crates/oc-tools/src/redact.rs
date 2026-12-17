//! Secret redaction (`core/src/env-secret/redact.ts`, 2.5.1 #68325): scrubs the values of environment secrets, and
//! the common encodings of them, from tool and shell output.
//!
//! Each secret registers its raw value, the value trimmed, its base64 (also of the value with a trailing newline, as
//! `echo "$KEY" | base64` encodes it), base64url, JSON-escaped and URL-encoded forms (upper- and lower-case hex). A
//! form shorter than six characters is skipped so ports and booleans are not mangled. Longer needles win over any
//! shorter one they contain. Lengths are counted in UTF-16 code units, as JavaScript counts them.

use std::collections::HashMap;

use aho_corasick::{AhoCorasick, MatchKind};
use base64::Engine;
use serde_json::Value;

const MIN_SECRET_LENGTH: usize = 6;

/// A redactor over a set of secret values. [`Redactor::noop`] (no secrets) changes nothing.
#[derive(Clone, Default)]
pub struct Redactor {
    matcher: Option<AhoCorasick>,
    /// Replacement of each needle, by needle index (longest first).
    replacements: Vec<String>,
    max_needle_length: usize,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the needles: they are the secrets.
        f.debug_struct("Redactor").field("active", &self.active()).field("needles", &self.replacements.len()).finish()
    }
}

fn js_length(s: &str) -> usize {
    s.encode_utf16().count()
}

impl Redactor {
    /// A redactor that changes nothing (`active: false`).
    pub fn noop() -> Redactor {
        Redactor::default()
    }

    /// `EnvSecretRedact.create(secrets, retired)`: `secrets` as name and value pairs in order, then the values
    /// retired (rotated or removed) while this server runs.
    pub fn new<'a>(secrets: impl IntoIterator<Item = (&'a str, &'a str)>, retired: impl IntoIterator<Item = (&'a str, &'a str)>) -> Redactor {
        let mut order: Vec<String> = Vec::new();
        let mut needles: HashMap<String, String> = HashMap::new();
        let mut register = |name: &str, raw: &str| {
            let replacement = format!("[REDACTED:{name}]");
            for candidate in variants(raw) {
                if js_length(&candidate) < MIN_SECRET_LENGTH || needles.contains_key(&candidate) {
                    continue;
                }
                order.push(candidate.clone());
                needles.insert(candidate, replacement.clone());
            }
        };
        for (name, raw) in secrets {
            register(name, raw);
        }
        for (name, raw) in retired {
            register(name, raw);
        }
        if order.is_empty() {
            return Redactor::noop();
        }
        // Match longest needles first so a longer secret wins over any shorter substring (a stable sort, as
        // `toSorted`).
        order.sort_by_key(|needle| std::cmp::Reverse(js_length(needle)));
        let max_needle_length = order.first().map(|n| js_length(n)).unwrap_or(0);
        let matcher = AhoCorasick::builder().match_kind(MatchKind::LeftmostFirst).build(&order).ok();
        let replacements = order.iter().map(|needle| needles[needle].clone()).collect();
        Redactor { matcher, replacements, max_needle_length }
    }

    /// Whether any secret is registered.
    pub fn active(&self) -> bool {
        self.matcher.is_some()
    }

    /// The longest needle's length: how much a reader of output still being written holds back.
    pub fn max_needle_length(&self) -> usize {
        self.max_needle_length
    }

    /// Replaces every secret in `input` with `[REDACTED:<NAME>]`.
    pub fn text(&self, input: &str) -> String {
        let Some(matcher) = &self.matcher else { return input.to_string() };
        if js_length(input) < MIN_SECRET_LENGTH {
            return input.to_string();
        }
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for found in matcher.find_iter(input) {
            out.push_str(&input[last..found.start()]);
            out.push_str(&self.replacements[found.pattern().as_usize()]);
            last = found.end();
        }
        out.push_str(&input[last..]);
        out
    }

    /// Scrubs `body` using `prefix` and `suffix` context so secrets straddling chunk boundaries are still redacted.
    /// When `emit_leading` is false (streaming or paginated reads), a secret that began inside `prefix` was already
    /// redacted in the preceding chunk, so its tail in `body` is dropped; when true (tail-only windows), its tail is
    /// replaced with `[REDACTED:<NAME>]`.
    pub fn window(&self, prefix: &str, body: &str, suffix: &str, emit_leading: bool) -> String {
        let Some(matcher) = &self.matcher else { return body.to_string() };
        if body.is_empty() {
            return String::new();
        }
        let full = format!("{prefix}{body}{suffix}");
        if js_length(&full) < MIN_SECRET_LENGTH {
            return body.to_string();
        }
        let body_start = prefix.len();
        let body_end = body_start + body.len();
        let mut out = String::new();
        let mut cursor = body_start;
        for found in matcher.find_iter(&full) {
            let (start, end) = (found.start(), found.end());
            if end <= body_start {
                continue;
            }
            if start >= body_end {
                break;
            }
            let clamped_start = start.max(cursor);
            let clamped_end = end.min(body_end);
            if clamped_start > cursor {
                out.push_str(&full[cursor..clamped_start]);
            }
            if start >= body_start || emit_leading {
                out.push_str(&self.replacements[found.pattern().as_usize()]);
            }
            cursor = cursor.max(clamped_end);
        }
        if cursor < body_end {
            out.push_str(&full[cursor..body_end]);
        }
        out
    }

    /// Scrubs every string in a JSON value, object keys included.
    pub fn value(&self, input: &Value) -> Value {
        if !self.active() {
            return input.clone();
        }
        match input {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(items) => Value::Array(items.iter().map(|item| self.value(item)).collect()),
            Value::Object(map) => {
                let mut next = serde_json::Map::new();
                for (key, item) in map {
                    next.insert(self.text(key), self.value(item));
                }
                Value::Object(next)
            }
            other => other.clone(),
        }
    }
}

/// The forms of a secret value that are scrubbed.
fn variants(raw: &str) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut add = |candidate: String| {
        if js_length(&candidate) >= MIN_SECRET_LENGTH && !result.contains(&candidate) {
            result.push(candidate);
        }
    };
    add(raw.to_string());
    let trimmed = crate::util::js::trim(raw);
    if trimmed != raw {
        add(trimmed.to_string());
    }
    let standard = base64::engine::general_purpose::STANDARD;
    add(standard.encode(raw.as_bytes()));
    add(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes()));
    // Common `echo "$KEY" | base64` form appends a trailing newline before encoding.
    add(standard.encode(format!("{raw}\n").as_bytes()));
    let json_escaped = serde_json::to_string(raw).unwrap_or_default();
    let json_escaped = &json_escaped[1..json_escaped.len() - 1];
    if json_escaped != raw {
        add(json_escaped.to_string());
    }
    let encoded = encode_uri_component(raw);
    if encoded != raw {
        let lower = lower_hex(&encoded);
        add(encoded.clone());
        if lower != encoded {
            add(lower);
        }
    }
    result
}

/// `encodeURIComponent`: every byte of the UTF-8 encoding but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` as `%XX`.
fn encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Each `%XX` escape with lower-case hex digits.
fn lower_hex(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = String::with_capacity(encoded.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            out.push('%');
            out.push((bytes[i + 1] as char).to_ascii_lowercase());
            out.push((bytes[i + 2] as char).to_ascii_lowercase());
            i += 3;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// env-secret.test.ts "scrubs exact, base64, base64+newline, base64url, JSON-escaped, and URL-encoded secret
    /// values".
    #[test]
    fn scrubs_exact_base64_base64_newline_base64url_json_escaped_and_url_encoded_values() {
        let raw = "sk_live+abc/123=\"xyz\"";
        let standard = base64::engine::general_purpose::STANDARD;
        let b64 = standard.encode(raw);
        let b64_newline = standard.encode(format!("{raw}\n"));
        let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let json_escaped = serde_json::to_string(raw).unwrap();
        let json_escaped = &json_escaped[1..json_escaped.len() - 1];
        let encoded = encode_uri_component(raw);
        assert_eq!(encoded, "sk_live%2Babc%2F123%3D%22xyz%22");
        let lower = lower_hex(&encoded);
        assert_eq!(lower, "sk_live%2babc%2f123%3d%22xyz%22");

        let redactor = Redactor::new([("ELEVENLABS_API_KEY", raw), ("TINY", "8080")], []);
        assert!(redactor.active());
        assert_eq!(redactor.text(&format!("raw={raw}")), "raw=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("b64={b64}")), "b64=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("b64nl={b64_newline}")), "b64nl=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("b64url={b64url}")), "b64url=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("json={json_escaped}")), "json=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("url={encoded}")), "url=[REDACTED:ELEVENLABS_API_KEY]");
        assert_eq!(redactor.text(&format!("urlLower={lower}")), "urlLower=[REDACTED:ELEVENLABS_API_KEY]");
        // Values shorter than 6 chars are skipped so ports/booleans are not mangled.
        assert_eq!(redactor.text("port 8080 stays"), "port 8080 stays");
    }

    /// env-secret.test.ts "replaces longest match first, scrubs object keys & retired values, and handles chunk
    /// boundaries".
    #[test]
    fn replaces_longest_match_first_scrubs_object_keys_and_retired_values_and_handles_chunk_boundaries() {
        let redactor = Redactor::new(
            [("SHORT_KEY", "secret_token"), ("LONG_KEY", "secret_token_extended_999")],
            [("OLD_KEY", "retired_secret_value_123")],
        );
        assert_eq!(redactor.text("value=secret_token_extended_999"), "value=[REDACTED:LONG_KEY]");
        assert_eq!(redactor.text("old=retired_secret_value_123"), "old=[REDACTED:OLD_KEY]");

        let nested = json!({
            "ok": true,
            "secret_token": { "header": "Bearer secret_token", "list": ["clean", "secret_token_extended_999"] },
        });
        assert_eq!(
            redactor.value(&nested),
            json!({
                "ok": true,
                "[REDACTED:SHORT_KEY]": { "header": "Bearer [REDACTED:SHORT_KEY]", "list": ["clean", "[REDACTED:LONG_KEY]"] },
            })
        );

        // Chunk boundary: the secret straddles chunk 1 and chunk 2.
        let chunk1 = redactor.window("", "pre secret_", "token post", false);
        let chunk2 = redactor.window("pre secret_", "token post", "", false);
        assert_eq!(format!("{chunk1}{chunk2}"), "pre [REDACTED:SHORT_KEY] post");

        // A tail window starting mid-secret emits the leading redaction.
        assert_eq!(redactor.window("pre secret_", "token post", "", true), "[REDACTED:SHORT_KEY] post");
    }

    #[test]
    fn a_redactor_without_secrets_changes_nothing() {
        // Every form of a two-character value is under six characters: nothing to scrub.
        let redactor = Redactor::new([("SHORT", "ab")], []);
        assert!(!redactor.active());
        assert_eq!(redactor.max_needle_length(), 0);
        assert_eq!(redactor.text("ab and YWI= and more"), "ab and YWI= and more");
        assert_eq!(redactor.window("a", "ab", "b", true), "ab");
        // A five-character value is too short itself, but not its base64 forms.
        let redactor = Redactor::new([("SHORT", "abc12")], []);
        assert_eq!(redactor.text("abc12 YWJjMTI= YWJjMTIK"), "abc12 [REDACTED:SHORT] [REDACTED:SHORT]");
    }

    /// The trimmed value is a needle of its own, and the longest needle sets how much a live reader holds back.
    #[test]
    fn trims_and_measures_needles() {
        let redactor = Redactor::new([("PADDED", "  padded_value\n")], []);
        assert_eq!(redactor.text("x=padded_value;"), "x=[REDACTED:PADDED];");
        // base64 of the value with the extra newline is the longest form.
        let longest = base64::engine::general_purpose::STANDARD.encode("  padded_value\n\n").len();
        assert_eq!(redactor.max_needle_length(), longest);
        // Debug output never shows a needle.
        assert!(!format!("{redactor:?}").contains("padded_value"));
    }
}
