//! Session search (`sqlite_fts`): ports `session-search-index.test.ts`, `session-search.test.ts` and
//! `session-search-build.test.ts` (2.4.5) over an in-memory database with every migration applied.

use oc_core::session_search::index::{self, Ensured, Layout, Stored};
use oc_core::session_search::search::{self, ReadInput, SearchError, SearchInput};
use oc_storage::Database;
use serde_json::{json, Value};
use sha2::Digest;

fn database() -> Database {
    let db = Database::memory().unwrap();
    db.with(|c| c.execute("INSERT INTO project (id, worktree, sandboxes, time_created, time_updated) VALUES ('global', '/project', '[]', 0, 0)", []))
        .unwrap();
    db
}

fn exec(db: &Database, sql: &str) {
    db.with(|c| c.execute_batch(sql)).unwrap();
}

struct S<'a> {
    id: &'a str,
    title: Option<&'a str>,
    directory: &'a str,
    parent: Option<&'a str>,
    created: i64,
    updated: i64,
}

impl Default for S<'_> {
    fn default() -> Self {
        S { id: "", title: None, directory: "/project", parent: None, created: NOW, updated: NOW }
    }
}

fn add(db: &Database, s: S) {
    db.with(|c| {
        c.execute(
            "INSERT INTO session_v2 (id, project_id, parent_id, slug, directory, title, version, time_created, time_updated) VALUES (?1, 'global', ?2, ?1, ?3, ?4, 'test', ?5, ?6)",
            rusqlite::params![s.id, s.parent, s.directory, s.title, s.created, s.updated],
        )
    })
    .unwrap();
}

fn add_session(db: &Database, id: &str, title: Option<&str>) {
    add(db, S { id, title, ..Default::default() });
}

/// Inserts messages given as `{type, id, ...}` the way the projector stores them (data without id and type).
fn add_messages(db: &Database, session: &str, messages: &[Value], from: i64) {
    for (i, m) in messages.iter().enumerate() {
        let message: oc_schema::Message = serde_json::from_value(m.clone()).unwrap_or_else(|e| panic!("{e}: {m}"));
        let created = m["time"]["created"].as_i64().unwrap_or(1000);
        db.with(|c| {
            c.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![message.id(), session, m["type"].as_str().unwrap(), from + i as i64, created, created, message.to_row_data()],
            )
        })
        .unwrap();
    }
}

fn add_parts(db: &Database, session: &str, message: &str, parts: &[Value]) {
    for (ordinal, part) in parts.iter().enumerate() {
        db.with(|c| {
            c.execute(
                "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, 1, 1, ?)",
                rusqlite::params![message, session, ordinal as i64, part["type"].as_str().unwrap(), part.get("id").and_then(Value::as_str), part.to_string()],
            )
        })
        .unwrap();
    }
}

fn rewrite(db: &Database, m: &Value) {
    let message: oc_schema::Message = serde_json::from_value(m.clone()).unwrap();
    db.with(|c| {
        c.execute(
            "UPDATE session_message SET type = ?, data = ? WHERE id = ?",
            rusqlite::params![m["type"].as_str().unwrap(), message.to_row_data(), message.id()],
        )
    })
    .unwrap();
}

const NOW: i64 = 1_795_176_000_000; // 2026-11-20T12:00:00Z
const DAY: i64 = 86_400_000;

fn id(v: &str) -> String {
    format!("msg_{v}")
}

fn user(v: &str, text: &str) -> Value {
    user_at(v, text, 1000)
}

fn user_at(v: &str, text: &str, created: i64) -> Value {
    json!({"type": "user", "id": id(v), "text": text, "time": {"created": created}})
}

fn assistant(v: &str, content: Value, completed: bool) -> Value {
    assistant_at(v, content, completed, 1000)
}

fn assistant_at(v: &str, content: Value, completed: bool, created: i64) -> Value {
    let time = if completed { json!({"created": created, "completed": created}) } else { json!({"created": created}) };
    json!({"type": "assistant", "id": id(v), "agent": "build", "model": {"id": "model", "providerID": "provider"}, "content": content, "time": time})
}

fn text(v: &str) -> Value {
    json!({"type": "text", "text": v})
}

fn tool(call: &str, output: &str) -> Value {
    json!({"type": "tool", "id": call, "name": "bash",
        "state": {"status": "completed", "input": {"command": format!("{output}input")}, "content": [{"type": "text", "text": output}]},
        "time": {"created": 1000}})
}

fn build(db: &Database, limit: Option<usize>) {
    while !index::build_chunk(db, limit, false).unwrap() {}
}

fn write_state(db: &Database, patch: Value) {
    let mut value = match index::state(db).unwrap() {
        Some(Stored::State(s)) => s.to_value(),
        _ => json!({"version": index::VERSION, "layout": "compact", "status": "building", "phase": "titles", "processed": 0, "total": 0, "skipped": 0}),
    };
    for (k, v) in patch.as_object().unwrap() {
        if v.is_null() {
            value.as_object_mut().unwrap().remove(k);
        } else {
            value[k] = v.clone();
        }
    }
    db.with(|c| {
        c.execute(
            "INSERT INTO kv (key, value, time_created, time_updated) VALUES ('session.search', ?1, 0, 0) ON CONFLICT(key) DO UPDATE SET value = ?1",
            [value.to_string()],
        )
    })
    .unwrap();
}

