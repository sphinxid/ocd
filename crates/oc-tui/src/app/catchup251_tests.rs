//! The 2.5.1 catch-up of the terminal UI: interrupted Code Mode rows (#68000), reverts cut at the boundary's place
//! (#68219), and pasted images kept as files by history and the stash, read back on recall and send (#69123, #69213).

use super::tests::{app, render, session};
use super::*;
use serde_json::{Value, json};

fn messages(list: Value) -> Vec<Message> {
    serde_json::from_value(list).unwrap()
}

fn assistant(id: &str, created: i64, content: Value) -> Value {
    json!({"id": id, "type": "assistant", "agent": "build", "model": {"id": "claude-sonnet", "providerID": "anthropic"},
           "time": {"created": created, "completed": created + 1}, "finish": "stop", "content": content})
}

fn user(id: &str, text: &str, created: i64) -> Value {
    json!({"id": id, "type": "user", "text": text, "time": {"created": created}})
}

// ---- #68000: interrupted Code Mode rows -----------------------------------------------------------------------------

fn execute(calls: Value) -> Value {
    json!({"type": "tool", "id": "x", "name": "execute", "state": {"status": "completed", "input": {"code": "1"},
           "content": [{"type": "text", "text": "done"}], "metadata": {"toolCalls": calls}}, "time": {"created": 2, "completed": 3}})
}

/// `session-verbosity.test.ts` "execute counts its finished nested calls instead of itself": an interrupted call is
/// finished, a running one isn't.
#[test]
fn execute_counts_its_finished_nested_calls_instead_of_itself() {
    let mut a = app();
    let sid = session(&mut a);
    let calls = json!([
        {"tool": "read", "status": "completed"},
        {"tool": "read", "status": "interrupted"},
        {"tool": "custom.lookup", "status": "error"},
        {"tool": "custom.slow", "status": "running"},
    ]);
    a.store.messages.insert(sid.clone(), messages(json!([user("msg_1", "go", 1), assistant("msg_2", 2, json!([execute(calls), {"type": "text", "text": "Done."}]))])));
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("2 reads, 1 tool"), "{lines}");
}

/// An interrupted nested call's row: `›` and its call in the dimmed colour of an expanded one, between a finished
/// call's muted row and a failed one's error row.
#[test]
fn an_interrupted_nested_call_shows_dimmed() {
    let mut a = app();
    let sid = session(&mut a);
    a.config.set("session.verbosity", Some(json!("high")));
    let calls = json!([
        {"tool": "read", "status": "completed", "input": {"path": "a.ts"}},
        {"tool": "glob", "status": "interrupted", "input": {"pattern": "*.rs"}},
        {"tool": "custom.lookup", "status": "error"},
        {"tool": "custom.odd", "status": "cancelled"},
    ]);
    a.store.messages.insert(sid.clone(), messages(json!([user("msg_1", "go", 1), assistant("msg_2", 2, json!([execute(calls), {"type": "text", "text": "Done."}]))])));
    let (lines, _) = a.render_transcript_lines(&sid, 100);
    let t = a.theme().clone();
    let row = |needle: &str| lines.iter().find(|l| l.text().contains(needle)).unwrap_or_else(|| panic!("{needle:?} missing: {:#?}", lines.iter().map(|l| l.text()).collect::<Vec<_>>()));
    let color = |needle: &str, text: &str| row(needle).segs.iter().find(|s| s.text.contains(text)).unwrap().style.fg;
    assert_eq!(color("glob", "›"), Some(t.dec(t.text.muted).tui()));
    assert_eq!(color("glob", "glob"), Some(t.dec(t.text.muted).tui()));
    assert_eq!(color("read", "›"), Some(t.text.muted.tui()));
    assert_eq!(color("custom.lookup", "✗"), Some(t.text.feedback.error.base.tui()));
    assert!(!lines.iter().any(|l| l.text().contains("custom.odd")));
}

// ---- #68219: reverts cut at the boundary's place --------------------------------------------------------------------

/// `session-revert-order.test.tsx` "a staged revert at a queued prompt keeps the replies delivered before it": the
/// queued prompt msg_3 keeps the ID it was admitted with, so it sorts before msg_4, the reply delivered ahead of it.
#[test]
fn a_staged_revert_at_a_queued_prompt_keeps_the_replies_delivered_before_it() {
    let mut a = app();
    let sid = session(&mut a);
    a.store.messages.insert(
        sid.clone(),
        messages(json!([
            user("msg_1", "first prompt", 1),
            assistant("msg_4", 4, json!([{"type": "text", "text": "First answer"}])),
            user("msg_3", "queued prompt", 3),
            assistant("msg_5", 5, json!([{"type": "text", "text": "Queued answer"}])),
        ])),
    );
    let screen = render(&mut a, 100, 30).join("\n");
    assert!(screen.contains("queued prompt") && screen.contains("First answer"), "{screen}");
    a.store.apply(&Event {
        kind: "session.revert.staged".into(),
        data: json!({"sessionID": sid, "revert": {"messageID": "msg_3"}}),
        ..Default::default()
    });
    let screen = render(&mut a, 100, 30).join("\n");
    assert!(screen.contains("First answer"), "{screen}");
    assert!(!screen.contains("queued prompt") && !screen.contains("Queued answer"), "{screen}");
    assert!(screen.contains("1 message reverted"), "{screen}");
    // The reference rendering agrees.
    let (lines, _) = a.render_transcript_lines(&sid, 100);
    let text: Vec<String> = lines.iter().map(|l| l.text()).collect();
    assert!(text.iter().any(|l| l.contains("First answer")) && !text.iter().any(|l| l.contains("Queued answer")), "{text:#?}");
}

