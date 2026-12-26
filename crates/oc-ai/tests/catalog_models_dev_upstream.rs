//! Cross-checks ocd's models.dev normalization against upstream's `ModelsDev.decodeSnapshot`, run with
//! Bun on the upstream checkout. Needs `OCD_SCRATCH` (with `src/opencode-2.6.7`, dependencies installed)
//! and `OCD_BUN_PATH`; skipped otherwise.

#![recursion_limit = "256"]

use oc_ai::catalog::models_dev::{
    decode_compiled_snapshot, decode_snapshot, decode_snapshot_for_compile, CompiledSnapshot, Snapshot, COMPILED, SNAPSHOT,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn upstream_core() -> Option<(PathBuf, PathBuf)> {
    let scratch = std::env::var("OCD_SCRATCH").ok()?;
    let bun = PathBuf::from(std::env::var("OCD_BUN_PATH").ok()?);
    let core = PathBuf::from(scratch).join("src/opencode-2.6.7/packages/core/src");
    (core.join("models-dev.ts").is_file() && bun.is_file()).then_some((core, bun))
}

/// `ModelsDev.decodeSnapshot(text)`, or with `compile` `decodeSnapshotForCompile(text)` (`{snapshots, dateCosts}`).
fn upstream_normalize(core: &Path, bun: &Path, catalog: &str, compile: bool) -> Value {
    // In the upstream core package, so `effect` resolves from its packages (Bun never installs them).
    let dir = tempfile::tempdir_in(core.parent().unwrap()).unwrap();
    let script = dir.path().join("normalize.ts");
    std::fs::write(
        &script,
        format!(
            r#"import {{ Effect }} from "effect"
import {{ readFileSync, writeFileSync }} from "node:fs"
const {{ ModelsDev }} = await import({core:?} + "/models-dev.ts")
const text = readFileSync(process.argv[2], "utf8")
const result = await Effect.runPromise(process.argv[4] === "1" ? ModelsDev.decodeSnapshotForCompile(text) : ModelsDev.decodeSnapshot(text))
writeFileSync(process.argv[3], JSON.stringify(result))
"#,
            core = core.display().to_string()
        ),
    )
    .unwrap();
    let input = dir.path().join("catalog.json");
    std::fs::write(&input, catalog).unwrap();
    let output = std::process::Command::new(bun)
        .arg("run")
        .arg("--no-install")
        .arg(&script)
        .arg(&input)
        .arg(dir.path().join("out.json"))
        .arg(if compile { "1" } else { "0" })
        .current_dir(core.parent().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "bun failed: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&std::fs::read(dir.path().join("out.json")).unwrap()).unwrap()
}

/// Numbers compared as f64 (JSON `1` and `1.0` are the same value in JavaScript).
fn numbers(value: Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(items) => Value::Array(items.into_iter().map(numbers).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, numbers(v))).collect()),
        other => other,
    }
}

fn ours(data: &[Snapshot]) -> Value {
    Value::Array(data.iter().map(|s| {
        let mut o = json!({"info": s.info, "models": s.models, "environment": s.environment});
        if let Some(speeds) = &s.speeds {
            o["speeds"] = json!(speeds);
        }
        if let Some(lists) = &s.subscriptions {
            o["subscriptions"] = json!(lists);
        }
        o
    }).collect())
}

fn compare(catalog: &str) {
    let Some((core, bun)) = upstream_core() else {
        eprintln!("upstream 2.6.7 checkout or bun not found (set OCD_SCRATCH and OCD_BUN_PATH); skipping");
        return;
    };
    let expected = numbers(upstream_normalize(&core, &bun, catalog, false));
    let actual = numbers(ours(&decode_snapshot(catalog).unwrap()));
    compare_snapshots(&expected, &actual);
    // As a compiled or cached snapshot (2.4.6, #68631): the prices that depend on the day left at their fallback, and
    // those prices listed.
    let expected = numbers(upstream_normalize(&core, &bun, catalog, true));
    let (snapshots, date_costs) = decode_snapshot_for_compile(catalog).unwrap();
    compare_snapshots(&expected["snapshots"], &numbers(ours(&snapshots)));
    assert_eq!(numbers(json!(date_costs)), expected["dateCosts"]);
}