/// Creates the index in `layout` and builds it. A `text` index stands in for an SQLite without contentless_delete.
fn create_index(db: &Database, layout: Layout) {
    if layout == Layout::Text {
        write_state(db, json!({"layout": "text"}));
    }
    match index::ensure(db).unwrap() {
        Ensured::Ready(state) => assert_eq!(state.layout, layout),
        other => panic!("{other:?}"),
    }
    build(db, None);
}

/// Sources matching any word of `query`.
fn find(db: &Database, query: &str) -> Vec<String> {
    let expression = query.split(' ').map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" OR ");
    let mut rows: Vec<String> = db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT document.source_id AS source FROM session_search JOIN session_search_document AS document ON document.id = session_search.rowid WHERE session_search MATCH ?",
            )?;
            s.query_map([expression], |r| r.get(0))?.collect()
        })
        .unwrap();
    rows.sort();
    rows
}

/// Sources with an index entry.
fn documents(db: &Database) -> Vec<String> {
    db.with(|c| {
        let mut s = c.prepare(
            "SELECT document.source_id AS source FROM session_search_document AS document JOIN session_search_docsize AS size ON size.id = document.id ORDER BY document.source_id",
        )?;
        s.query_map([], |r| r.get(0))?.collect()
    })
    .unwrap()
}

fn fts_writes(db: &Database) -> (i64, i64) {
    db.with(|c| c.query_row("SELECT count(*), coalesce(sum(length(block)), 0) FROM session_search_data", [], |r| Ok((r.get(0)?, r.get(1)?))))
        .unwrap()
}

fn state(db: &Database) -> index::State {
    match index::state(db).unwrap() {
        Some(Stored::State(s)) => s,
        other => panic!("{other:?}"),
    }
}

// ---- SessionSearchIndex ----------------------------------------------------------------------

#[test]
fn decides_for_every_message_type_whether_it_is_indexed() {
    let types: Vec<&str> = index::MESSAGE_TYPES.iter().map(|(t, _)| *t).collect();
    for kind in ["user", "assistant", "compaction", "agent-switched", "model-switched", "location-switched", "synthetic", "system", "skill", "shell", "idle"] {
        assert!(types.contains(&kind), "{kind}");
    }
    assert_eq!(types.len(), 11);
}

/// The SQL is upstream's byte for byte: the hashes are 2.4.5's, so an index either version built is reused by the
/// other.
#[test]
fn pins_its_sql_to_version() {
    let db = database();
    let hash = |layout: Layout| {
        create_index(&db, layout);
        let rows: Vec<String> = db
            .with(|c| {
                let mut s = c.prepare("SELECT sql FROM sqlite_master WHERE name GLOB 'session_search*' AND sql IS NOT NULL ORDER BY name")?;
                s.query_map([], |r| r.get(0))?.collect()
            })
            .unwrap();
        hex::encode(sha2::Sha256::digest(rows.join("\n").as_bytes()))
    };
    assert_eq!(index::VERSION, 1);
    assert_eq!(hash(Layout::Compact), "2e71a11e28e2a65887e43b78786ab1b19d4c2f57f758008f7c8aa13a8a13ca36");
    assert_eq!(hash(Layout::Text), "26eb886bf1c5d1098ded9280ba792b37c46bdb8fd3ed2d81b4efc8f6ad0f8437");
}

#[test]
fn indexes_the_title_once_user_text_finished_assistant_text_and_completed_summaries_only() {
    let db = database();
    add_session(&db, "ses_search_a", Some("Titleword session"));
    let compaction = |v: &str, status: Value| {
        let mut m = json!({"type": "compaction", "id": id(v), "reason": "auto", "time": {"created": 1000}});
        for (k, val) in status.as_object().unwrap() {
            m[k] = val.clone();
        }
        m
    };
    add_messages(
        &db,
        "ses_search_a",
        &[
            json!({"type": "user", "id": id("01"), "text": "userword", "time": {"created": 1000},
                "files": [{"data": "", "mime": "text/plain", "source": {"type": "inline"}, "name": "attachmentword.txt"}]}),
            assistant("02", json!([{"type": "reasoning", "text": "reasoningword"}, tool("call_1", "toolword"), text("assistantword")]), true),
            assistant("03", json!([text("inlineword")]), true),
            compaction("04", json!({"status": "completed", "summary": "summaryword"})),
            compaction("05", json!({"status": "running", "summary": "draftword"})),
            compaction("06", json!({"status": "failed", "error": {"type": "unknown", "message": "failedword"}})),
            json!({"type": "synthetic", "id": id("07"), "text": "syntheticword", "time": {"created": 1000}}),
            json!({"type": "system", "id": id("08"), "text": "systemword", "time": {"created": 1000}}),
            json!({"type": "skill", "id": id("09"), "skill": "skillword", "name": "skillword", "text": "skillword", "time": {"created": 1000}}),
        ],
        1,
    );
    // Part rows and inline content left in the same message are both read.
    add_parts(&db, "ses_search_a", &id("03"), &[text("partword"), tool("call_2", "parttool")]);
    create_index(&db, Layout::Compact);

    assert_eq!(find(&db, "titleword"), ["ses_search_a"]);
    assert_eq!(find(&db, "userword"), [id("01")]);
    assert_eq!(find(&db, "assistantword"), [id("02")]);
    assert_eq!(find(&db, "inlineword partword"), [id("03")]);
    assert_eq!(find(&db, "summaryword"), [id("04")]);
    assert!(find(&db, "attachmentword reasoningword toolword toolwordinput bash parttool draftword failedword syntheticword systemword skillword").is_empty());
    assert_eq!(documents(&db), [id("01"), id("02"), id("03"), id("04"), "ses_search_a".into()]);
}

