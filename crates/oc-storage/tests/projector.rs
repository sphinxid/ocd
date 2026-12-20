use oc_schema::event::{Delivery, InboxItem, SessionEvent};
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::*;
use oc_schema::{id, Message};
use oc_storage::projector::Committing;
use oc_storage::Database;
use serde_json::json;

fn commit(db: &Database, e: SessionEvent, created: u64) -> (String, i64) {
    let eid = id::event();
    let seq = db.commit_session_event(Committing { id: &eid, created, metadata: None, event: &e, media: false, part_rows: false }).unwrap();
    (eid, seq)
}

fn setup() -> (Database, String) {
    let db = Database::memory().unwrap();
    db.with(|c| {
        c.execute(
            "INSERT INTO project (id, worktree, time_created, time_updated, sandboxes) VALUES ('global', '/', 0, 0, '[]')",
            [],
        )
    })
    .unwrap();
    let sid = id::session();
    commit(
        &db,
        SessionEvent::Created {
            session_id: sid.clone(),
            project_id: "global".into(),
            location: LocationRef { directory: "/tmp/x".into(), workspace_id: None },
            subpath: None,
            parent_id: None,
            slug: "calm-otter".into(),
            title: None,
            agent: Some("build".into()),
            model: Some(ModelRef { id: "m".into(), provider_id: "p".into(), variant: None }),
            metadata: None,
            permissions: None,
            version: "2.0.26".into(),
        },
        1000,
    );
    (db, sid)
}