fn compare_snapshots(expected: &Value, actual: &Value) {
    let (expected, actual) = (expected.as_array().unwrap(), actual.as_array().unwrap());
    assert_eq!(
        actual.iter().map(|p| p["info"]["id"].clone()).collect::<Vec<_>>(),
        expected.iter().map(|p| p["info"]["id"].clone()).collect::<Vec<_>>()
    );
    for (a, e) in actual.iter().zip(expected) {
        assert_eq!(a["info"], e["info"], "provider {}", e["info"]["id"]);
        assert_eq!(a["environment"], e["environment"], "provider {}", e["info"]["id"]);
        // The ChatGPT plan lists attached to `openai` (2.4.1). Upstream's `voices` (realtime models) are not ported:
        // ocd has no voice routes.
        assert_eq!(a.get("subscriptions"), e.get("subscriptions"), "provider {}", e["info"]["id"]);
        // 2.5.1 (#69456): the second list, with service tiers as speeds, on providers that have one.
        assert_eq!(a.get("speeds").is_some(), e.get("speeds").is_some(), "speeds of {}", e["info"]["id"]);
        for list in ["models", "speeds"] {
            let (Some(am), Some(em)) = (a[list].as_array(), e[list].as_array()) else { continue };
            assert_eq!(
                am.iter().map(|m| m["id"].clone()).collect::<Vec<_>>(),
                em.iter().map(|m| m["id"].clone()).collect::<Vec<_>>(),
                "{list} of {}",
                e["info"]["id"]
            );
            for (m, u) in am.iter().zip(em) {
                assert_eq!(m, u, "{list}: model {}/{}", e["info"]["id"], u["id"]);
            }
        }
    }
}