fn follows_edits(layout: Layout) {
    let db = database();
    let (a, b) = ("ses_search_a", "ses_search_b");
    add_session(&db, a, Some("alpha title"));
    add_session(&db, b, Some("beta title"));
    add_messages(&db, a, &[user("a1", "first alpha prompt"), user("a2", "second alpha prompt"), assistant("a3", json!([]), true)], 1);
    add_parts(&db, a, &id("a3"), &[text("firstpart"), tool("call_1", "parttool"), text("secondpart")]);
    add_messages(&db, b, &[user("b1", "beta prompt")], 1);
    create_index(&db, layout);
    assert_eq!(find(&db, "firstpart secondpart"), [id("a3")]);

    // The triggers keep the index current in the same transaction as the write.
    db.with(|c| c.execute("UPDATE session_part SET data = ? WHERE message_id = ? AND ordinal = 2", [text("editedpart").to_string(), id("a3")]))
        .unwrap();
    rewrite(&db, &user("a1", "rewritten alpha prompt"));
    exec(&db, "UPDATE session_v2 SET title = 'gamma title' WHERE id = 'ses_search_a'");
    assert!(find(&db, "first secondpart").is_empty());
    assert_eq!(find(&db, "rewritten editedpart"), [id("a1"), id("a3")]);
    assert!(!find(&db, "alpha").contains(&a.to_string()));
    assert_eq!(find(&db, "gamma"), [a]);

    // Revert deletes every message from the boundary on.
    exec(&db, "DELETE FROM session_message WHERE session_id = 'ses_search_a' AND seq >= 2");
    assert_eq!(find(&db, "rewritten editedpart second"), [id("a1")]);

    // Deleting a session skips per-part reindexing and only deletes the session and its messages once.
    add_messages(&db, a, &[assistant("a4", json!([]), true)], 2);
    add_parts(&db, a, &id("a4"), &[text("cascade1"), text("cascade2"), text("cascade3")]);
    exec(&db, "CREATE TABLE _events (kind TEXT)");
    exec(&db, "CREATE TRIGGER _count_delete BEFORE DELETE ON session_search_document BEGIN INSERT INTO _events VALUES ('delete'); END");
    exec(&db, "CREATE TRIGGER _count_insert BEFORE INSERT ON session_search_document BEGIN INSERT INTO _events VALUES ('insert'); END");
    exec(&db, "DELETE FROM session_v2 WHERE id = 'ses_search_a'");
    let events: Vec<String> = db
        .with(|c| {
            let mut s = c.prepare("SELECT kind FROM _events")?;
            s.query_map([], |r| r.get(0))?.collect()
        })
        .unwrap();
    assert_eq!(events, ["delete", "delete", "delete"]);
    assert_eq!(documents(&db), [id("b1"), b.into()]);

    // Deleting a project cascades through its sessions and their messages.
    exec(&db, "DELETE FROM project");
    assert!(documents(&db).is_empty());
    assert!(find(&db, "beta").is_empty());
    let left: i64 = db.with(|c| c.query_row("SELECT count(*) FROM session_search_document", [], |r| r.get(0))).unwrap();
    assert_eq!(left, 0);
}

#[test]
fn follows_part_edits_updates_renames_reverts_and_cascading_deletes_compact() {
    follows_edits(Layout::Compact);
}

#[test]
fn follows_part_edits_updates_renames_reverts_and_cascading_deletes_text() {
    follows_edits(Layout::Text);
}

#[test]
fn writes_nothing_while_an_assistant_streams_then_indexes_it_once() {
    let db = database();
    add_session(&db, "ses_search_a", None);
    create_index(&db, Layout::Compact);
    add_messages(&db, "ses_search_a", &[assistant("1", json!([text("firstanswer")]), true)], 1);
    let before = fts_writes(&db);
    // A retried step reopens its assistant; until it finishes again, search keeps the finished text.
    let mut parts = vec![];
    for event in 0..6 {
        parts.push(if event % 2 == 0 { text(&format!("partial{event}")) } else { tool(&format!("call_{event}"), &format!("output{event}")) });
        rewrite(&db, &assistant("1", Value::Array(parts.clone()), false));
    }
    // With part rows the envelope stays unfinished while parts stream in.
    add_messages(&db, "ses_search_a", &[assistant("2", json!([]), false)], 2);
    add_parts(&db, "ses_search_a", &id("2"), &[text("streamedpart")]);
    assert_eq!(fts_writes(&db), before);
    assert_eq!(find(&db, "firstanswer"), [id("1")]);

    rewrite(&db, &assistant("1", Value::Array(parts), true));
    rewrite(&db, &assistant("2", json!([]), true));
    assert_eq!(find(&db, "partial0 partial4 streamedpart"), [id("1"), id("2")]);
    assert!(find(&db, "firstanswer output1").is_empty());
}