#[test]
fn fresh_database_has_all_migrations() {
    let db = Database::memory().unwrap();
    let n: i64 = db.with(|c| c.query_row("SELECT count(*) FROM migration", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 78);
}

#[test]
fn full_turn_projects_messages() {
    let (db, sid) = setup();
    let info = db.session_get(&sid).unwrap().unwrap();
    assert_eq!(info.agent.as_deref(), Some("build"));
    assert_eq!(info.model.as_ref().unwrap().variant.as_deref(), Some("default"));

    let inbox = id::message();
    let (_, seq) = commit(
        &db,
        SessionEvent::InboxEnqueued {
            session_id: sid.clone(),
            inbox_id: inbox.clone(),
            item: InboxItem { kind: "user".into(), payload: json!({"text": "hi"}), delivery: Delivery::Queue },
        },
        1100,
    );
    assert_eq!(seq, 1);
    commit(&db, SessionEvent::InboxDelivered { session_id: sid.clone(), inbox_id: inbox.clone() }, 1200);
    let aid = id::message();
    let a = aid.clone();
    let s = sid.clone();
    let step = |e| commit(&db, e, 1300);
    step(SessionEvent::StepStarted {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        agent: "build".into(),
        model: ModelRef { id: "m".into(), provider_id: "p".into(), variant: None },
        credential_id: None,
        snapshot: None,
        started: 1300,
    });
    step(SessionEvent::TextStarted { session_id: s.clone(), assistant_message_id: a.clone(), ordinal: 0 });
    step(SessionEvent::TextEnded {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        ordinal: 0,
        text: "Done.".into(),
        native: None,
    });
    step(SessionEvent::ToolInputStarted {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        id: "call_1".into(),
        name: "read".into(),
    });
    step(SessionEvent::ToolCalled {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        id: "call_1".into(),
        input: json!({"path": "a.ts"}).as_object().unwrap().clone(),
        executed: true,
        native: None,
    });
    step(SessionEvent::ToolSuccess {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        id: "call_1".into(),
        content: vec![ToolContent::Text { text: "ok".into() }],
        metadata: None,
        executed: false,
        native: None,
    });
    step(SessionEvent::StepEnded {
        session_id: s.clone(),
        assistant_message_id: a.clone(),
        finish: FinishReason::Stop,
        raw_finish: None,
        native: None,
        cost: 0.5,
        tokens: TokenUsage { input: 10, output: 2, reasoning: 0, cache: CacheUsage::default() },
        snapshot: None,
        files: None,
    });
    step(SessionEvent::ExecutionSucceeded { session_id: s.clone() });

    let msgs = db.session_messages(&sid).unwrap();
    let kinds: Vec<_> = msgs.iter().map(|(_, m)| m.kind()).collect();
    assert_eq!(kinds, vec!["user", "assistant", "idle"]);
    assert_eq!(msgs[0].1.id(), inbox);
    let Message::Assistant(asst) = &msgs[1].1 else { panic!() };
    assert_eq!(asst.finish, Some(FinishReason::Stop));
    assert!(matches!(&asst.content[0], AssistantContent::Text { text, .. } if text == "Done."));
    assert!(matches!(
        &asst.content[1],
        AssistantContent::Tool { executed: Some(true), state: ToolState::Completed { .. }, .. }
    ));
    let info = db.session_get(&sid).unwrap().unwrap();
    assert_eq!(info.cost, 0.5);
    assert_eq!(info.tokens.input, 10);
    assert_eq!(info.outcome, Some(Outcome::Succeeded));
    // stored data excludes id/type
    let data: String = db
        .with(|c| c.query_row("SELECT data FROM session_message WHERE type = 'user'", [], |r| r.get(0)))
        .unwrap();
    assert_eq!(data, r#"{"time":{"created":1200},"text":"hi"}"#);
}

/// `InstructionState.rewind` (2.5.1, #69000): a committed revert never touches a state folded through updates
/// before its boundary; otherwise it folds only the surviving updates (the deltas their notices recorded) onto the
/// baseline, which survives and keeps the prompt cache. It clears the state when the revert removed the epoch start
/// or a surviving notice predates recorded deltas.
#[test]
fn committed_revert_keeps_instruction_baseline() {
    let hash = |c: char| c.to_string().repeat(64);
    let state = |db: &Database, sid: &str| -> Option<(i64, i64, serde_json::Value, serde_json::Value)> {
        db.with(|c| {
            use rusqlite::OptionalExtension;
            c.query_row(
                "SELECT epoch_start, through_seq, initial_values, current_values FROM instruction_state WHERE session_id = ?",
                [sid],
                |r| {
                    let json = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
                    Ok((r.get(0)?, r.get(1)?, json(r.get(2)?), json(r.get(3)?)))
                },
            )
            .optional()
        })
        .unwrap()
    };
    let initial = json!({ "test/context": hash('a'), "test/other": hash('b') });
    let notice = |delta: Option<serde_json::Value>| {
        let mut metadata = json!({ "notice": "instructions", "instructionSources": ["test/context"] });
        if let Some(delta) = delta {
            metadata["instructionDelta"] = delta;
        }
        json!({ "time": { "created": 0 }, "text": "Changed", "metadata": metadata })
    };
    let user = json!({ "time": { "created": 0 }, "text": "x" });
    let kept_delta = json!({ "test/context": hash('c'), "test/other": "removed" });
    let removed_delta = json!({ "test/context": hash('d') });
    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, i64, i64, Option<serde_json::Value>, Option<(i64, i64, serde_json::Value)>)> = vec![
        // Folded through an update before the boundary: nothing to rewind.
        ("before", 2, 5, Some(kept_delta.clone()), Some((2, 5, json!({ "test/context": hash('a'), "test/other": hash('b') })))),
        // The update at 11 goes; the one at 5 stands.
        ("rebuilt", 2, 11, Some(kept_delta.clone()), Some((2, 5, json!({ "test/context": hash('c') })))),
        // A notice from before 2.5.1 records no delta, so the state can't be rebuilt.
        ("no delta", 2, 11, None, None),
        // The revert removed the epoch start.
        ("epoch removed", 10, 11, Some(kept_delta.clone()), None),
        ("epoch after", 12, 12, Some(kept_delta.clone()), None),
    ];
    for (name, epoch, through, delta, expected) in cases {
        let (db, sid) = setup();
        db.with(|c| {
            let rows = [
                ("msg_a", 3, "user", user.clone()),
                ("msg_n1", 5, "system", notice(delta.clone())),
                ("msg_b", 10, "user", user.clone()),
                ("msg_n2", 11, "system", notice(Some(removed_delta.clone()))),
                ("msg_c", 14, "user", user.clone()),
            ];
            for (id, seq, kind, data) in rows {
                c.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, 0, 0, ?)",
                    rusqlite::params![id, sid, kind, seq, data.to_string()],
                )?;
            }
            let current = if through == 5 { initial.clone() } else { json!({ "test/context": hash('d') }) };
            c.execute(
                "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) VALUES (?, ?, ?, ?, ?)",
                rusqlite::params![sid, epoch, through, initial.to_string(), current.to_string()],
            )
        })
        .unwrap();
        commit(&db, SessionEvent::RevertCommitted { session_id: sid.clone(), to: "msg_b".into() }, 2000);
        assert_eq!(state(&db, &sid), expected.map(|(e, t, c)| (e, t, initial.clone(), c)), "{name}");
        let left: i64 = db.with(|c| c.query_row("SELECT count(*) FROM session_message", [], |r| r.get(0))).unwrap();
        assert_eq!(left, 2, "{name}");
    }
}