/// `ModelsDev.decodeCompiledSnapshot(compiled, today)` run with Bun on the upstream checkout.
fn upstream_compiled(core: &Path, bun: &Path, today: &str) -> Value {
    let dir = tempfile::tempdir_in(core.parent().unwrap()).unwrap();
    let script = dir.path().join("compiled.ts");
    std::fs::write(
        &script,
        format!(
            r#"import {{ Effect }} from "effect"
import {{ readFileSync, writeFileSync }} from "node:fs"
const {{ ModelsDev }} = await import({core:?} + "/models-dev.ts")
const compiled = JSON.parse(readFileSync(process.argv[2], "utf8"))
const result = await Effect.runPromise(ModelsDev.decodeCompiledSnapshot(compiled, process.argv[4]))
writeFileSync(process.argv[3], JSON.stringify(result))
"#,
            core = core.display().to_string()
        ),
    )
    .unwrap();
    let input = dir.path().join("compiled.json");
    std::fs::write(&input, COMPILED).unwrap();
    let output = std::process::Command::new(bun)
        .arg("run")
        .arg("--no-install")
        .arg(&script)
        .arg(&input)
        .arg(dir.path().join("out.json"))
        .arg(today)
        .current_dir(core.parent().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "bun failed: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&std::fs::read(dir.path().join("out.json")).unwrap()).unwrap()
}

/// The bundled catalog is the compiled snapshot the 2.6.7 release binary embeds (#67369, one flat `dateCosts` list
/// since #68766, each provider's speeds list and the promotions since #69456): ocd decodes it and applies the dated
/// prices and promotions exactly as upstream's `decodeCompiledSnapshot`, on a day before and a day after an
/// introductory price ends, and on one before a promotion that has already ended.
#[test]
fn bundled_compiled_snapshot_decodes_like_upstream() {
    let Some((core, bun)) = upstream_core() else {
        eprintln!("upstream 2.6.7 checkout or bun not found (set OCD_SCRATCH and OCD_BUN_PATH); skipping");
        return;
    };
    let compiled: CompiledSnapshot = serde_json::from_str(COMPILED).unwrap();
    for today in ["2026-11-30", "2026-12-10", "2027-01-15", "2027-03-01"] {
        let expected = numbers(upstream_compiled(&core, &bun, today));
        let actual = numbers(ours(&decode_compiled_snapshot(&compiled, today).unwrap()));
        let (a, e) = (actual.as_array().unwrap(), expected.as_array().unwrap());
        assert_eq!(a.len(), e.len(), "providers ({today})");
        for (a, e) in a.iter().zip(e) {
            // Upstream's `voices` (realtime models) are not ported: ocd has no voice routes.
            let mut e = e.clone();
            e.as_object_mut().unwrap().remove("voices");
            assert_eq!(*a, e, "provider {} ({today})", e["info"]["id"]);
        }
    }
}

#[test]
fn bundled_snapshot_normalizes_like_upstream() {
    compare(SNAPSHOT);
}

/// models.test.ts "lists each service tier as a model of its own" (2.4.3; 2.4.6 removed the speeds and 2.5.1 brings
/// them back as a second list, #69456), with a malformed tier list, tiers on an AI SDK package and tiers priced by
/// overrides.
#[test]
fn service_tiers_normalize_like_upstream() {
    let api = |protocol: &str, package: &str| json!({protocol: {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": package}}});
    let model = |id: &str, extra: Value| {
        let mut m = json!({
            "id": id, "type": "chat", "name": id, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}},
            "api": api("responses", "@opencode/ai/providers/openai/responses"),
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let tiers = |list: Value| json!({"tools": {"supported": true}, "reasoning": {"supported": false}, "service_tier": list});
    let catalog = json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
            "acme-1": model("acme-1", json!({
                "name": "Acme One",
                "capabilities": tiers(json!(["ultrafast", "priority", "flex"])),
                "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}, "multipliers": [
                    {"when": {"service_tier": {"equals": "priority"}}, "factor": 2},
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2020-01-01"}}, "factor": 3},
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2020-01-01"}}, "factor": 6}
                ]},
                "experimental": {"modes": {
                    "fast": {"service_tier": "priority", "body": {"service_tier": "priority"}, "headers": {"x-old": "1"}},
                    "pro": {"body": {"reasoning": {"mode": "pro"}}}
                }}
            })),
            "acme-2": model("acme-2", json!({"capabilities": tiers(json!(["flex"]))})),
            "acme-2-flex": model("acme-2-flex", json!({})),
            "claude": model("claude", json!({"capabilities": tiers(json!(["fast"])), "api": api("messages", "@opencode/ai/providers/anthropic")})),
            "nova": model("nova", json!({"capabilities": tiers(json!(["priority", "ultrafast"])), "api": api("converse", "@opencode/ai/providers/amazon-bedrock")})),
            "kimi": model("kimi", json!({"experimental": {"modes": {"priority": {"body": {"service_tier": "priority"}}}}})),
            "standby": model("standby", json!({"capabilities": tiers(json!(["standby", "custom", "flex"]))})),
            "sdk-tiers": model("sdk-tiers", json!({
                "capabilities": tiers(json!(["priority"])),
                "api": {"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai-compatible"}}}
            })),
            "tier-priced": model("tier-priced", json!({
                "capabilities": tiers(json!(["flex"])),
                "cost": {"text": {
                    "input": {"price": 2.5, "cache": {"read": 0.25}, "overrides": [
                        {"when": {"context": {"gt": 272000}}, "price": 5, "cache": {"read": 0.5}},
                        {"when": {"service_tier": {"equals": "flex"}}, "price": 1.25, "cache": {"read": 0.13}},
                        {"when": {"service_tier": {"equals": "flex"}, "context": {"gt": 272000}}, "price": 2.5, "cache": {"read": 0.25}}
                    ]},
                    "output": {"price": 15, "overrides": [
                        {"when": {"context": {"gt": 272000}}, "price": 22.5},
                        {"when": {"service_tier": {"equals": "flex"}}, "price": 7.5},
                        {"when": {"service_tier": {"equals": "flex"}, "context": {"gt": 272000}}, "price": 11.25}
                    ]}
                }}
            }))
        }}
    })
    .to_string();
    compare(&catalog);
}

#[test]
fn reasoning_fixture_normalizes_like_upstream() {
    compare(include_str!("fixtures/catalog/models-dev-reasoning.json"));
}

#[test]
fn v1_catalog_normalizes_like_upstream() {
    compare(include_str!("fixtures/catalog/models-dev-reasoning-v1.json"));
}

