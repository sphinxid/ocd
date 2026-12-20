//! The context usage routes' computation (`core/session/context-usage.ts`, 2.4.6 #68429), ported from
//! `session-context-usage.test.ts`. Each scenario is checked as upstream's test checks it, and its full output is
//! compared with what upstream's own code returned for the same rows (`fixtures/context_usage_246.json`, recorded
//! by running a copy of that test in the 2.4.6 checkout that also wrote both results out).

use std::sync::Arc;

use oc_core::context_usage::{self, Environment, GlobalPaths, LiveSelection};
use oc_core::instructions::{self, Read, Source};
use oc_storage::Database;
use serde_json::{json, Value};
use sha2::Digest;

const T0: u64 = 1_700_000_000_000;

fn fixture(name: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!("fixtures/context_usage_246.json")).unwrap();
    all[name].clone()
}

fn mock_global() -> GlobalPaths {
    GlobalPaths { home: "/home/dev".into(), config: "/home/dev/.config/opencode".into() }
}

fn seed_session(db: &Database, id: &str) {
    db.with(|c| {
        c.execute(
            "INSERT INTO project (id, worktree, time_created, time_updated, sandboxes) VALUES ('global', '/project', 0, 0, '[]') ON CONFLICT DO NOTHING",
            [],
        )?;
        c.execute(
            "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, agent, model, time_created, time_updated) \
             VALUES (?1, 'global', ?1, '/project', ?1, 'test', 'build', ?2, 0, 0)",
            rusqlite::params![id, json!({"providerID": "anthropic", "id": "claude-sonnet-4"}).to_string()],
        )
    })
    .unwrap();
}

fn insert_msg(db: &Database, session: &str, seq: i64, id: &str, kind: &str, data: Value) {
    db.with(|c| {
        c.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, 0, 0, ?)",
            rusqlite::params![id, session, kind, seq, data.to_string()],
        )
    })
    .unwrap();
}

/// A blob and its ref, as `SessionBlob` stores them; returns the `media:` uri.
fn seed_blob(db: &Database, session: &str, message: &str, seq: i64, mime: &str, bytes: i64, dims: Option<(i64, i64)>) -> String {
    let raw = format!("blob-{mime}-{bytes}-{seq}");
    let hash = hex::encode(sha2::Sha256::digest(raw.as_bytes()));
    db.with(|c| {
        c.execute(
            "INSERT INTO blob (hash, mime, bytes, width, height, data, time_created) VALUES (?, ?, ?, ?, ?, ?, 0) ON CONFLICT DO NOTHING",
            rusqlite::params![hash, mime, bytes, dims.map(|d| d.0), dims.map(|d| d.1), raw.as_bytes()],
        )?;
        c.execute(
            "INSERT INTO blob_ref (session_id, message_id, hash, seq) VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
            rusqlite::params![session, message, hash, seq],
        )
    })
    .unwrap();
    format!("media:{hash}")
}

fn b64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

fn assistant(tokens: Value, finish: &str, content: Value, created: u64) -> Value {
    json!({
        "agent": "build",
        "model": {"providerID": "anthropic", "id": "claude-sonnet-4"},
        "finish": finish,
        "tokens": tokens,
        "content": content,
        "time": {"created": created, "completed": created + 1},
    })
}

fn run(db: &Database, session: &str, env: &Environment, top_items: Option<i64>, include_text: bool, include_prompt: bool) -> (Value, Value) {
    let loaded = context_usage::load(db, session).unwrap().unwrap();
    let usage = serde_json::to_value(context_usage::usage(&loaded, env, top_items, include_text)).unwrap();
    let raw = serde_json::to_value(context_usage::raw(&loaded, env, include_prompt)).unwrap();
    (usage, raw)
}

fn bucket<'a>(usage: &'a Value, id: &str) -> Option<&'a Value> {
    usage["buckets"].as_array().unwrap().iter().find(|b| b["id"] == id)
}

fn parts(raw: &Value) -> &Vec<Value> {
    raw["parts"].as_array().unwrap()
}