/// `InstructionState.at` (2.5.1, #69000): the state at a message is the epoch baseline plus the deltas of the update
/// notices up to it; before the epoch start, or past a notice that records no valid delta, there is none.
#[test]
fn instruction_state_at_folds_the_notices_up_to_a_message() {
    let (db, sid) = setup();
    let hash = |c: char| c.to_string().repeat(64);
    let notice = |delta: serde_json::Value| {
        json!({ "time": { "created": 0 }, "text": "Changed", "metadata": { "notice": "instructions", "instructionDelta": delta } })
    };
    db.with(|c| {
        for (id, seq, kind, data) in [
            ("msg_n1", 4, "system", notice(json!({ "k/a": hash('1') }))),
            ("msg_o", 5, "system", json!({ "time": { "created": 0 }, "text": "Other", "metadata": { "notice": "other" } })),
            ("msg_n2", 6, "system", notice(json!({ "k/b": hash('2'), "k/a": "removed" }))),
            ("msg_n3", 8, "system", notice(json!({ "k/a": "not a hash" }))),
        ] {
            c.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, 0, 0, ?)",
                rusqlite::params![id, sid, kind, seq, data.to_string()],
            )?;
        }
        c.execute(
            "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) VALUES (?, 2, 9, ?, '{\"k/z\":\"zz\"}')",
            rusqlite::params![sid, json!({ "k/a": hash('0') }).to_string()],
        )
    })
    .unwrap();
    let at = |seq: i64| db.transaction(|c| oc_storage::instruction_state::at(c, &sid, seq)).unwrap();
    let values = |v: serde_json::Value| v.as_object().cloned().unwrap();
    assert_eq!(at(1), None);
    let start = at(2).unwrap();
    assert_eq!((start.epoch_start, start.through_seq, start.current.clone()), (2, 2, values(json!({ "k/a": hash('0') }))));
    let fourth = at(5).unwrap();
    assert_eq!((fourth.through_seq, fourth.current), (4, values(json!({ "k/a": hash('1') }))));
    let sixth = at(7).unwrap();
    assert_eq!((sixth.through_seq, sixth.current), (6, values(json!({ "k/b": hash('2') }))));
    assert_eq!(sixth.initial, values(json!({ "k/a": hash('0') })));
    // A delta that isn't `Instructions.Delta` can't be folded.
    assert_eq!(at(8), None);
    // At or past the fold the stored values stand.
    let stored = at(9).unwrap();
    assert_eq!((stored.through_seq, stored.current), (9, values(json!({ "k/z": "zz" }))));
}