#[test]
fn edge_cases_normalize_like_upstream() {
    let model = |id: &str, extra: Value| {
        let mut m = json!({
            "id": id, "type": "chat", "name": id, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}},
            "api": {"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai-compatible"}}}
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let catalog = json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
            "plain": model("plain", json!({})),
            "family-empty": model("family-empty", json!({"family": "", "status": "beta"})),
            "family-null": model("family-null", json!({"family": null})),
            "status-other": model("status-other", json!({"status": "preview", "release_date": "2025-02"})),
            "reasoning": model("reasoning", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "toggle": true, "effort": ["default", "low", "high"], "budget": {"min": 1024, "max": 32000}}, "temperature": false}, "limit": {"context": 200000, "input": 180000, "output": 64000}})),
            "bad-budget": model("bad-budget", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "budget": {"min": 10.5}}}})),
            "media": model("media", json!({"modalities": {"input": ["text/plain", "image/png", "image/jpeg", "application/pdf", "audio/wav", "video/mp4", "application/json"], "output": ["text", "image/webp"]}})),
            "responses": model("responses", json!({"api": {
                "responses": {"base_url": "https://api.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai"}, "compatibility": {"reasoning_field": "rc", "max_tokens_field": "max_tokens", "media_input": "assets"}},
                "chat-completions": {"base_url": "https://x.acme.test", "sdk": {"aisdk": "@ai-sdk/openai"}}
            }})),
            "bad-compat": model("bad-compat", json!({"api": {"chat-completions": {"base_url": "", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}, "compatibility": {"max_tokens_field": "tokens", "media_input": "elsewhere"}}}})),
            "costly": model("costly", json!({"cost": {
                "text": {
                    "input": {"price": 3, "cache": {"read": 0.3, "explicit": {"write": {"1h": 6, "5m": 3.75}}}, "overrides": [
                        {"when": {"context": {"gte": 200000}}, "price": 6},
                        {"when": {"context": {"gt": 1000000}}, "cache": {"write": 9}},
                        {"when": {"context": {"gt": 5}, "service_tier": {"equals": "x"}}, "price": 1}
                    ]},
                    "output": {"price": 15, "overrides": [{"when": {"context": {"gte": 200000}}, "price": 22.5}, {"when": {"context": {"gt": 300000}}}]}
                },
                "multipliers": [
                    {"when": {"service_tier": {"equals": "flex"}}, "factor": 0.5},
                    {"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": {"input": {"price": 2, "cache": {"read": 2, "write": {"5m": 1.5}}}, "output": 1.7}}}
                ]
            }, "experimental": {"modes": {
                "flex": {},
                "fast": {"service_tier": "priority", "headers": {"x-fast": "1"}},
                "custom": {"cost": {"text": {"input": {"price": 1}, "output": {"price": 2}}}, "body": {"speed": "fast"}},
                "broken": {"headers": {"x": 1}}
            }}})),
            "per-image": model("per-image", json!({"cost": {"text": {"input": {"unit": "image", "price": 1}, "output": {"price": 2}}}})),
            "missing-output": model("missing-output", json!({"cost": {"text": {"input": {"price": 1}}}})),
            "broken": {"id": "broken", "type": "chat"},
            "video": model("video", json!({"type": "video"})),
            "video-xai": model("video-xai", json!({"type": "video", "api": {"videos": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/xai/videos"}}}})),
            "image-no-entry": model("image-no-entry", json!({"type": "image"})),
            "image": model("image", json!({"type": "image", "api": {"images": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible/images"}}}})),
            "tiered": model("tiered", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "service_tier": ["priority", "flex"]},
                "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}, "multipliers": [
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2020-01-01"}}, "factor": 3},
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2020-01-01", "lte": "2999-12-31"}}, "factor": 6},
                    {"when": {"service_tier": {"equals": "flex"}, "date": {"gt": 5}}, "factor": 0.1},
                    {"when": {"service_tier": {"equals": "flex"}, "date": "soon"}, "factor": 0.2},
                    {"when": {"service_tier": {"equals": "flex"}, "region": "eu"}, "factor": 0.3}
                ]},
                "recommended_api": 7,
                "experimental": {"modes": {"ultrafast": {}, "flex": {}, "fast": {"service_tier": "priority"}}}})),
            "bad-tier": model("bad-tier", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "service_tier": "flex"}})),
            "realtime": model("realtime", json!({"type": "realtime", "modalities": {"input": ["audio/pcm"], "output": ["audio/pcm"]},
                "api": {"realtime": {"base_url": "wss://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/acme/realtimes"}}}})),
            // 2.4.3: embedding and transcription models, a realtime model with no API, effort and system update
            // flags, and a service tier priced by overrides instead of a multiplier.
            "embed": model("embed", json!({"type": "embedding", "modalities": {"input": ["text"], "output": ["embedding"]},
                "api": {"embeddings": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible/embeddings"}}}})),
            "embed-no-entry": model("embed-no-entry", json!({"type": "embedding"})),
            "transcribe": model("transcribe", json!({"type": "transcription", "modalities": {"input": ["audio/wav"], "output": ["text"]},
                "api": {"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai-compatible"}},
                    "transcriptions": {"base_url": "https://audio.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/protocols/openai-transcription"}}}})),
            "transcribe-no-entry": model("transcribe-no-entry", json!({"type": "transcription"})),
            "realtime-no-api": model("realtime-no-api", json!({"type": "realtime", "api": {}})),
            "updates": model("updates", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "high"]}, "effort_updates": true, "system_updates": true},
                "api": {"responses": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible-responses"}, "capabilities": {"effort_updates": true, "system_updates": false}}}})),
            "updates-model-only": model("updates-model-only", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "effort_updates": true, "system_updates": true}})),
            "tier-priced": model("tier-priced", json!({"capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "service_tier": ["flex", "priority"]},
                "cost": {"text": {
                    "input": {"price": 2, "cache": {"read": 0.2}, "overrides": [
                        {"when": {"context": {"gt": 200000}}, "price": 4},
                        {"when": {"service_tier": {"equals": "flex"}}, "price": 1, "cache": {"read": 0.1, "write": 1.25}},
                        {"when": {"service_tier": {"equals": "flex"}, "context": {"gt": 200000}}, "price": 2.5},
                        {"when": {"service_tier": {"equals": "priority"}, "context": {"gte": 200000}}, "price": 9}
                    ]},
                    "output": {"price": 8, "overrides": [
                        {"when": {"context": {"gt": 200000}}, "price": 16},
                        {"when": {"service_tier": {"equals": "flex"}}, "price": 4}
                    ]}
                }},
                "experimental": {"modes": {"flex": {}, "priority": {}, "fast": {"service_tier": "priority"}}}})),
            "tier-priced-per-image": model("tier-priced-per-image", json!({"cost": {"text": {
                    "input": {"unit": "image", "price": 2, "overrides": [{"when": {"service_tier": {"equals": "flex"}}, "price": 1}]},
                    "output": {"price": 8}
                }},
                "experimental": {"modes": {"flex": {}}}})),
            "unknown-entry": model("unknown-entry", json!({"api": {"x": {"sdk": {"opencodeai": "@opencode/ai/providers/acme/next"}}, "y": {"base_url": "https://y.test", "sdk": {"aisdk": "@ai-sdk/anthropic"}}}})),
        }},
        "vertex": {"id": "google-vertex", "name": "Vertex", "env": ["GOOGLE_VERTEX_PROJECT"], "models": {
            "gemini": model("gemini", json!({"api": {"gemini": {"base_url": "https://aiplatform.googleapis.com", "sdk": {"opencodeai": "@opencode/ai/providers/google-vertex/gemini"}}}})),
            "glm": model("glm", json!({"api": {"chat-completions": {"base_url": "https://${GOOGLE_VERTEX_ENDPOINT}/v1/projects/${GOOGLE_VERTEX_PROJECT}/locations/${GOOGLE_VERTEX_LOCATION}/endpoints/openapi", "sdk": {"opencodeai": "@opencode/ai/providers/google-vertex/chat"}}}})),
        }},
        "openai": {"id": "openai", "name": "OpenAI", "env": ["OPENAI_API_KEY"], "models": {"gpt-6": model("gpt-6", json!({}))}},
        "openai-codex": {"id": "openai-codex", "name": "Codex", "env": [], "models": {
            "gpt-6": {"id": "gpt-6", "experimental": {"modes": {"fast": {}, "pro": 1}}},
            "gpt-7": {"id": "gpt-7"}
        }},
        "openai-chatgpt": {"id": "openai-chatgpt", "name": "ChatGPT", "env": [], "models": {"bad": {"id": 5}}},
        "empty": {"id": "empty", "name": "Empty", "env": [], "models": {"broken": {"id": 1}}},
        "invalid": {"id": "invalid", "name": 1, "env": [], "models": {}},
    });
    compare(&catalog.to_string());
}