#[test]
fn computes_unscaled_buckets_tool_merges_cache_misses_top_items_and_ref_alignment() {
    let db = Database::memory().unwrap();
    let sid = "ses_slim_core";
    seed_session(&db, sid);

    // A cold instruction baseline with global and local AGENTS.md files and a Code Mode catalog.
    let files = json!([
        {"path": "/home/dev/.config/opencode/AGENTS.md", "content": "Global rules: be concise."},
        {"path": "/project/AGENTS.md", "content": "Local rules: keep PRs small."},
    ]);
    let catalog = json!({"catalog": "execute(code)"});
    let (h_inst, h_cm) = (instructions::hash(&files), instructions::hash(&catalog));
    db.with(|c| {
        c.execute("INSERT INTO instruction_blob (hash, value) VALUES (?, ?), (?, ?)", rusqlite::params![h_inst, files.to_string(), h_cm, catalog.to_string()])?;
        let values = json!({"core/instructions": h_inst, "core/codemode": h_cm}).to_string();
        c.execute(
            "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) VALUES (?, 1, 1, ?, ?)",
            rusqlite::params![sid, values, values],
        )
    })
    .unwrap();

    insert_msg(&db, sid, 1, "msg_u1", "user", json!({
        "text": "Run a quick inspection.",
        "skills": [{"id": "sk_empty", "name": "empty"}, {"id": "sk_audit", "name": "audit", "text": "Always verify token math."}],
        "time": {"created": T0},
    }));
    insert_msg(&db, sid, 2, "msg_sys1", "system", json!({
        "text": "<system-update>Catalog refreshed.</system-update>",
        "metadata": {"instructionSources": ["core/codemode", "core/skill-guidance"]},
        "time": {"created": T0 + 1},
    }));
    let tool = |id: &str, name: &str, input: Value, text: String, metadata: Option<Value>| {
        let mut state = json!({"status": "completed", "input": input, "content": [{"type": "text", "text": text}]});
        if let Some(m) = metadata {
            state["metadata"] = m;
        }
        json!({"type": "tool", "id": id, "name": name, "state": state, "time": {"created": T0 + 2, "ran": T0 + 3, "completed": T0 + 4}})
    };
    // Step 1: the initial request; encrypted reasoning, an execute call (mixed tools: codemode) and two reads.
    insert_msg(&db, sid, 3, "msg_a1", "assistant", assistant(
        json!({"input": 200, "output": 120, "reasoning": 300, "cache": {"read": 800, "write": 100}}),
        "tool-calls",
        json!([
            {"type": "reasoning", "text": "", "native": {"signature": "enc_sig"}},
            tool("call_cm1", "execute", json!({"code": "return await tools.custom.ping()"}), "pong ".repeat(40), Some(json!({"toolCalls": [{"tool": "custom.ping", "input": {}}]}))),
            tool("call_r1", "read", json!({"path": "a.ts"}), "alpha ".repeat(30), None),
            tool("call_r2", "read", json!({"path": "b.ts"}), "beta ".repeat(50), None),
        ]),
        T0 + 2,
    ));
    // Step 2: a cache miss (200 / 2000 < 0.5); its reply comes after the last step, so only raw lists it.
    insert_msg(&db, sid, 4, "msg_a2", "assistant", assistant(
        json!({"input": 1600, "output": 90, "reasoning": 0, "cache": {"read": 200, "write": 200}}),
        "stop",
        json!([{"type": "text", "text": "All done!"}]),
        T0 + 6,
    ));

    let env = Environment { paths: mock_global(), ..Default::default() };
    let (usage, _) = run(&db, sid, &env, Some(1), false, false);
    let (_, raw) = run(&db, sid, &env, None, false, true);

    assert_eq!(usage["prompt"]["source"], "estimated");
    assert_eq!(usage["throughSeq"], 4);
    assert_eq!(usage["compacted"], false);
    assert_eq!(usage["window"]["measured"], 2000);
    assert_eq!(usage["window"]["limit"], 0);
    assert_eq!(usage["window"]["lastOutput"], 90);
    // Unscaled: the total is the buckets' sum, whatever was measured.
    let sum: i64 = usage["buckets"].as_array().unwrap().iter().map(|b| b["tokens"].as_i64().unwrap()).sum();
    assert_eq!(usage["estimatedTotal"], sum);
    assert_eq!(usage["cache"]["misses"], 1);
    assert_eq!(usage["cache"]["last"], json!({"input": 1600, "cacheRead": 200, "cacheWrite": 200}));
    assert_eq!(usage["cache"]["session"], json!({"input": 1800, "cacheRead": 1000, "cacheWrite": 300}));
    assert_eq!(usage["steps"].as_array().unwrap().len(), 2);
    assert_eq!(usage["steps"][0]["seq"], 3);
    assert_eq!(usage["steps"][1]["delta"], 900);

    // Global and local AGENTS.md split, cold.
    assert!(bucket(&usage, "agents_global").unwrap()["tokens"].as_i64().unwrap() > 0);
    assert!(bucket(&usage, "agents_local").unwrap()["tokens"].as_i64().unwrap() > 0);

    // Encrypted reasoning seeded from the step's reasoning tokens (exact in raw; calibrated by step 2 in usage).
    assert_eq!(parts(&raw).iter().find(|p| p["category"] == "reasoning").unwrap()["tokens"], 300);
    assert!(bucket(&usage, "reasoning").unwrap()["tokens"].as_i64().unwrap() > 300);

    // topItems=1 caps the items listed, not the count.
    let files = bucket(&usage, "files").unwrap();
    assert_eq!(files["count"], 2);
    assert_eq!(files["items"].as_array().unwrap().len(), 1);
    assert_eq!(files["items"][0]["label"], "b.ts");

    // The Code Mode call and its result merge by call, with inTok and outTok.
    let cm = bucket(&usage, "codemode").unwrap();
    assert_eq!(cm["count"], 1);
    let (i, o) = (cm["inTok"].as_i64().unwrap(), cm["outTok"].as_i64().unwrap());
    assert!(i > 0 && o > 0);
    assert_eq!(i + o, cm["tokens"].as_i64().unwrap());
    assert_eq!(cm["items"][0]["ref"], json!({"kind": "part", "messageID": "msg_a1", "partID": "call_cm1", "toolName": "execute"}));
    assert_eq!(parts(&raw).iter().filter(|p| p["ref"]["kind"] == "part" && p["ref"]["partID"] == "call_cm1").count(), 2);

    // The reply after the last step is in raw, offsets still sequential.
    assert!(parts(&raw).iter().any(|p| p["ref"]["kind"] == "part" && p["ref"]["messageID"] == "msg_a2"));
    let mut off = 0;
    for p in parts(&raw) {
        assert_eq!(p["offsetTokens"].as_i64().unwrap(), off);
        off += p["tokens"].as_i64().unwrap();
    }
    // Every bucket item's ref is a raw part's ref.
    for b in usage["buckets"].as_array().unwrap() {
        for it in b["items"].as_array().unwrap() {
            if it.get("ref").is_some() {
                assert!(parts(&raw).iter().any(|p| p["ref"] == it["ref"]), "{}", it["ref"]);
            }
        }
    }

    let expected = fixture("slim_core");
    assert_eq!(usage, expected["usage"]);
    assert_eq!(raw, expected["raw"]);
}