/// 2.4.3 (#65633, `SessionCwdStore`): `machines` keeps a session's cwd in its metadata under
/// `$opencode_experimental_cwd`. `Session.Info.metadata` never shows the key, whatever the flag says; a metadata update
/// keeps it; and a created event can't plant it.
#[test]
fn session_metadata_hides_the_experimental_cwd() {
    let (db, sid) = setup();
    let key = oc_storage::session::CWD_METADATA_KEY;
    let place = json!({ "absolute": "/work", "environment": { "id": "gpu" }, "extra": 1 });
    let stored = json!({ "a": 1, key: place }).to_string();
    db.with(|c| c.execute("UPDATE session_v2 SET metadata = ? WHERE id = ?", [&stored, &sid])).unwrap();
    let info = db.session_get(&sid).unwrap().unwrap();
    assert_eq!(serde_json::to_value(&info.metadata).unwrap(), json!({ "a": 1 }));

    let metadata = json!({ "b": 2 }).as_object().cloned().unwrap();
    commit(&db, SessionEvent::MetadataUpdated { session_id: sid.clone(), metadata }, 2000);
    let raw: String = db.with(|c| c.query_row("SELECT metadata FROM session_v2 WHERE id = ?", [&sid], |r| r.get(0))).unwrap();
    // The place is kept as `Environment.Place` decodes it.
    assert_eq!(serde_json::from_str::<serde_json::Value>(&raw).unwrap(), json!({ "b": 2, key: { "absolute": "/work", "environment": { "id": "gpu" } } }));
    assert_eq!(serde_json::to_value(&db.session_get(&sid).unwrap().unwrap().metadata).unwrap(), json!({ "b": 2 }));

    // Only the key left: no metadata at all.
    let only = json!({ key: { "absolute": "/w", "environment": { "id": "local" } } }).to_string();
    db.with(|c| c.execute("UPDATE session_v2 SET metadata = ? WHERE id = ?", [&only, &sid])).unwrap();
    assert_eq!(db.session_get(&sid).unwrap().unwrap().metadata, None);
    // An update without a cwd stored leaves the metadata as given.
    db.with(|c| c.execute("UPDATE session_v2 SET metadata = NULL WHERE id = ?", [&sid])).unwrap();
    let metadata = json!({ key: "planted" }).as_object().cloned().unwrap();
    commit(&db, SessionEvent::MetadataUpdated { session_id: sid.clone(), metadata }, 3000);
    let raw: Option<String> = db.with(|c| c.query_row("SELECT metadata FROM session_v2 WHERE id = ?", [&sid], |r| r.get(0))).unwrap();
    assert_eq!(raw, None);

    // A created event's metadata loses the key.
    let other = id::session();
    commit(
        &db,
        SessionEvent::Created {
            session_id: other.clone(),
            project_id: "global".into(),
            location: LocationRef { directory: "/tmp/y".into(), workspace_id: None },
            subpath: None,
            parent_id: None,
            slug: "quiet-heron".into(),
            title: None,
            agent: None,
            model: None,
            metadata: Some(json!({ "c": 3, key: { "absolute": "/x", "environment": { "id": "local" } } }).as_object().cloned().unwrap()),
            permissions: None,
            version: "2.4.3".into(),
        },
        4000,
    );
    let raw: String = db.with(|c| c.query_row("SELECT metadata FROM session_v2 WHERE id = ?", [&other], |r| r.get(0))).unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&raw).unwrap(), json!({ "c": 3 }));
}

fn step_started(db: &Database, sid: &str, aid: &str, created: u64) -> i64 {
    commit(
        db,
        SessionEvent::StepStarted {
            session_id: sid.into(),
            assistant_message_id: aid.into(),
            agent: "build".into(),
            model: ModelRef { id: "m".into(), provider_id: "p".into(), variant: None },
            credential_id: None,
            snapshot: None,
            started: created,
        },
        created,
    )
    .1
}

fn step_failed(sid: &str, aid: &str, error: SessionError) -> SessionEvent {
    SessionEvent::StepFailed {
        session_id: sid.into(),
        assistant_message_id: aid.into(),
        error,
        finish: None,
        raw_finish: None,
        native: None,
        cost: None,
        tokens: None,
        snapshot: None,
        files: None,
    }
}

fn assistant(db: &Database, sid: &str, aid: &str) -> oc_schema::message::Assistant {
    let msgs = db.session_messages(sid).unwrap();
    msgs.into_iter()
        .find_map(|(_, m)| match m {
            Message::Assistant(a) if a.id == aid => Some(*a),
            _ => None,
        })
        .expect("the assistant message")
}