/// 2.5.1's promotions (#69456): a price for a while below the price on the day it ends, on base models (multipliers
/// whose only condition is a date) and on modes and speeds (dated tier multipliers), with the bounds that make none.
#[test]
fn promotions_normalize_like_upstream() {
    let model = |id: &str, extra: Value| {
        let mut m = json!({
            "id": id, "type": "chat", "name": id, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}},
            "api": {"responses": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/responses"}}},
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let priced = |multipliers: Value| json!({"cost": {"text": {"input": {"price": 2, "cache": {"read": 0.2}}, "output": {"price": 10}}, "multipliers": multipliers}});
    let date = |range: Value, factor: Value| json!({"when": {"date": range}, "factor": factor});
    let tier = |tier: &str, range: Value, factor: Value| json!({"when": {"service_tier": {"equals": tier}, "date": range}, "factor": factor});
    let mut tiers = priced(json!([
        tier("priority", json!({"lt": "2999-01-01"}), json!(1)),
        tier("priority", json!({"gte": "2999-01-01"}), json!(2)),
        tier("flex", json!({"lte": "2998-06-30"}), json!(0.25)),
        tier("ultrafast", json!({"lt": "2020-01-01"}), json!(3))
    ]));
    tiers["capabilities"] = json!({"tools": {"supported": true}, "reasoning": {"supported": false}, "service_tier": ["priority", "flex", "ultrafast"]});
    tiers["experimental"] = json!({"modes": {"flex": {}, "fast": {"service_tier": "priority"}, "pro": {"body": {"x": 1}}}});
    let catalog = json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
            "half": model("half", priced(json!([date(json!({"lt": "2999-01-01"}), json!(0.5))]))),
            "free": model("free", priced(json!([date(json!({"lte": "2998-12-31"}), json!(0))]))),
            "rising": model("rising", priced(json!([date(json!({"gte": "2999-01-01"}), json!(2))]))),
            "ended": model("ended", priced(json!([date(json!({"lt": "2020-01-01"}), json!(0.5))]))),
            "steps": model("steps", priced(json!([
                date(json!({"lt": "2998-01-01"}), json!(0.25)),
                date(json!({"gte": "2998-01-01", "lt": "2999-01-01"}), json!(0.5))
            ]))),
            "thirds": model("thirds", priced(json!([date(json!({"lte": "2998-02-28"}), json!({"text": {"input": 0.333}}))]))),
            "empty-bounds": model("empty-bounds", priced(json!([date(json!({"lte": ""}), json!(0.5)), date(json!({"lt": ""}), json!(0.5))]))),
            "two-conditions": model("two-conditions", priced(json!([{"when": {"date": {"lt": "2999-01-01"}, "region": "eu"}, "factor": 0.5}]))),
            "bad-date": model("bad-date", priced(json!([{"when": {"date": {"lt": 5}}, "factor": 0.5}, {"when": {"date": null}, "factor": 0.5}]))),
            "unpriced": model("unpriced", json!({"cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}, "multipliers": [date(json!({"lt": "2999-01-01"}), json!(0.5))]}})),
            "tiers": model("tiers", tiers),
        }},
    });
    compare(&catalog.to_string());
}

/// 2.6.4's models.dev v9 cases (models.test.ts): subscription lists with modalities, declared default variants (also
/// on speeds), interactions-images routing, transcription entrypoints, a v1 provider beside v2 ones and promotion
/// dates that aren't days.
#[test]
fn v9_cases_normalize_like_upstream() {
    let model = |id: &str, extra: Value| {
        let mut m = json!({
            "id": id, "type": "chat", "name": id, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}},
            "limit": {"context": 128000, "output": 8192},
            "api": {"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}}}
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let api = |protocol: &str, base: &str, package: &str| json!({protocol: {"base_url": base, "sdk": {"opencodeai": package}}});
    let reasoning = |extra: Value| {
        let mut r = json!({"supported": true});
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        json!({"tools": {"supported": true}, "reasoning": r, "service_tier": ["priority"]})
    };
    let effort = json!(["low", "medium", "high"]);
    let image = |extra: Value| {
        let mut m = json!({"type": "image", "modalities": {"input": ["text", "image/png"], "output": ["image/png"]}});
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let google = "https://generativelanguage.googleapis.com/v1beta";
    let priced = |id: &str, lte: &str| {
        model(id, json!({"cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}, "multipliers": [{"when": {"date": {"lte": lte}}, "factor": 0.5}]}}))
    };
    let list = |id: &str, models: Value| json!({"id": id, "name": id, "env": ["CHATGPT_ACCESS_TOKEN"], "models": models});
    let catalog = json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
            "precise": model("precise", json!({"capabilities": reasoning(json!({"effort": effort, "default": {"type": "effort", "value": "high"}}))})),
            "toggle": model("toggle", json!({
                "capabilities": reasoning(json!({"toggle": true, "default": {"type": "toggle", "value": false}})),
                "api": api("chat-completions", "https://api.acme.test/v1", "@opencode/ai/providers/deepseek")
            })),
            "unavailable": model("unavailable", json!({"capabilities": reasoning(json!({"effort": effort, "default": {"type": "effort", "value": "max"}}))})),
            "unknown": model("unknown", json!({"capabilities": reasoning(json!({"effort": effort}))})),
            "embed": model("embed", json!({"type": "embedding", "api": api("embeddings", "https://api.acme.test/v1", "@opencode/ai/providers/openai-compatible/embeddings")})),
            "transcribe": model("transcribe", json!({"type": "transcription", "modalities": {"input": ["audio/wav"], "output": ["text"]},
                "api": api("transcriptions", "https://api.acme.test/v1", "@opencode/ai/providers/openai-compatible/transcriptions")})),
            "transcribe-chat": model("transcribe-chat", json!({"type": "transcription", "modalities": {"input": ["audio/wav"], "output": ["text"]},
                "api": api("chat-completions", "https://api.acme.test/v1", "@opencode/ai/providers/alibaba/chat")})),
            "transcribe-both": model("transcribe-both", json!({"type": "transcription", "api": {
                "chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}},
                "transcriptions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/transcriptions"}}
            }})),
            "transcribe-realtime": model("transcribe-realtime", json!({"type": "transcription",
                "api": api("realtime", "wss://api.acme.test/v1", "@opencode/ai/providers/openai/transcriptions")})),
            "transcribe-unloadable": model("transcribe-unloadable", json!({"type": "transcription",
                "api": api("transcriptions", "https://api.acme.test/v1", "@opencode/ai/providers/elevenlabs")})),
            "speak": model("speak", json!({"type": "speech", "modalities": {"input": ["text"], "output": ["audio/mpeg"]},
                "api": api("speech", "https://api.acme.test/v1", "@opencode/ai/providers/openai-compatible/speech")})),
            "invalid": priced("invalid", "not-a-date"),
            "overflow": priced("overflow", "+275760-09-13"),
            "free": priced("free", "2998-12-31")
        }},
        "legacy": {"id": "legacy", "name": "Legacy", "env": ["LEGACY_API_KEY"], "npm": "@ai-sdk/openai-compatible", "api": "https://api.legacy.test/v1",
            "models": {"legacy-1": {"id": "legacy-1", "name": "Legacy One", "release_date": "2026-01-01", "tool_call": true}}},
        "google": {"id": "google", "name": "Google", "doc": "https://ai.google.dev", "env": ["GEMINI_API_KEY"], "models": {
            "paper-volcano-eap": model("paper-volcano-eap", image(json!({"api": api("interactions", google, "@opencode/ai/providers/google/interactions-images")}))),
            "gemini-nano-banana-3": model("gemini-nano-banana-3", image(json!({"api": {
                "images": {"base_url": google, "sdk": {"opencodeai": "@opencode/ai/providers/google/images"}},
                "interactions": {"base_url": google, "sdk": {"opencodeai": "@opencode/ai/providers/google/interactions-images"}}
            }}))),
            "gemini-nano-banana-explicit": model("gemini-nano-banana-explicit", image(json!({"recommended_api": "interactions", "api": {
                "images": {"base_url": google, "sdk": {"opencodeai": "@opencode/ai/providers/google/images"}},
                "interactions": {"base_url": google, "sdk": {"opencodeai": "@opencode/ai/providers/google/interactions-images"}}
            }})))
        }},
        "google-vertex": {"id": "google-vertex", "name": "Vertex", "doc": "https://cloud.google.com/vertex-ai", "env": ["GOOGLE_VERTEX_PROJECT"], "models": {
            "paper-volcano-eap": model("paper-volcano-eap", image(json!({"api": api("interactions",
                "https://${GOOGLE_VERTEX_ENDPOINT}/v1beta1/projects/${GOOGLE_VERTEX_PROJECT}/locations/${GOOGLE_VERTEX_LOCATION}",
                "@opencode/ai/providers/google-vertex/interactions-images")})))
        }},
        "openai": {"id": "openai", "name": "OpenAI", "env": ["OPENAI_API_KEY"], "models": {"gpt-6": model("gpt-6", json!({}))}},
        "openai-codex": list("openai-codex", json!({"gpt-6": model("gpt-6", json!({
            "modalities": {"input": ["text", "audio/wav", "audio/mpeg"], "output": ["text"]},
            "experimental": {"modes": {"fast": {}}}
        }))})),
        "openai-chatgpt": list("openai-chatgpt", json!({"gpt-6": model("gpt-6", json!({}))}))
    })
    .to_string();
    compare(&catalog);
}

/// 2.6.7's models.dev v10 cases (#74258): each API's own `capabilities.reasoning` decides the variants and the default
/// variant (a Responses route's `disabled` effort is the Persistent variant, a Chat Completions route offers fewer
/// efforts), also on speeds and on the gateways' Responses packages; an API whose reasoning doesn't decode is skipped.
#[test]
fn v10_cases_normalize_like_upstream() {
    let model = |id: &str, extra: Value| {
        let mut m = json!({
            "id": id, "type": "chat", "name": id, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "medium", "high", "max"],
                "default": {"type": "effort", "value": "max"}}},
            "limit": {"context": 128000, "output": 8192},
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let api = |package: &str, reasoning: Value| {
        let mut entry = json!({"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": package}});
        if !reasoning.is_null() {
            entry["capabilities"] = json!({"reasoning": reasoning});
        }
        entry
    };
    let disabled = json!({"supported": true, "effort": ["low", "high", "disabled"], "default": {"type": "effort", "value": "high"}});
    let catalog = json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
            "responses": model("responses", json!({"api": {"responses": api("@opencode/ai/providers/openai/responses", disabled.clone())}})),
            "open": model("open", json!({"api": {"responses": api("@opencode/ai/providers/openai-compatible/responses", disabled.clone())}})),
            "chat": model("chat", json!({"api": {"chat-completions": api("@opencode/ai/providers/openai/chat", json!({"supported": true, "effort": ["low", "high"]}))}})),
            "inherits": model("inherits", json!({"api": {"responses": api("@opencode/ai/providers/openai/responses", Value::Null)}})),
            "off": model("off", json!({"api": {"responses": api("@opencode/ai/providers/openai/responses", json!({"supported": false}))}})),
            "broken": model("broken", json!({"api": {
                "responses": api("@opencode/ai/providers/openai/responses", json!({"supported": "yes"})),
                "chat-completions": api("@opencode/ai/providers/openai/chat", json!({"supported": true, "effort": ["medium"]}))
            }})),
            "tiers": model("tiers", json!({
                "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low"]}, "service_tier": ["priority", "flex"]},
                "api": {"responses": api("@opencode/ai/providers/openai/responses", disabled.clone())}
            })),
            "messages": model("messages", json!({"api": {"messages": api("@opencode/ai/providers/anthropic", json!({"supported": true, "effort": ["low", "disabled"]}))}}))
        }}
    })
    .to_string();
    compare(&catalog);
}
