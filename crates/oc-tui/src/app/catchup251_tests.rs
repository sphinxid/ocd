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