#[test]
fn sizes_blob_attachments_and_tool_refs_by_their_rows() {
    let db = Database::memory().unwrap();
    let sid = "ses_slim_media";
    seed_session(&db, sid);
    let img = seed_blob(&db, sid, "msg_u1", 1, "image/png", 12_000, Some((800, 600)));
    let aud_bytes = 65_000;
    let aud = seed_blob(&db, sid, "msg_u1", 1, "audio/mpeg", aud_bytes, None);
    let vid_bytes = 1_500_000;
    let vid = seed_blob(&db, sid, "msg_a1", 2, "video/mp4", vid_bytes, None);

    insert_msg(&db, sid, 1, "msg_u1", "user", json!({
        "text": "Check media.",
        "files": [
            {"mime": "application/octet-stream", "name": "skip.bin", "data": b64("x"), "source": {"type": "inline"}},
            {"mime": "image/png", "name": "shot.png", "uri": img, "source": {"type": "inline"}},
            {"mime": "audio/mpeg", "name": "clip.mp3", "uri": aud, "source": {"type": "inline"}},
        ],
        "time": {"created": T0},
    }));
    insert_msg(&db, sid, 2, "msg_a1", "assistant", assistant(
        json!({"input": 500, "output": 40, "reasoning": 0, "cache": {"read": 0, "write": 0}}),
        "tool-calls",
        json!([{
            "type": "tool", "id": "call_vid", "name": "read",
            "state": {"status": "completed", "input": {"path": "demo.mp4"}, "content": [{"type": "file", "mime": "video/mp4", "name": "demo.mp4", "uri": vid}]},
            "time": {"created": T0 + 1, "ran": T0 + 2, "completed": T0 + 3},
        }]),
        T0 + 1,
    ));
    insert_msg(&db, sid, 3, "msg_a2", "assistant", assistant(
        json!({"input": 600, "output": 20, "reasoning": 0, "cache": {"read": 4000, "write": 0}}),
        "stop",
        json!([{"type": "text", "text": "Looks good."}]),
        T0 + 5,
    ));

    let env = Environment::default();
    let (usage, raw) = run(&db, sid, &env, None, false, false);
    let est = |mime: &str, bytes: u64| oc_core::compaction::estimate_media(mime, (bytes * 4).div_ceil(3) as usize) as i64;
    let expected_tokens = est("image/png", 12_000) + est("audio/mpeg", aud_bytes as u64) + est("video/mp4", vid_bytes as u64);
    assert_eq!(usage["media"]["count"], 3);
    assert_eq!(usage["media"]["bytes"], 12_000 + aud_bytes + vid_bytes);
    assert_eq!(usage["media"]["dims"], json!([{"width": 800, "height": 600, "mime": "image/png"}]));
    let media: i64 = parts(&raw).iter().filter(|p| p["category"] == "media").map(|p| p["tokens"].as_i64().unwrap()).sum();
    assert_eq!(media, expected_tokens);
    assert!(bucket(&usage, "media").unwrap()["tokens"].as_i64().unwrap() > 0);

    let expected = fixture("slim_media");
    assert_eq!(usage, expected["usage"]);
    assert_eq!(raw, expected["raw"]);
}