fn summary(db: &Database, sid: &str) -> (Option<String>, Option<i64>, Option<i64>) {
    db.with(|c| {
        c.query_row("SELECT idle_outcome, time_idle, time_busy FROM session_v2 WHERE id = ?", [sid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
    })
    .unwrap()
}

// 2.4.5 (#68113): an assistant whose step never published a terminal settles with the execution, so a reload does
// not show it running forever.
#[test]
fn an_orphan_assistant_settles_when_the_execution_ends() {
    for (terminal, error) in [
        (SessionEvent::ExecutionInterrupted { session_id: String::new(), reason: oc_schema::event::InterruptReason::User }, None),
        (
            SessionEvent::ExecutionFailed { session_id: String::new(), error: SessionError::new("unknown", "boom") },
            Some(SessionError::new("unknown", "boom")),
        ),
    ] {
        let (db, sid) = setup();
        let aid = id::message();
        commit(&db, SessionEvent::ExecutionStarted { session_id: sid.clone() }, 1100);
        step_started(&db, &sid, &aid, 1200);
        let terminal = match terminal {
            SessionEvent::ExecutionInterrupted { reason, .. } => SessionEvent::ExecutionInterrupted { session_id: sid.clone(), reason },
            SessionEvent::ExecutionFailed { error, .. } => SessionEvent::ExecutionFailed { session_id: sid.clone(), error },
            _ => unreachable!(),
        };
        commit(&db, terminal, 2000);
        let a = assistant(&db, &sid, &aid);
        assert_eq!(a.time.completed, Some(2000));
        assert_eq!(a.finish, Some(FinishReason::Error));
        assert_eq!(a.error, Some(error.unwrap_or_else(|| SessionError::new("aborted", "Step interrupted"))));
        assert!(a.retry.is_none());
    }
}

// 2.4.5 (#68113): a late failure doesn't overwrite a step that already published its terminal.
#[test]
fn a_late_step_failure_keeps_the_completed_step() {
    let (db, sid) = setup();
    let aid = id::message();
    step_started(&db, &sid, &aid, 1200);
    commit(
        &db,
        SessionEvent::StepEnded {
            session_id: sid.clone(),
            assistant_message_id: aid.clone(),
            finish: FinishReason::Stop,
            raw_finish: None,
            native: None,
            cost: 0.0,
            tokens: TokenUsage::default(),
            snapshot: None,
            files: None,
        },
        1300,
    );
    commit(&db, step_failed(&sid, &aid, SessionError::new("aborted", "Step interrupted")), 1400);
    let a = assistant(&db, &sid, &aid);
    assert_eq!(a.time.completed, Some(1300));
    assert_eq!(a.finish, Some(FinishReason::Stop));
    assert!(a.error.is_none());

    // One for a message that is gone is dropped as well.
    commit(&db, step_failed(&sid, "msg_missing", SessionError::new("aborted", "Step interrupted")), 1500);
}

// session-projector.test.ts "drops the summary a committed revert removed every terminal message for" (#68100).
#[test]
fn a_committed_revert_drops_the_summary_it_removed_every_terminal_message_for() {
    let (db, sid) = setup();
    let boundary = id::message();
    commit(&db, SessionEvent::ExecutionStarted { session_id: sid.clone() }, 1500);
    step_started(&db, &sid, &boundary, 1600);
    commit(
        &db,
        SessionEvent::ExecutionInterrupted { session_id: sid.clone(), reason: oc_schema::event::InterruptReason::User },
        2000,
    );
    assert_eq!(summary(&db, &sid), (Some("interrupted".into()), Some(2000), Some(1500)));

    commit(&db, SessionEvent::RevertCommitted { session_id: sid.clone(), to: boundary }, 3000);
    assert!(db.session_messages(&sid).unwrap().is_empty());
    // A busy time with no terminal message left would keep reporting the session as running.
    assert_eq!(summary(&db, &sid), (None, None, None));
    assert_eq!(db.session_get(&sid).unwrap().unwrap().outcome, None);
}

// session-projector.test.ts "restores the summary of the newest terminal message a committed revert keeps" (#68100).
#[test]
fn a_committed_revert_restores_the_summary_of_the_newest_terminal_it_keeps() {
    let (db, sid) = setup();
    let first = id::message();
    commit(&db, SessionEvent::ExecutionStarted { session_id: sid.clone() }, 1000);
    step_started(&db, &sid, &first, 1001);
    commit(
        &db,
        SessionEvent::StepEnded {
            session_id: sid.clone(),
            assistant_message_id: first,
            finish: FinishReason::Stop,
            raw_finish: None,
            native: None,
            cost: 0.0,
            tokens: TokenUsage::default(),
            snapshot: None,
            files: None,
        },
        1005,
    );
    commit(&db, SessionEvent::ExecutionSucceeded { session_id: sid.clone() }, 1010);
    let boundary = id::message();
    commit(&db, SessionEvent::ExecutionStarted { session_id: sid.clone() }, 1500);
    step_started(&db, &sid, &boundary, 1600);
    commit(
        &db,
        SessionEvent::ExecutionInterrupted { session_id: sid.clone(), reason: oc_schema::event::InterruptReason::User },
        2000,
    );
    assert_eq!(summary(&db, &sid), (Some("interrupted".into()), Some(2000), Some(1500)));

    commit(&db, SessionEvent::RevertCommitted { session_id: sid.clone(), to: boundary }, 3000);
    // The busy time belonged to the reverted turn and cannot outlive the terminal it followed.
    assert_eq!(summary(&db, &sid), (Some("succeeded".into()), Some(1010), Some(1010)));
}

// 2.4.5: `session.tool.durable` records a running tool's durable data on its part; a tool that is no longer running
// keeps its state.
#[test]
fn a_durable_tool_event_sets_the_data_of_a_running_tool_only() {
    let (db, sid) = setup();
    let aid = id::message();
    step_started(&db, &sid, &aid, 1100);
    let called = |call: &str| SessionEvent::ToolCalled {
        session_id: sid.clone(),
        assistant_message_id: aid.clone(),
        id: call.into(),
        input: json!({"code": "1"}).as_object().unwrap().clone(),
        executed: true,
        native: None,
    };
    let durable = |call: &str, data: serde_json::Value| SessionEvent::ToolDurable {
        session_id: sid.clone(),
        assistant_message_id: aid.clone(),
        id: call.into(),
        data,
    };
    for call in ["call_1", "call_2"] {
        commit(&db, SessionEvent::ToolInputStarted {
            session_id: sid.clone(),
            assistant_message_id: aid.clone(),
            id: call.into(),
            name: "execute".into(),
        }, 1200);
        commit(&db, called(call), 1300);
    }
    commit(&db, durable("call_1", json!({"phase": "started", "job": "j1"})), 1400);
    commit(&db, SessionEvent::ToolSuccess {
        session_id: sid.clone(),
        assistant_message_id: aid.clone(),
        id: "call_2".into(),
        content: vec![ToolContent::Text { text: "ok".into() }],
        metadata: None,
        executed: true,
        native: None,
    }, 1500);
    commit(&db, durable("call_2", json!({"phase": "late"})), 1600);

    let asst = assistant(&db, &sid, &aid);
    let states: Vec<_> = asst
        .content
        .iter()
        .filter_map(|c| match c {
            AssistantContent::Tool { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect();
    assert!(
        matches!(&states[0], ToolState::Running { data: Some(d), .. } if d == &json!({"phase": "started", "job": "j1"}))
    );
    assert!(matches!(&states[1], ToolState::Completed { .. }));
    let encoded = serde_json::to_value(&states[1]).unwrap();
    assert!(encoded.get("data").is_none());
}

// 2.6.4 (#69851): the stored credential that served a step is kept on its assistant message, and a restarted step
// takes the one serving it now.
#[test]
fn a_step_records_the_credential_that_served_it() {
    let (db, sid) = setup();
    let aid = id::message();
    let started = |credential: Option<&str>, created: u64| {
        commit(
            &db,
            SessionEvent::StepStarted {
                session_id: sid.clone(),
                assistant_message_id: aid.clone(),
                agent: "build".into(),
                model: ModelRef { id: "m".into(), provider_id: "p".into(), variant: None },
                credential_id: credential.map(String::from),
                snapshot: None,
                started: created,
            },
            created,
        )
    };
    started(Some("cred_first"), 1200);
    assert_eq!(assistant(&db, &sid, &aid).credential_id.as_deref(), Some("cred_first"));
    let raw: String = db
        .with(|c| c.query_row("SELECT data FROM session_message WHERE id = ?", [&aid], |r| r.get(0)))
        .unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&raw).unwrap()["credentialID"], json!("cred_first"));
    started(None, 1300);
    assert_eq!(assistant(&db, &sid, &aid).credential_id, None);
}

fn synthetic(sid: &str, text: &str) -> SessionEvent {
    SessionEvent::Synthetic { session_id: sid.into(), text: text.into(), description: None, metadata: None }
}

fn stored_seq(db: &Database, sid: &str) -> i64 {
    db.with(|c| c.query_row("SELECT seq FROM event_sequence WHERE aggregate_id = ?", [sid], |r| r.get::<_, i64>(0))).unwrap()
}

/// session-projector.test.ts "publishes after existing messages when the session counter is missing" (2.6.4,
/// #70879).
#[test]
fn publishes_after_existing_messages_when_the_session_counter_is_missing() {
    let (db, sid) = setup();
    db.with(|c| {
        c.execute("DELETE FROM event_sequence WHERE aggregate_id = ?", [&sid])?;
        c.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, 'assistant', 9, 0, 0, '{}')",
            [id::message(), sid.clone()],
        )
    })
    .unwrap();
    let (_, seq) = commit(&db, synthetic(&sid, "after recovery"), 2000);
    assert_eq!(seq, 10);
    assert_eq!(stored_seq(&db, &sid), 10);
}

/// "respects reserved sequences and retained events without a message projection" (2.6.4, #70879).
#[test]
fn respects_reserved_sequences_and_retained_events() {
    let (db, sid) = setup();
    db.with(|c| oc_storage::projector::reserve_seq(c, &sid, 8)).unwrap();
    let (event, seq) = commit(&db, SessionEvent::Renamed { session_id: sid.clone(), title: "renamed".into() }, 2000);
    assert_eq!(seq, 9);
    // ocd keeps no event log of its own; a retained row (upstream's optional retention) counts like one.
    db.with(|c| {
        c.execute(
            "INSERT INTO event (id, aggregate_id, seq, created, type, data) VALUES (?, ?, 9, 0, 'session.renamed.1', '{}')",
            [event, sid.clone()],
        )?;
        c.execute("UPDATE event_sequence SET seq = 0 WHERE aggregate_id = ?", [&sid])
    })
    .unwrap();
    assert_eq!(db.session_seq(&sid).unwrap(), 9);
    let (_, seq) = commit(&db, synthetic(&sid, "after rename"), 2100);
    assert_eq!(seq, 10);
}

/// "keeps batches above pending inputs after a session counter is rewound" (2.6.4, #70879).
#[test]
fn keeps_batches_above_pending_inputs_after_a_rewound_counter() {
    let (db, sid) = setup();
    commit(&db, synthetic(&sid, "first"), 2000);
    let (_, enqueued) = commit(
        &db,
        SessionEvent::InboxEnqueued {
            session_id: sid.clone(),
            inbox_id: id::message(),
            item: InboxItem { kind: "user".into(), payload: json!({"text": "pending"}), delivery: Delivery::Queue },
        },
        2100,
    );
    // Without retained events the pending inbox entry is the only record of its sequence.
    db.with(|c| c.execute("UPDATE event_sequence SET seq = 0 WHERE aggregate_id = ?", [&sid])).unwrap();
    // `setup` used sequence 0 and "first" 1, so the inbox row holds 2 (upstream's seeded session starts at -1).
    assert_eq!(enqueued, 2);
    let events = [synthetic(&sid, "second"), synthetic(&sid, "third")];
    let ids = [id::event(), id::event()];
    let committing: Vec<Committing> = events
        .iter()
        .zip(&ids)
        .map(|(event, eid)| Committing { id: eid, created: 2200, metadata: None, event, media: false, part_rows: false })
        .collect();
    let seqs = db.commit_session_events(&committing, |_, _, _| Ok(())).unwrap();
    assert_eq!(seqs, vec![3, 4]);
    assert_eq!(db.session_seq(&sid).unwrap(), 4);
}