/// The banner counts the prompts from the boundary's place on (`messagesFromRevert`): an automation prompt's ID sorts
/// after the prompts that follow it. A boundary that isn't loaded hides by ID and counts none.
#[test]
fn the_revert_banner_counts_the_prompts_from_the_boundarys_place() {
    let mut a = app();
    let sid = session(&mut a);
    a.store.messages.insert(
        sid.clone(),
        messages(json!([
            user("msg_001", "first prompt", 1),
            assistant("msg_002", 2, json!([{"type": "text", "text": "First answer"}])),
            user("msg_aut_1_1", "Automation prompt", 3),
            assistant("msg_004", 4, json!([{"type": "text", "text": "Automation answer"}])),
            user("msg_005", "later prompt", 5),
            assistant("msg_006", 6, json!([{"type": "text", "text": "Later answer"}])),
        ])),
    );
    let stage = |a: &mut App, to: &str| {
        a.store.sessions.get_mut(&sid).unwrap().revert = Some(Revert { message_id: to.into(), ..Default::default() });
    };
    stage(&mut a, "msg_aut_1_1");
    let screen = render(&mut a, 100, 40).join("\n");
    assert!(screen.contains("2 messages reverted"), "{screen}");
    assert!(screen.contains("First answer") && !screen.contains("Automation answer") && !screen.contains("Later answer"), "{screen}");
    let (lines, _) = a.render_transcript_lines(&sid, 100);
    assert!(lines.iter().any(|l| l.text().contains("2 messages reverted")));
    // A boundary that isn't loaded: hidden by ID (everything after msg_003 here), and nothing counted.
    stage(&mut a, "msg_003");
    let screen = render(&mut a, 100, 40).join("\n");
    assert!(screen.contains("0 messages reverted"), "{screen}");
    assert!(screen.contains("First answer") && !screen.contains("Automation answer") && !screen.contains("Later answer"), "{screen}");
}

/// `/copy` takes the latest answer before the boundary's place (`messagesBeforeRevert`), every answer when the
/// boundary isn't loaded.
#[test]
fn copy_takes_the_last_answer_before_the_boundarys_place() {
    let list = messages(json!([
        user("msg_001", "first prompt", 1),
        assistant("msg_002", 2, json!([{"type": "text", "text": "before"}])),
        user("msg_aut_1_1", "Automation prompt", 3),
        assistant("msg_003", 4, json!([{"type": "text", "text": "after"}])),
    ]));
    assert_eq!(super::commands::last_assistant_text(&list, Some("msg_aut_1_1")).as_deref(), Some("before"));
    assert_eq!(super::commands::last_assistant_text(&list, Some("msg_001")), None);
    assert_eq!(super::commands::last_assistant_text(&list, Some("msg_000")).as_deref(), Some("after"));
    assert_eq!(super::commands::last_assistant_text(&list, None).as_deref(), Some("after"));
}

/// The context usage (`lastAssistantWithUsage`): the latest step with tokens after the last completed compaction,
/// before the boundary's place; none when the boundary isn't loaded.
#[test]
fn context_usage_is_the_latest_step_before_the_boundarys_place() {
    let tokens = |n: i64| json!({"input": n, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}});
    let with = |id: &str, n: i64| {
        let mut m = assistant(id, 1, json!([]));
        m["tokens"] = tokens(n);
        m
    };
    let list = messages(json!([
        user("msg_001", "a", 1),
        with("msg_002", 100),
        user("msg_aut_1_1", "b", 2),
        with("msg_003", 200),
        assistant("msg_004", 3, json!([])),
    ]));
    let id = |m: Option<&Message>| m.map(|m| m.id.clone());
    assert_eq!(id(super::view::last_assistant_with_usage(&list, None)), Some("msg_003".into()));
    assert_eq!(id(super::view::last_assistant_with_usage(&list, Some("msg_aut_1_1"))), Some("msg_002".into()));
    assert_eq!(id(super::view::last_assistant_with_usage(&list, Some("msg_000"))), None);
    let mut compacted = list.clone();
    compacted.insert(4, messages(json!([{"id": "msg_0035", "type": "compaction", "status": "completed", "time": {"created": 3}}])).remove(0));
    assert_eq!(id(super::view::last_assistant_with_usage(&compacted, None)), None);
    assert_eq!(id(super::view::last_assistant_with_usage(&compacted, Some("msg_0035"))), Some("msg_003".into()));
}