#[test]
fn respects_the_compaction_boundary_rebuilds_kept_text_and_lists_live_tools() {
    let db = Database::memory().unwrap();
    let sid = "ses_slim_live_comp";
    seed_session(&db, sid);
    insert_msg(&db, sid, 1, "msg_old", "user", json!({"text": "Ancient pre-compaction message.", "time": {"created": T0}}));
    insert_msg(&db, sid, 2, "msg_kept", "user", json!({"text": "Kept tail note for recent-context.", "time": {"created": T0 + 1}}));
    insert_msg(&db, sid, 3, "msg_cmp", "compaction", json!({
        "status": "completed", "reason": "auto", "summary": "Earlier work completed.",
        "metadata": {"keepID": "msg_kept"}, "time": {"created": T0 + 2},
    }));
    insert_msg(&db, sid, 4, "msg_u2", "user", json!({"text": "Continue.", "time": {"created": T0 + 3}}));

    let text = "Instructions from: /home/dev/.config/opencode/AGENTS.md\nGlobal\n\nInstructions from: /project/AGENTS.md\nLocal";
    let source = Source::new(
        "core/instructions",
        Read::Value(Value::String(text.into())),
        |v| v.as_str().map(str::to_string),
        |_, v| v.as_str().map(str::to_string),
        None,
    );
    let schema = || json!({"type": "object"});
    let env = Environment {
        paths: mock_global(),
        live: Some(LiveSelection {
            agent_id: "build".into(),
            agent_system: None,
            sources: Arc::new(vec![source]),
            tools: vec![("execute".into(), "Run JS".into(), schema()), ("skill".into(), "Load skill".into(), schema())],
        }),
        ..Default::default()
    };
    let (usage, _) = run(&db, sid, &env, None, true, false);
    let (_, raw) = run(&db, sid, &env, None, false, true);

    assert_eq!(usage["compacted"], true);
    assert_eq!(usage["compactionCount"], 1);
    assert_eq!(usage["prompt"]["source"], "live");
    assert!(!parts(&raw).iter().any(|p| p["ref"]["messageID"] == "msg_old"));
    let cmp = parts(&raw).iter().find(|p| p["ref"]["kind"] == "compaction").unwrap();
    assert_eq!(cmp["ref"], json!({"kind": "compaction", "messageID": "msg_cmp"}));
    assert!(cmp["chars"].as_u64().unwrap() as usize > "Earlier work completed.".len() + "Kept tail note for recent-context.".len());
    assert!(bucket(&usage, "agents_global").is_some());
    assert!(bucket(&usage, "agents_local").is_some());
    let tools = parts(&raw).iter().find(|p| p["slot"] == "tools").unwrap();
    assert_eq!(tools["ref"], json!({"kind": "tools"}));
    assert_eq!(tools["chars"].as_u64().unwrap() as usize, tools["text"].as_str().unwrap().encode_utf16().count());

    let expected = fixture("slim_live_comp");
    assert_eq!(usage, expected["usage"]);
    assert_eq!(raw, expected["raw"]);
}

#[test]
fn an_unknown_session_has_no_usage() {
    let db = Database::memory().unwrap();
    assert!(context_usage::load(&db, "ses_missing").unwrap().is_none());
}