#[test]
fn accepts_malformed_rows_and_parts_without_failing_the_write_or_indexing_them() {
    let db = database();
    add_session(&db, "ses_search_a", None);
    create_index(&db, Layout::Compact);
    let inline = json!({"agent": "build", "model": {"id": "model", "providerID": "provider"},
        "content": ["bare string", 7, null, {"type": "text", "text": "inlinesurvivor"}], "time": {"created": 1000, "completed": 1000}});
    db.with(|c| {
        c.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES
             ('msg_1', 'ses_search_a', 'user', 1, 1000, 1000, 'not json'),
             ('msg_2', 'ses_search_a', 'user', 2, 1000, 1000, '[\"an array\"]'),
             ('msg_3', 'ses_search_a', 'assistant', 3, 1000, 1000, 'not json either'),
             ('msg_4', 'ses_search_a', 'assistant', 4, 1000, 1000, ?)",
            [inline.to_string()],
        )
    })
    .unwrap();
    db.with(|c| {
        c.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES
             ('msg_4', 'ses_search_a', 0, 'text', NULL, 1, 1, 'not json'),
             ('msg_4', 'ses_search_a', 1, 'text', NULL, 1, 1, ?1),
             ('msg_3', 'ses_search_a', 0, 'text', NULL, 1, 1, ?2)",
            [text("partsurvivor").to_string(), text("orphanpart").to_string()],
        )
    })
    .unwrap();
    assert_eq!(find(&db, "inlinesurvivor partsurvivor"), [id("4")]);
    assert!(find(&db, "bare string array json orphanpart").is_empty());
    // The build reads the same rows the same way.
    write_state(&db, json!({"status": "building", "phase": "titles", "after": null}));
    build(&db, None);
    assert_eq!(documents(&db), [id("4")]);
}

#[test]
fn builds_newest_first_in_byte_capped_chunks_and_resumes_after_a_rollback() {
    let large = "x".repeat((index::MAX_CHUNK_BYTES as f64 * 0.6) as usize);
    let db = database();
    add_session(&db, "ses_search_a", Some("puffin colony"));
    add_messages(
        &db,
        "ses_search_a",
        &[
            user("1", &format!("gannet {large}")),
            user("2", &format!("skua {large}")),
            json!({"type": "synthetic", "id": id("3"), "text": large, "time": {"created": 1000}}),
            user("4", "tern"),
        ],
        1,
    );
    match index::ensure(&db).unwrap() {
        Ensured::Ready(state) => assert_eq!(state.total, 5),
        other => panic!("{other:?}"),
    }
    // Titles first.
    assert!(!index::build_chunk(&db, None, false).unwrap());
    assert_eq!(find(&db, "puffin"), ["ses_search_a"]);
    // Newest first: the small message, the unindexed one (no bytes) and one large one fit; the next goes alone.
    assert!(!index::build_chunk(&db, None, false).unwrap());
    assert_eq!(find(&db, "tern skua gannet"), [id("2"), id("4")]);

    // A chunk that fails rolls back with its cursor, so the next run starts from the same row.
    exec(&db, "CREATE TRIGGER fail_document BEFORE INSERT ON session_search_document BEGIN SELECT RAISE(ABORT, 'induced'); END");
    assert!(index::build_chunk(&db, None, false).is_err());
    exec(&db, "DROP TRIGGER fail_document");
    assert!(index::build_chunk(&db, None, false).unwrap());
    assert_eq!(find(&db, "gannet"), [id("1")]);
    let s = state(&db);
    assert_eq!((s.status.as_str(), s.processed, s.total, s.skipped), ("done", 5, 5, 0));
    // Done stays done.
    assert!(matches!(index::ensure(&db).unwrap(), Ensured::Ready(s) if s.status == "done"));
    assert!(index::build_chunk(&db, None, false).unwrap());
}

#[test]
fn rebuilds_from_an_older_version_or_missing_trigger_and_leaves_a_newer_version_alone() {
    let db = database();
    add_session(&db, "ses_search_a", None);
    add_messages(&db, "ses_search_a", &[user("1", "kept prompt")], 1);
    create_index(&db, Layout::Compact);

    write_state(&db, json!({"version": index::VERSION - 1}));
    assert!(matches!(index::ensure(&db).unwrap(), Ensured::Ready(s) if s.status == "building"));
    assert!(documents(&db).is_empty());
    build(&db, None);
    assert_eq!(find(&db, "kept"), [id("1")]);

    exec(&db, "DROP TRIGGER session_search_message_insert");
    assert!(matches!(index::ensure(&db).unwrap(), Ensured::Ready(s) if s.status == "building"));
    build(&db, None);
    assert_eq!(find(&db, "kept"), [id("1")]);

    write_state(&db, json!({"version": index::VERSION + 1}));
    exec(&db, "DROP TRIGGER session_search_message_insert");
    assert_eq!(index::ensure(&db).unwrap(), Ensured::Newer);
    assert!(index::build_chunk(&db, None, false).unwrap());
    assert_eq!(find(&db, "kept"), [id("1")]);
}

#[test]
fn folds_accents_and_letters_like_ascii_folding() {
    let db = database();
    add_session(&db, "ses_search_a", Some("Hóa đơn tháng này"));
    add_messages(&db, "ses_search_a", &[user("1", "Łódź Straße Ærø Œuvre Þór")], 1);
    create_index(&db, Layout::Compact);
    assert_eq!(find(&db, "hoa don"), ["ses_search_a"]);
    for word in ["lodz", "strasse", "aero", "oeuvre", "thor"] {
        assert_eq!(find(&db, word), [id("1")], "{word}");
    }
}