#[test]
fn ignores_zero_usage_steps_and_keeps_file_indices_across_deduplicated_media() {
    let db = Database::memory().unwrap();
    let sid = "ses_slim_zero_dedupe";
    seed_session(&db, sid);
    let dup_png = "iVBORw0KGgo=";
    let pdf = "JVBERi0xLjQK";
    let u1a = seed_blob(&db, sid, "msg_u1", 1, "image/png", 2048, Some((100, 100)));
    let u1b = seed_blob(&db, sid, "msg_u1", 1, "image/png", 4096, Some((200, 200)));
    let mention = |text: &str, start: u64, end: u64| json!({"text": text, "start": start, "end": end});
    insert_msg(&db, sid, 1, "msg_u1", "user", json!({
        "text": "compare @img.png @pasted.png",
        "files": [
            {"mime": "image/png", "name": "img.png", "data": dup_png, "source": {"type": "inline"}, "mention": mention("@img.png", 8, 16)},
            {"mime": "image/png", "name": "img.png", "data": dup_png, "source": {"type": "inline"}, "mention": mention("@img.png", 8, 16)},
            {"mime": "image/bmp", "name": "skip.bmp", "data": dup_png, "source": {"type": "inline"}},
            {"mime": "application/pdf", "name": "spec.pdf", "data": pdf, "source": {"type": "inline"}},
            {"mime": "image/png", "name": "pasted.png", "uri": u1a, "source": {"type": "inline"}, "mention": mention("@pasted.png", 17, 28)},
            {"mime": "image/png", "name": "pasted.png", "uri": u1b, "source": {"type": "inline"}, "mention": mention("@pasted.png", 17, 28)},
        ],
        "time": {"created": T0},
    }));
    insert_msg(&db, sid, 2, "msg_a1", "assistant", assistant(
        json!({"input": 5000, "output": 100, "reasoning": 400, "cache": {"read": 0, "write": 0}}),
        "tool-calls",
        json!([{"type": "reasoning", "text": ""}, {"type": "text", "text": "working"}]),
        T0 + 1,
    ));
    // A step without usage (the provider left it out) neither erases the measurement nor makes a negative delta.
    insert_msg(&db, sid, 3, "msg_a2", "assistant", assistant(
        json!({"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}),
        "stop",
        json!([{"type": "text", "text": "done"}]),
        T0 + 3,
    ));

    let env = Environment::default();
    let (usage, raw) = run(&db, sid, &env, None, false, false);
    assert_eq!(usage["throughSeq"], 3);
    assert_eq!(usage["window"]["measured"], 5000);
    assert_eq!(usage["steps"].as_array().unwrap().len(), 1);
    assert_eq!(usage["steps"][0]["seq"], 2);
    // Index 1 repeats index 0 (dropped); 2 is skipped; 4 and 5 share a mention but not their bytes (both kept).
    let media: Vec<Value> = parts(&raw)
        .iter()
        .filter(|p| p["category"] == "media")
        .map(|p| json!([p["ref"]["index"], p["title"], p["meta"]]))
        .collect();
    assert_eq!(media, vec![
        json!([0, "img.png", "image/png"]),
        json!([3, "spec.pdf", "application/pdf"]),
        json!([4, "pasted.png", "image/png"]),
        json!([5, "pasted.png", "image/png"]),
    ]);
    assert_eq!(usage["media"]["count"], 4);

    let expected = fixture("slim_zero_dedupe");
    assert_eq!(usage, expected["usage"]);
    assert_eq!(raw, expected["raw"]);
}

/// 2.6.4 (#71264): the first step after a model switch starts the cache afresh: its delta is the whole prompt and
/// it is not counted as a miss.
#[test]
fn a_model_switch_starts_the_cache_afresh() {
    let db = Database::memory().unwrap();
    let sid = "ses_switch";
    seed_session(&db, sid);
    insert_msg(&db, sid, 1, "msg_u1", "user", json!({"text": "First.", "time": {"created": T0}}));
    insert_msg(&db, sid, 2, "msg_a1", "assistant", assistant(
        json!({"input": 200, "output": 10, "reasoning": 0, "cache": {"read": 800, "write": 0}}),
        "stop",
        json!([{"type": "text", "text": "One."}]),
        T0 + 1,
    ));
    insert_msg(&db, sid, 3, "msg_u2", "user", json!({"text": "Second.", "time": {"created": T0 + 2}}));
    let mut switched = assistant(
        json!({"input": 1500, "output": 10, "reasoning": 0, "cache": {"read": 0, "write": 0}}),
        "stop",
        json!([{"type": "text", "text": "Two."}]),
        T0 + 3,
    );
    switched["model"] = json!({"providerID": "openai", "id": "gpt-5"});
    insert_msg(&db, sid, 4, "msg_a2", "assistant", switched);

    let env = Environment { paths: mock_global(), ..Default::default() };
    let (usage, _) = run(&db, sid, &env, None, false, false);
    let steps = usage["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[1]["delta"], 1500);
    assert_eq!(usage["cache"]["misses"], 0);
    assert!(steps[1].get("modelKey").is_none());
}