/// The index needs `session_part`, so it can exist from that migration on, and every later one runs over it. A
/// future migration that rebuilds a source table fails here under `legacy_alter_table = OFF` unless it drops the
/// search objects and clears `kv['session.search']`.
#[test]
fn keeps_the_index_and_triggers_live_across_every_migration_since_session_part() {
    let db = Database::memory_through("20261029002625_session_part").unwrap();
    exec(&db, "PRAGMA legacy_alter_table = OFF");
    exec(&db, "INSERT INTO project (id, worktree, sandboxes, time_created, time_updated) VALUES ('global', '/project', '[]', 0, 0)");
    exec(
        &db,
        "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated)
         VALUES ('ses_a', 'global', 's', '/project', 'migrated title', 'test', 1, 1)",
    );
    exec(
        &db,
        &format!(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES ('{}', 'ses_a', 'user', 1, 1, 1, '{}')",
            id("1"),
            json!({"text": "migrated prompt", "time": {"created": 1}})
        ),
    );
    create_index(&db, Layout::Compact);
    oc_storage::migrate::apply(&db, None).unwrap();
    let triggers: i64 = db
        .with(|c| c.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name GLOB 'session_search*'", [], |r| r.get(0)))
        .unwrap();
    assert!(triggers > 0);
    assert_eq!(state(&db).status, "done");
    add_messages(&db, "ses_a", &[user("2", "live prompt")], 2);
    assert_eq!(find(&db, "migrated live"), [id("1"), id("2"), "ses_a".to_string()]);
}

#[test]
fn indexes_only_the_start_of_long_text() {
    let filler = "lorem ".repeat(index::MAX_TEXT / 6);
    let db = database();
    add_session(&db, "ses_search_a", None);
    create_index(&db, Layout::Compact);
    add_messages(
        &db,
        "ses_search_a",
        &[user("1", &format!("pelican {filler} albatross")), assistant("2", json!([text(&format!("heron {filler}")), text("cormorant")]), true)],
        1,
    );
    assert_eq!(find(&db, "pelican heron"), [id("1"), id("2")]);
    assert!(find(&db, "albatross cormorant").is_empty());
}

// ---- SessionSearch ---------------------------------------------------------------------------

fn ids(v: &Value, key: &str) -> Vec<String> {
    v[key].as_array().map(|a| a.iter().map(|r| r["sessionID"].as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn q(query: &str) -> SearchInput {
    SearchInput { query: Some(query.into()), ..Default::default() }
}

fn build_index(db: &Database) {
    index::ensure(db).unwrap();
    build(db, None);
}

#[test]
fn fails_when_searching_before_the_index_exists_while_listing_still_works() {
    let db = database();
    add_session(&db, "ses_a", Some("Alpha"));
    let listed = search::search(&db, &SearchInput::default()).unwrap();
    assert_eq!(ids(&listed, "sessions"), ["ses_a"]);
    assert_eq!(listed["next"], Value::Null);
    let failed = search::search(&db, &q("alpha")).unwrap_err();
    assert_eq!(failed.tag(), "SessionSearch.IndexUnavailableError");
    assert_eq!(failed.message(), "Session search index is unavailable.");
}

#[test]
fn ranks_or_matches_caps_three_hits_per_session_and_falls_back_from_fts_syntax() {
    let db = database();
    add_session(&db, "ses_a", Some("Walrus migration plan"));
    add_session(&db, "ses_b", Some("General notes"));
    add_messages(
        &db,
        "ses_a",
        &[user("a1", "first walrus note"), user("a2", "second walrus note"), user("a3", "third walrus note"), user("a4", "fourth walrus note")],
        1,
    );
    add_messages(&db, "ses_b", &[user("b1", "mentions GLM-5.3 and decodeMessageRow rows once"), assistant("b2", json!([text("only walrus here")]), true)], 1);
    build_index(&db);

    let ranked = search::search(&db, &q("walrus migration")).unwrap();
    assert_eq!(ids(&ranked, "results"), ["ses_a", "ses_b"]);
    assert_eq!(ranked["results"][0]["matches"].as_array().unwrap().len(), 3);
    assert_eq!(ranked["results"][0]["matches"][0]["type"], "title");
    assert!(ranked["results"][0]["matches"][0].get("messageID").is_none());

    assert_eq!(ids(&search::search(&db, &q("\"walrus migration\"")).unwrap(), "results"), ["ses_a"]);
    assert_eq!(ids(&search::search(&db, &q("migrat*")).unwrap(), "results"), ["ses_a"]);
    // Broken FTS syntax falls back cleanly to plain OR instead of erroring.
    assert_eq!(ids(&search::search(&db, &q("GLM-5.3 OR \"rows\" NEAR(")).unwrap(), "results"), ["ses_b"]);
    // Punctuation-only query returns empty without error.
    assert_eq!(search::search(&db, &q("  --  ")).unwrap(), json!({"results": []}));
}

#[test]
fn folds_accents_on_query_and_centers_snippets_on_accented_and_stemmed_matches() {
    let db = database();
    let padding = "filler word ".repeat(60);
    add_session(&db, "ses_a", Some("Hóa đơn tháng này"));
    add_messages(
        &db,
        "ses_a",
        &[
            user("a1", &format!("{padding}Check Łódź Straße and hóa đơn details here.")),
            user("a2", &format!("{padding}The worker runs every evening automatically.")),
        ],
        1,
    );
    build_index(&db);

    let viet = search::search(&db, &q("hoa don")).unwrap();
    let message = viet["results"][0]["matches"].as_array().unwrap().iter().find(|m| m["messageID"] == id("a1")).unwrap().clone();
    let snippet = message["snippet"].as_str().unwrap();
    assert!(snippet.contains("hóa đơn"), "{snippet}");
    assert!(snippet.starts_with('…'));

    let german = search::search(&db, &q("strasse")).unwrap();
    assert!(german["results"][0]["matches"][0]["snippet"].as_str().unwrap().contains("Straße"));

    // "running" matches "runs" through the Porter stemmer, and the snippet centers on "runs".
    let stemmed = search::search(&db, &q("running")).unwrap();
    assert_eq!(stemmed["results"][0]["matches"][0]["messageID"], id("a2"));
    assert!(stemmed["results"][0]["matches"][0]["snippet"].as_str().unwrap().contains("runs every evening"));
}

#[test]
fn filters_by_directory_prefix_session_and_subagents_and_pages_listings() {
    let db = database();
    add(&db, S { id: "ses_old", title: Some("Old narwhal"), directory: "/work/app", created: NOW - 20 * DAY, updated: NOW - 15 * DAY, ..Default::default() });
    add(&db, S { id: "ses_sub", title: Some("Sub narwhal"), directory: "/work/app/pkg", created: NOW - 3 * DAY, updated: NOW - 2 * DAY, ..Default::default() });
    add(&db, S { id: "ses_other", title: Some("Other narwhal"), directory: "/work/app_2", created: NOW - DAY, updated: NOW - DAY, ..Default::default() });
    add(&db, S { id: "ses_child", title: Some("Child narwhal"), directory: "/work/app", parent: Some("ses_sub"), created: NOW - DAY, updated: NOW });
    add_messages(&db, "ses_sub", &[user_at("s1", "narwhal body", NOW - 2 * DAY)], 1);
    build_index(&db);

    let listed = search::search(&db, &SearchInput { directory: Some("/work/app/".into()), ..Default::default() }).unwrap();
    assert_eq!(ids(&listed, "sessions"), ["ses_sub", "ses_old"]);

    let page1 = search::search(&db, &SearchInput { limit: Some(2), offset: Some(0), ..Default::default() }).unwrap();
    assert_eq!(ids(&page1, "sessions"), ["ses_other", "ses_sub"]);
    assert_eq!(page1["next"], 2);
    let page2 = search::search(&db, &SearchInput { limit: Some(2), offset: Some(2), ..Default::default() }).unwrap();
    assert_eq!(ids(&page2, "sessions"), ["ses_old"]);
    assert_eq!(page2["next"], Value::Null);

    let with_children = search::search(&db, &SearchInput { directory: Some("/work/app".into()), ..q("narwhal") }).unwrap();
    assert_eq!(sorted(ids(&with_children, "results")), ["ses_child", "ses_old", "ses_sub"]);
    let no_children = search::search(&db, &SearchInput { directory: Some("/work/app".into()), subagents: Some(false), ..q("narwhal") }).unwrap();
    assert_eq!(sorted(ids(&no_children, "results")), ["ses_old", "ses_sub"]);

    let scoped = search::search(&db, &SearchInput { session_id: Some("ses_child".into()), ..q("narwhal") }).unwrap();
    assert_eq!(ids(&scoped, "results"), ["ses_child"]);
}

#[test]
fn limits_results_to_one_project_unless_session_id_is_set() {
    let db = database();
    exec(&db, "INSERT INTO project (id, worktree, sandboxes, time_created, time_updated) VALUES ('prj_other', '/other', '[]', 0, 0)");
    add_session(&db, "ses_here", Some("Narwhal here"));
    add(&db, S { id: "ses_there", title: Some("Narwhal there"), directory: "/other", ..Default::default() });
    exec(&db, "UPDATE session_v2 SET project_id = 'prj_other' WHERE id = 'ses_there'");
    build_index(&db);
    let global = || Some("global".to_string());

    assert_eq!(ids(&search::search(&db, &SearchInput { project_id: global(), ..q("narwhal") }).unwrap(), "results"), ["ses_here"]);
    assert_eq!(ids(&search::search(&db, &SearchInput { project_id: global(), ..Default::default() }).unwrap(), "sessions"), ["ses_here"]);
    assert_eq!(sorted(ids(&search::search(&db, &q("narwhal")).unwrap(), "results")), ["ses_here", "ses_there"]);
    let direct = search::search(&db, &SearchInput { project_id: global(), session_id: Some("ses_there".into()), ..q("narwhal") }).unwrap();
    assert_eq!(ids(&direct, "results"), ["ses_there"]);
}

fn message_ids(v: &Value) -> Vec<String> {
    v["messages"].as_array().unwrap().iter().map(|m| m["messageID"].as_str().unwrap().to_string()).collect()
}

fn read(db: &Database, input: ReadInput) -> Value {
    search::read(db, &input).unwrap()
}

fn r(message: Option<&str>, direction: Option<&str>, limit: Option<i64>) -> ReadInput {
    ReadInput {
        session_id: "ses_a".into(),
        message_id: message.map(id),
        direction: direction.map(str::to_string),
        limit,
        full: false,
    }
}

#[test]
fn reads_windows_around_messages_from_start_and_end_across_compactions_with_cursors() {
    let db = database();
    add_session(&db, "ses_a", Some("Deep session"));
    add_messages(
        &db,
        "ses_a",
        &[
            user_at("01", "before compaction prompt", NOW - 6_000),
            assistant_at("02", json!([text("before compaction answer")]), true, NOW - 5_000),
            json!({"type": "compaction", "id": id("03"), "status": "completed", "reason": "auto", "summary": "Earlier summary before compaction", "time": {"created": NOW - 4_000}}),
            json!({"type": "system", "id": id("04"), "text": "Internal system update", "time": {"created": NOW - 3_000}}),
            json!({"type": "idle", "id": id("05"), "outcome": "succeeded", "time": {"created": NOW - 2_000}}),
            user_at("06", "after compaction prompt", NOW - 1_000),
            assistant_at("07", json!([]), true, NOW),
        ],
        1,
    );
    let tool_part = |call: &str, name: &str, input: Value, output: &str, error: bool| {
        let state = if error {
            json!({"status": "error", "input": input, "error": {"type": "unknown", "message": output}})
        } else {
            json!({"status": "completed", "input": input, "content": [{"type": "text", "text": output}]})
        };
        json!({"type": "tool", "id": call, "name": name, "state": state, "time": {"created": NOW}})
    };
    add_parts(
        &db,
        "ses_a",
        &id("07"),
        &[
            tool_part("call_1", "read", json!({"path": "src/foo.ts"}), "file body here", false),
            tool_part("call_2", "shell", json!({"command": "false"}), "exit code 1", true),
            text("answer from part row"),
        ],
    );

    let start = read(&db, r(None, Some("after"), Some(2)));
    assert_eq!(start["session"]["title"], "Deep session");
    assert_eq!(message_ids(&start), [id("01"), id("02")]);
    assert!(start.get("older").is_none());
    assert_eq!(start["newer"], id("02"));
    assert_eq!(start.as_object().unwrap().keys().collect::<Vec<_>>(), ["session", "newer", "messages"]);

    let next = read(&db, r(Some("02"), Some("after"), Some(2)));
    assert_eq!(message_ids(&next), [id("03"), id("06")]);
    assert_eq!(next["newer"], id("06"));

    let middle = read(&db, r(Some("03"), None, Some(3)));
    assert_eq!(message_ids(&middle), [id("02"), id("03"), id("06")]);
    assert_eq!(middle["older"], id("02"));
    assert_eq!(middle["newer"], id("06"));
    let earlier = read(&db, r(Some("02"), Some("before"), None));
    assert_eq!(message_ids(&earlier), [id("01")]);
    assert!(earlier.get("older").is_none());

    let latest = read(&db, r(None, None, Some(1)));
    assert_eq!(latest["messages"].as_array().unwrap().len(), 1);
    assert_eq!(latest["messages"][0]["messageID"], id("07"));
    assert_eq!(latest["messages"][0]["type"], "assistant");
    assert_eq!(latest["messages"][0]["text"], "answer from part row");
    assert_eq!(latest["messages"][0]["calls"], json!(["read({\"path\":\"src/foo.ts\"})", "shell({\"command\":\"false\"}) → error"]));
    assert_eq!(latest["older"], id("07"));
    assert!(latest.get("newer").is_none());

    assert_eq!(read(&db, r(None, None, Some(500)))["messages"].as_array().unwrap().len(), 5);

    let detailed = read(&db, ReadInput { full: true, ..r(Some("07"), None, Some(5)) });
    assert_eq!(message_ids(&detailed), [id("04"), id("06"), id("07")]);
    assert_eq!(
        detailed["messages"][2]["calls"],
        json!([
            {"name": "read", "status": "completed", "input": "{\"path\":\"src/foo.ts\"}", "output": "file body here"},
            {"name": "shell", "status": "error", "error": "exit code 1", "input": "{\"command\":\"false\"}"},
        ])
    );

    let missing = search::read(&db, &ReadInput { session_id: "ses_missing".into(), ..Default::default() }).unwrap_err();
    assert_eq!(missing, SearchError::SessionNotFound("ses_missing".into()));
    assert_eq!(missing.message(), "Session not found: ses_missing");
    let missing = search::read(&db, &r(Some("missing"), None, None)).unwrap_err();
    assert_eq!(missing.tag(), "SessionSearch.MessageNotFoundError");
    assert_eq!(missing.message(), "Message msg_missing not found in session ses_a");
}

/// "preserves snippet offsets across backticks, carets, ligatures, and emoji, and handles title-only hits" (2.4.6):
/// `^` and `` ` `` drop out of the normalized text, `ß`/`æ`/`œ` grow and emoji take two UTF-16 units, and the snippet
/// still centers on the match in the original text.
#[test]
fn keeps_snippet_offsets_across_backticks_carets_ligatures_and_emoji_and_title_only_hits() {
    let db = database();
    let prefix = "log `code` ^2 😀 ß æ œ ".repeat(25);
    add_session(&db, "ses_title-only", Some("Zeppelin roadmap"));
    add_session(&db, "ses_mixed", Some("Mixed notes"));
    let text = format!("{prefix}targetneedle after unicode prefix");
    add_messages(&db, "ses_mixed", &[user("m1", &text)], 1);
    build_index(&db);

    let title = search::search(&db, &q("zeppelin")).unwrap();
    assert_eq!(title["results"][0]["matches"].as_array().unwrap().len(), 1);
    assert_eq!(title["results"][0]["matches"][0]["type"], "title");
    assert_eq!(title["results"][0]["matches"][0]["snippet"], "Zeppelin roadmap");

    let mixed = search::search(&db, &q("targetneedle")).unwrap();
    let snippet = mixed["results"][0]["matches"][0]["snippet"].as_str().unwrap().to_string();
    assert!(snippet.contains("targetneedle after unicode prefix"), "{snippet}");
    // Exactly the 120 UTF-16 units before the match and the rest, whitespace collapsed.
    let units: Vec<u16> = text.encode_utf16().collect();
    let origin = prefix.encode_utf16().count();
    let body = String::from_utf16(&units[origin - 120..]).unwrap();
    assert_eq!(snippet, format!("…{}", body.split_whitespace().collect::<Vec<_>>().join(" ")));

    assert_eq!(index::fold_text("plain ASCII 123"), "plain ASCII 123");
    assert_eq!(index::fold_text("Łódź Straße æon œil þorn đĐ"), "Lódź Strasse aeon oeil thorn dD");
}

/// Terms are parsed once per search: normalized, `and`/`or`/`not` left out, each once, longest first.
#[test]
fn parses_snippet_terms_once_longest_first() {
    assert_eq!(search::parse_snippet_terms("Walrus AND déploy OR walrus not ab"), ["walrus", "deploy", "ab"]);
    assert_eq!(search::parse_snippet_terms("\"blue green\" NEAR("), ["green", "blue", "near"]);
    assert!(search::parse_snippet_terms("  --  ").is_empty());
    let terms = search::parse_snippet_terms("Straße");
    assert_eq!(terms, ["strasse"]);
    assert_eq!(search::make_snippet("Die Straße ist lang", &terms), "Die Straße ist lang");
}

/// "skips corrupt message rows when batch window decode falls back to per-row decoding" (2.4.6).
#[test]
fn skips_corrupt_message_rows_in_a_window() {
    let db = database();
    add_session(&db, "ses_a", Some("Partial corrupt"));
    add_messages(&db, "ses_a", &[user("01", "first valid"), user("02", "will corrupt"), user("03", "last valid")], 1);
    exec(&db, "UPDATE session_message SET data = '{\"broken\":true}' WHERE id = 'msg_02'");
    let page = read(&db, r(None, Some("after"), Some(5)));
    assert_eq!(message_ids(&page), [id("01"), id("03")]);
}

// ---- SessionSearchBuild ----------------------------------------------------------------------

use oc_core::session_search::build::{Outcome, SearchBuild};

fn walruses() -> Database {
    let db = database();
    for s in ["ses_a", "ses_b", "ses_c"] {
        add_session(&db, s, Some(&format!("Existing walrus {s}")));
    }
    db
}

fn objects(db: &Database) -> i64 {
    db.with(|c| c.query_row("SELECT count(*) FROM sqlite_master WHERE name GLOB 'session_search*'", [], |r| r.get(0))).unwrap()
}

async fn settled(db: &Database, status: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if matches!(index::state(db).unwrap(), Some(Stored::State(s)) if s.status == status) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "the build never became {status}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn fail_on(db: &Database, ids: &str) {
    exec(db, &format!("CREATE TRIGGER fail_document BEFORE INSERT ON session_search_document WHEN NEW.source_id IN ({ids}) BEGIN SELECT RAISE(ABORT, 'induced'); END"));
}

#[tokio::test]
async fn build_does_nothing_until_started() {
    let db = walruses();
    let build = SearchBuild::new(db.clone());
    let task = tokio::spawn(build.clone().run());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(objects(&db), 0);
    assert!(index::state(&db).unwrap().is_none());
    task.abort();
}

#[tokio::test]
async fn build_runs_once_started_and_triggers_keep_it_current() {
    let db = walruses();
    let build = SearchBuild::new(db.clone());
    let task = tokio::spawn(build.clone().run());
    build.start();
    build.start();
    settled(&db, "done").await;
    assert_eq!(find(&db, "walrus"), ["ses_a", "ses_b", "ses_c"]);
    assert_eq!(state(&db).skipped, 0);
    add_session(&db, "ses_d", Some("Fresh narwhal plans"));
    assert_eq!(find(&db, "narwhal"), ["ses_d"]);
    task.await.unwrap();
}

#[tokio::test]
async fn build_skips_a_row_that_fails_alone() {
    let db = walruses();
    index::ensure(&db).unwrap();
    fail_on(&db, "'ses_b'");
    assert_eq!(SearchBuild::new(db.clone()).build().await.unwrap(), Outcome::Done);
    assert_eq!(find(&db, "walrus"), ["ses_a", "ses_c"]);
    let s = state(&db);
    assert_eq!((s.status.as_str(), s.skipped), ("done", 1));
}

#[tokio::test]
async fn build_fails_when_every_row_does_and_records_why() {
    let db = walruses();
    index::ensure(&db).unwrap();
    fail_on(&db, "'ses_a', 'ses_b', 'ses_c'");
    let build = SearchBuild::new(db.clone());
    let task = tokio::spawn(build.clone().run());
    build.start();
    settled(&db, "failed").await;
    assert!(state(&db).error.unwrap().contains("induced"));
    task.await.unwrap();
}

#[tokio::test]
async fn build_retries_one_that_failed_before_this_process_started() {
    let db = walruses();
    index::ensure(&db).unwrap();
    index::build_chunk(&db, Some(1), false).unwrap();
    index::fail(&db, "disk full").unwrap();
    let build = SearchBuild::new(db.clone());
    let task = tokio::spawn(build.clone().run());
    build.start();
    settled(&db, "done").await;
    assert_eq!(find(&db, "walrus"), ["ses_a", "ses_b", "ses_c"]);
    task.await.unwrap();
}

#[tokio::test]
async fn build_resumes_from_its_cursor() {
    let db = walruses();
    index::ensure(&db).unwrap();
    assert!(!index::build_chunk(&db, Some(1), false).unwrap());
    let s = state(&db);
    assert_eq!((s.status.as_str(), s.processed, s.total), ("building", 1, 3));
    let build = SearchBuild::new(db.clone());
    let task = tokio::spawn(build.clone().run());
    build.start();
    settled(&db, "done").await;
    let s = state(&db);
    assert_eq!((s.processed, s.total), (3, 3));
    task.await.unwrap();
}

#[tokio::test]
async fn build_needs_the_servers_run() {
    let db = walruses();
    let build = SearchBuild::new(db.clone());
    build.start();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(objects(&db), 0);
}
