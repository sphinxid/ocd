//! 2.6.7 (#74465, #72910): live session updates survive replays and reads in flight. Ported from
//! `solid-data.test.ts`, `solid-compaction.test.ts` and `solid-eviction.test.ts` (client) and `data.test.tsx` (TUI).
//!
//! A read here is what the app's `fetch_messages` does: [`Store::message_read_begin`] when the request goes out, the
//! server's answer when it is released, then [`Store::message_read_end`]. Events applied between the two are the
//! live events that raced the read. The server answers pages as upstream's test server does (newest first, 20 at a
//! time, a cursor names the message a page continues from).

use super::reread::{self, Read};
use super::*;

const SID: &str = "ses_refresh";
const MID: &str = "msg_assistant";

fn note(n: usize) -> Value {
    json!({ "id": format!("msg_{n:03}"), "type": "user", "text": format!("Message {n}"), "time": { "created": n } })
}

fn notes(first: usize, last: usize) -> Vec<Value> {
    (first..=last).map(note).collect()
}

fn tokens() -> Value {
    json!({ "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } })
}

/// `stream()`: a session whose server holds one note, and the events of one assistant message.
struct Setup {
    store: Store,
    server: Vec<Value>,
    requests: Vec<String>,
    seq: i64,
    /// The read in flight: its token and the history it was started with.
    held: Option<(u64, Vec<(String, bool)>)>,
    /// A read is queued after the one that settled.
    queued: bool,
}

impl Setup {
    fn new() -> Setup {
        Setup { store: Store::new("/project"), server: notes(1, 1), requests: vec![], seq: 0, held: None, queued: false }
    }

    fn event(&mut self, kind: &str, data: Value) -> Event {
        self.seq += 1;
        let mut d = if kind.starts_with("session.execution.") || kind.starts_with("session.inbox.") {
            json!({ "sessionID": SID })
        } else {
            json!({ "sessionID": SID, "assistantMessageID": MID })
        };
        d.as_object_mut().unwrap().extend(data.as_object().unwrap().clone());
        Event {
            id: format!("evt_{}", self.seq),
            created: self.seq,
            kind: kind.into(),
            location: Some(LocationRef { directory: "/project".into(), workspace_id: None }),
            durable: (!kind.ends_with(".delta")).then(|| Durable { aggregate_id: SID.into(), seq: self.seq, version: 1 }),
            data: d,
            ..Default::default()
        }
    }

    fn send(&mut self, kind: &str, data: Value) -> Event {
        let ev = self.event(kind, data);
        self.emit(&ev);
        ev
    }

    /// Apply an event as the app does: a transcript revalidation it asks for is `invalidate` + `sync`.
    fn emit(&mut self, ev: &Event) {
        for fx in self.store.apply(ev) {
            if fx == Effect::MessagesSync(SID.into()) {
                self.resync();
            }
        }
    }

    fn start(&mut self, started: i64) -> Event {
        self.send("session.step.started", json!({ "started": started, "agent": "build", "model": { "providerID": "demo", "id": "model" } }))
    }

    fn end(&mut self) -> Event {
        self.send("session.step.ended", json!({ "finish": "stop", "rawFinish": "end", "cost": 0, "tokens": tokens() }))
    }

    fn assistant(&self) -> &Message {
        self.store.messages(SID).iter().find(|m| m.id == MID && m.kind == "assistant").expect("Missing assistant message")
    }

    fn snapshot(&self) -> Value {
        serde_json::to_value(self.assistant()).unwrap()
    }

    fn ids(&self) -> Vec<String> {
        self.store.messages(SID).iter().map(|m| m.id.clone()).collect()
    }

    /// The server answers a read of the newest page (and the kept messages that were still running).
    fn answer(&mut self, history: &[(String, bool)]) -> Read {
        self.requests.push("message?limit=20".into());
        let page: Vec<Value> = self.server[self.server.len().saturating_sub(20)..].iter().rev().cloned().collect();
        let next = (self.server.len() > 20).then(|| page.last().unwrap()["id"].as_str().unwrap().to_string());
        let fetched: Vec<Message> = page.into_iter().filter_map(Message::from_value).collect();
        let ids: Vec<&str> = history.iter().map(|(id, _)| id.as_str()).collect();
        let first = fetched.last().map(|m| m.id.as_str());
        let stale: Vec<String> = reread::before(&ids, first)
            .map(|kept| kept.iter().filter(|id| history.iter().any(|(h, u)| h == *id && *u)).map(|id| id.to_string()).collect())
            .unwrap_or_default();
        let mut refreshed = vec![];
        for id in stale {
            self.requests.push(format!("message/{id}"));
            refreshed.extend(self.server.iter().find(|m| m["id"] == id.as_str()).cloned().and_then(Message::from_value));
        }
        Read { fetched, next, refreshed }
    }

    /// Invalidate and start a read, whose request waits until [`Setup::release`].
    fn hold(&mut self) {
        let history = self.store.history_snapshot(SID);
        let token = self.store.message_read_begin(SID).expect("a read already in flight");
        self.held = Some((token, history));
    }

    /// The held read's request is answered from the server as it is now. Whether another read is queued.
    fn release(&mut self) -> bool {
        let (token, history) = self.held.take().expect("no read held");
        let read = self.answer(&history);
        self.queued = self.store.message_read_end(SID, token, Some(read));
        self.queued
    }

    /// `message.sync` while a read is queued: the queued read runs (and any read queued after it).
    fn sync(&mut self) {
        while std::mem::take(&mut self.queued) {
            self.read_now();
        }
    }

    /// `message.invalidate` + `message.sync`: a read in flight is followed by another; otherwise one runs now.
    fn resync(&mut self) {
        if self.held.is_some() {
            assert_eq!(self.store.message_read_begin(SID), None);
            return;
        }
        self.read_now();
        self.sync();
    }

    fn read_now(&mut self) {
        let history = self.store.history_snapshot(SID);
        let token = self.store.message_read_begin(SID).unwrap();
        let read = self.answer(&history);
        self.queued |= self.store.message_read_end(SID, token, Some(read));
    }

    /// `message.loadMore({ all: true })`.
    fn load_more(&mut self) {
        let Some(page) = self.store.take_older_cursor(SID) else { return };
        let end = self.server.iter().position(|m| m["id"] == page.cursor.as_str()).unwrap();
        let older: Vec<Message> = self.server[..end].iter().rev().cloned().filter_map(Message::from_value).collect();
        self.store.prepend_page(SID, &page, older, None);
    }
}

fn texts(m: &Message) -> Vec<(String, String)> {
    m.content
        .iter()
        .map(|c| match c {
            Content::Text { text, .. } => ("text".to_string(), text.clone()),
            Content::Reasoning { text, .. } => ("reasoning".to_string(), text.clone()),
            Content::Tool(t) => (format!("tool:{}", t.id), t.state.status.clone()),
        })
        .collect()
}

fn part(kind: &str, text: &str) -> (String, String) {
    (kind.to_string(), text.to_string())
}

fn tool<'a>(m: &'a Message, id: &str) -> &'a ToolPart {
    m.content.iter().find_map(|c| matches!(c, Content::Tool(t) if t.id == id).then(|| if let Content::Tool(t) = c { t } else { unreachable!() })).unwrap()
}

// "replaying a %s start preserves each block and its deltas"
#[test]
fn replaying_a_start_preserves_each_block_and_its_deltas() {
    for kind in ["text", "reasoning"] {
        let mut setup = Setup::new();
        setup.start(1);
        let start = setup.send(&format!("session.{kind}.started"), json!({ "ordinal": 0 }));
        let delta = setup.send(&format!("session.{kind}.delta"), json!({ "ordinal": 0, "delta": "a" }));
        setup.emit(&start);
        setup.send(&format!("session.{kind}.delta"), json!({ "ordinal": 0, "delta": "b" }));
        assert_eq!(texts(setup.assistant()), [part(kind, "ab")]);
        let end = setup.send(&format!("session.{kind}.ended"), json!({ "ordinal": 0, "text": "ab" }));
        setup.send(&format!("session.{kind}.started"), json!({ "ordinal": 1 }));
        setup.emit(&start);
        setup.send(&format!("session.{kind}.delta"), json!({ "ordinal": 1, "delta": "c" }));
        setup.emit(&delta);
        assert_eq!(texts(setup.assistant())[1], part(kind, "c"));
        setup.emit(&end);
        setup.send(&format!("session.{kind}.delta"), json!({ "ordinal": 1, "delta": "d" }));
        assert_eq!(texts(setup.assistant()), [part(kind, "ab"), part(kind, "cd")]);
        setup.send(&format!("session.{kind}.ended"), json!({ "ordinal": 1, "text": "cde" }));
        assert_eq!(texts(setup.assistant())[1], part(kind, "cde"));
    }
}

// "replaying tool input preserves its arguments and distinct calls"
#[test]
fn replaying_tool_input_preserves_its_arguments_and_distinct_calls() {
    let mut setup = Setup::new();
    setup.start(1);
    let first = setup.send("session.tool.input.started", json!({ "id": "one", "name": "read" }));
    setup.send("session.tool.input.delta", json!({ "id": "one", "delta": "{}" }));
    setup.emit(&first);
    setup.send("session.tool.input.started", json!({ "id": "two", "name": "read" }));
    let a = setup.assistant();
    assert_eq!(a.content.len(), 2);
    assert_eq!(tool(a, "one").state.input, json!("{}"));
    assert_eq!(tool(a, "two").state.status, "streaming");
}

// "replaying a tool call after %s preserves its result"
#[test]
fn replaying_a_tool_call_after_its_result_preserves_it() {
    for outcome in ["success", "failed"] {
        let mut setup = Setup::new();
        setup.start(1);
        let start = setup.send("session.tool.input.started", json!({ "id": "one", "name": "read" }));
        let call = setup.send("session.tool.called", json!({ "id": "one", "input": {}, "executed": false }));
        let content = json!([{ "type": "file", "uri": "data:image/png;base64,YQ==", "mime": "image/png" }]);
        let error = json!({ "type": "aborted", "message": "Cancelled" });
        let mut data = json!({ "id": "one", "executed": true, "content": content });
        if outcome == "failed" {
            data["error"] = error.clone();
        }
        setup.send(&format!("session.tool.{outcome}"), data);
        setup.emit(&call);
        setup.emit(&start);
        let t = tool(setup.assistant(), "one");
        assert_eq!(t.executed, Some(true));
        assert_eq!(t.state.status, if outcome == "success" { "completed" } else { "error" });
        assert_eq!(serde_json::to_value(&t.state.content).unwrap(), content);
        if outcome == "failed" {
            assert_eq!(t.state.error.as_ref().unwrap().kind, "aborted");
        }
        assert_eq!(setup.assistant().content.len(), 1);
    }
}

// "replaying step start after a retry and step.%s preserves settlement"
#[test]
fn replaying_step_start_after_a_retry_and_settlement_preserves_it() {
    for outcome in ["ended", "failed"] {
        let mut setup = Setup::new();
        let start = setup.start(1);
        let error = json!({ "type": "aborted", "message": "Cancelled" });
        setup.send("session.retry.scheduled", json!({ "attempt": 2, "at": 3, "error": error }));
        setup.start(3);
        assert_eq!(setup.assistant().retry, None);
        assert_eq!(setup.assistant().time.created, 3);
        if outcome == "ended" {
            setup.end();
        } else {
            setup.send("session.step.failed", json!({ "error": error }));
        }
        setup.emit(&start);
        let a = setup.assistant();
        assert_eq!((a.time.created, a.time.completed), (3, Some(4)));
        if outcome == "ended" {
            assert_eq!(a.finish.as_deref(), Some("stop"));
        } else {
            assert_eq!(a.finish.as_deref(), Some("error"));
            assert_eq!(a.error.as_ref().unwrap().kind, "aborted");
        }
    }
}

// "an older step start cannot clear backoff or rewind a retry in progress"
#[test]
fn an_older_step_start_cannot_clear_backoff_or_rewind_a_retry() {
    let mut setup = Setup::new();
    let original = setup.start(1);
    setup.send("session.retry.scheduled", json!({ "attempt": 2, "at": 3, "error": { "type": "aborted", "message": "Cancelled" } }));
    setup.emit(&original);
    assert_eq!(setup.assistant().retry.as_ref().map(|r| r.attempt), Some(2));
    let retry = setup.start(3);
    setup.send("session.step.first-token", json!({}));
    setup.emit(&original);
    setup.emit(&retry);
    assert_eq!(setup.assistant().retry, None);
    assert_eq!(setup.assistant().time, MessageTime { created: 3, first_token: Some(4), ..Default::default() });
}

// "a replayed text delta cannot extend a completed answer"
#[test]
fn a_replayed_text_delta_cannot_extend_a_completed_answer() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    let delta = setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "Late" }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Final" }));
    setup.end();
    setup.emit(&delta);
    assert_eq!(texts(setup.assistant()), [part("text", "Final")]);
}

// "reconnect revalidates missed %s starts on a cached assistant"
#[test]
fn reconnect_revalidates_missed_starts_on_a_cached_assistant() {
    for kind in ["text", "reasoning"] {
        let mut setup = Setup::new();
        setup.start(1);
        let row = setup.snapshot();
        let mut short = row.clone();
        short["content"] = json!([{ "type": kind, "text": "Short" }]);
        setup.server.push(short);
        setup.hold();
        setup.send(&format!("session.{kind}.ended"), json!({ "ordinal": 0, "text": "Full answer" }));
        setup.end();
        setup.send("session.execution.succeeded", json!({}));
        let mut full = row.clone();
        full["content"] = json!([{ "type": kind, "text": "Full answer" }]);
        full["finish"] = json!("stop");
        full["time"] = json!({ "created": 1, "completed": 3 });
        assert!(setup.release());
        setup.server = vec![full, json!({ "id": "msg_4", "type": "idle", "outcome": "succeeded", "time": { "created": 4 } })];
        setup.sync();
        assert_eq!(texts(setup.assistant()), [part(kind, "Full answer")]);
        assert_eq!(setup.assistant().finish.as_deref(), Some("stop"));
        assert_eq!(setup.requests.len(), 2);
    }
}

// "reconnect does not renumber %s blocks across a gap"
#[test]
fn reconnect_does_not_renumber_blocks_across_a_gap() {
    for kind in ["text", "reasoning"] {
        let mut setup = Setup::new();
        setup.start(1);
        let row = setup.snapshot();
        let mut first = row.clone();
        first["content"] = json!([{ "type": kind, "text": "First" }]);
        setup.server.push(first);
        setup.hold();
        let start = setup.send(&format!("session.{kind}.started"), json!({ "ordinal": 1 }));
        setup.emit(&start);
        setup.send(&format!("session.{kind}.delta"), json!({ "ordinal": 1, "delta": "Second" }));
        setup.send(&format!("session.{kind}.ended"), json!({ "ordinal": 1, "text": "Second" }));
        assert!(setup.assistant().content.is_empty());
        assert!(setup.release());
        let mut both = row.clone();
        both["content"] = json!([{ "type": kind, "text": "First" }, { "type": kind, "text": "Second" }]);
        setup.server = vec![both];
        setup.sync();
        setup.emit(&start);
        assert_eq!(texts(setup.assistant()), [part(kind, "First"), part(kind, "Second")]);
        assert_eq!(setup.requests.len(), 2);
    }
}

// "a missing ordinal cannot overwrite the previous text during reconnect"
#[test]
fn a_missing_ordinal_cannot_overwrite_the_previous_text_during_reconnect() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "First" }));
    let row = setup.snapshot();
    setup.server.push(row.clone());
    setup.hold();
    setup.send("session.text.delta", json!({ "ordinal": 1, "delta": "Partial" }));
    setup.send("session.text.ended", json!({ "ordinal": 1, "text": "Second" }));
    assert_eq!(texts(setup.assistant()), [part("text", "First")]);
    assert!(setup.release());
    setup.server.last_mut().unwrap()["content"].as_array_mut().unwrap().push(json!({ "type": "text", "text": "Second" }));
    setup.sync();
    assert_eq!(texts(setup.assistant()), [part("text", "First"), part("text", "Second")]);
    assert_eq!(setup.requests.len(), 2);
}

// "reconnect revalidates a tool result after missing the %s"
#[test]
fn reconnect_revalidates_a_tool_result_after_missing_its_start_or_call() {
    for missed in ["start", "call"] {
        let mut setup = Setup::new();
        setup.start(1);
        if missed == "call" {
            setup.send("session.tool.input.started", json!({ "id": "one", "name": "read" }));
        }
        let row = setup.snapshot();
        let tool_part = json!({ "type": "tool", "id": "one", "name": "read", "time": { "created": 2, "ran": 3 } });
        let mut running = row.clone();
        let mut t = tool_part.clone();
        t["state"] = json!({ "status": "running", "input": {}, "metadata": {} });
        running["content"] = json!([t]);
        setup.server.push(running);
        setup.hold();
        let content = json!([{ "type": "text", "text": "Result" }]);
        setup.send("session.tool.success", json!({ "id": "one", "executed": true, "content": content }));
        setup.end();
        if missed == "start" {
            setup.send("session.execution.succeeded", json!({}));
        }
        assert!(setup.release());
        let mut done = row.clone();
        let mut t = tool_part.clone();
        t["state"] = json!({ "status": "completed", "input": {}, "content": content });
        done["content"] = json!([t]);
        done["time"] = json!({ "created": 1, "completed": 4 });
        setup.server = vec![done];
        setup.sync();
        let t = tool(setup.assistant(), "one");
        assert_eq!(t.state.status, "completed");
        assert_eq!(serde_json::to_value(&t.state.content).unwrap(), content);
        assert_eq!(setup.requests.len(), 2, "{missed}");
    }
}

// "reconnect preserves a missed text ending when the next block streams during the read"
#[test]
fn reconnect_preserves_a_missed_text_ending_when_the_next_block_streams() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "Draft reply" }));
    let mut row = setup.snapshot();
    row["content"] = json!([{ "type": "text", "text": "Final" }]);
    setup.server.push(row);
    setup.hold();
    setup.send("session.text.started", json!({ "ordinal": 1 }));
    setup.send("session.text.ended", json!({ "ordinal": 1, "text": "More" }));
    setup.end();
    setup.send("session.execution.succeeded", json!({}));
    assert!(!setup.release());
    assert_eq!(texts(setup.assistant()), [part("text", "Final"), part("text", "More")]);
    assert_eq!(setup.requests.len(), 1);
}

// "reconnect waits for the full text of an untouched open block after a sibling update"
#[test]
fn reconnect_waits_for_the_full_text_of_an_untouched_open_block() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.tool.input.started", json!({ "id": "one", "name": "read" }));
    setup.send("session.tool.called", json!({ "id": "one", "input": {}, "executed": false }));
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    let row = setup.snapshot();
    setup.server.push(row);
    setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "Hel" }));
    setup.hold();
    setup.send("session.tool.success", json!({ "id": "one", "executed": true, "content": [{ "type": "text", "text": "Done" }] }));
    setup.release();
    setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "lo" }));
    assert_eq!(texts(setup.assistant())[1], part("text", ""));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Hello" }));
    assert_eq!(texts(setup.assistant())[1], part("text", "Hello"));
}

// "reconnect merges only live tool progress and settlements over the snapshot"
#[test]
fn reconnect_merges_only_live_tool_progress_and_settlements() {
    let mut setup = Setup::new();
    setup.start(1);
    for id in ["server", "local", "settled"] {
        setup.send("session.tool.input.started", json!({ "id": id, "name": "read" }));
        setup.send("session.tool.called", json!({ "id": id, "input": {}, "executed": false }));
    }
    let mut row = setup.snapshot();
    for part in row["content"].as_array_mut().unwrap() {
        part["state"]["metadata"] = json!({ "progress": 10 });
    }
    setup.server.push(row);
    setup.hold();
    setup.send("session.tool.progress", json!({ "id": "local", "metadata": { "progress": 20 } }));
    setup.send("session.tool.success", json!({ "id": "settled", "executed": true, "content": [{ "type": "text", "text": "Done" }] }));
    assert!(!setup.release());
    let a = setup.assistant();
    assert_eq!(tool(a, "server").state.metadata, Some(json!({ "progress": 10 })));
    assert_eq!(tool(a, "local").state.metadata, Some(json!({ "progress": 20 })));
    assert_eq!(tool(a, "settled").state.status, "completed");
    assert_eq!(setup.requests.len(), 1);
}

// "reconnect revalidates a missed same-ID retry start when the answer settles during the read"
#[test]
fn reconnect_revalidates_a_missed_same_id_retry_start() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.retry.scheduled", json!({ "attempt": 2, "at": 3, "error": { "type": "aborted", "message": "Cancelled" } }));
    let mut row = setup.snapshot();
    row.as_object_mut().unwrap().remove("retry");
    row["time"] = json!({ "created": 3 });
    row["content"] = json!([]);
    setup.server.push(row.clone());
    setup.hold();
    setup.send("session.step.first-token", json!({}));
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Full answer" }));
    setup.end();
    setup.send("session.execution.succeeded", json!({}));
    assert!(setup.release());
    assert_eq!(texts(setup.assistant()), [part("text", "Full answer")]);
    assert_eq!(setup.assistant().finish.as_deref(), Some("stop"));
    let mut settled = row.clone();
    settled["time"] = json!({ "created": 3, "firstToken": 3, "completed": 6 });
    settled["finish"] = json!("stop");
    settled["content"] = json!([{ "type": "text", "text": "Full answer" }]);
    setup.server = notes(1, 1);
    setup.server.extend([settled, json!({ "id": "msg_7", "type": "idle", "outcome": "succeeded", "time": { "created": 7 } })]);
    setup.sync();
    let a = setup.assistant();
    assert_eq!(a.time, MessageTime { created: 3, first_token: Some(3), completed: Some(6), ..Default::default() });
    assert_eq!(a.finish.as_deref(), Some("stop"));
    assert_eq!(texts(a), [part("text", "Full answer")]);
    assert_eq!(setup.ids(), ["msg_001", MID, "msg_7"]);
    assert_eq!(setup.requests.len(), 2);
}

// "a same-ID retry that finishes during a read survives until a later refresh"
#[test]
fn a_same_id_retry_that_finishes_during_a_read_survives_until_a_later_refresh() {
    let mut setup = Setup::new();
    setup.start(1);
    setup.send("session.retry.scheduled", json!({ "attempt": 2, "at": 3, "error": { "type": "aborted", "message": "Cancelled" } }));
    let row = setup.snapshot();
    setup.server.push(row);
    setup.hold();
    setup.start(3);
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Done" }));
    setup.end();
    setup.send("session.execution.succeeded", json!({}));
    setup.release();
    assert_eq!(setup.ids(), ["msg_001", MID, "msg_7"]);
    let a = setup.assistant();
    assert_eq!(a.retry, None);
    assert_eq!((a.time.created, a.time.completed), (3, Some(6)));
    assert_eq!(a.finish.as_deref(), Some("stop"));
    assert_eq!(texts(a), [part("text", "Done")]);
    setup.resync();
    assert_eq!(setup.assistant().retry.as_ref().map(|r| r.attempt), Some(2));
    assert!(setup.assistant().content.is_empty());
}

// "a delayed read cannot restore a retry cleared after a failed step"
#[test]
fn a_delayed_read_cannot_restore_a_retry_cleared_after_a_failed_step() {
    let mut setup = Setup::new();
    setup.start(1);
    let error = json!({ "type": "provider.transport", "message": "Disconnected" });
    setup.send("session.step.failed", json!({ "error": error }));
    setup.send("session.retry.scheduled", json!({ "attempt": 2, "at": 4, "error": error }));
    let row = setup.snapshot();
    setup.server.push(row);
    setup.hold();
    setup.send("session.execution.interrupted", json!({ "reason": "user" }));
    setup.release();
    assert_eq!(setup.assistant().retry, None);
}

// "a delayed read merges tool settlements (%s assistant)"
#[test]
fn a_delayed_read_merges_tool_settlements() {
    for row in ["new", "existing", "kept"] {
        let mut setup = Setup::new();
        let start = |setup: &mut Setup| {
            setup.start(1);
            for id in ["server", "local"] {
                setup.send("session.tool.input.started", json!({ "id": id, "name": "read" }));
                setup.send("session.tool.called", json!({ "id": id, "input": {}, "executed": false }));
            }
            let snapshot = setup.snapshot();
            setup.server.push(snapshot);
            setup.server.len() - 1
        };
        let before = if row == "new" { None } else { Some(start(&mut setup)) };
        if row == "kept" {
            setup.server.extend(notes(2, 21));
            setup.resync();
            setup.load_more();
        }
        setup.hold();
        let at = match before {
            Some(at) => at,
            None => start(&mut setup),
        };
        // The server settles its call before it answers.
        let file = json!({ "type": "file", "uri": "data:image/png;base64,YQ==", "mime": "image/png" });
        let snapshot = &mut setup.server[at];
        snapshot["content"][0]["state"] = json!({ "status": "completed", "input": {}, "content": [file] });
        snapshot["content"][0]["time"]["completed"] = json!(6);
        let content = json!([{ "type": "text", "text": "Local" }]);
        setup.send("session.tool.success", json!({ "id": "local", "executed": true, "content": content }));
        setup.release();
        let a = setup.assistant();
        assert_eq!(tool(a, "server").state.status, "completed", "{row}");
        assert_eq!(serde_json::to_value(&tool(a, "server").state.content).unwrap(), json!([file]));
        assert_eq!(tool(a, "local").state.status, "completed");
        assert_eq!(serde_json::to_value(&tool(a, "local").state.content).unwrap(), content);
        let server: Vec<String> = setup.server.iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(setup.ids(), server, "{row}");
    }
}

// "an open snapshot cannot undo authoritative text %s"
#[test]
fn an_open_snapshot_cannot_undo_authoritative_text() {
    for text in ["final", "done"] {
        let mut setup = Setup::new();
        setup.start(1);
        setup.send("session.text.started", json!({ "ordinal": 0 }));
        setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "draft" }));
        let row = setup.snapshot();
        setup.server.push(row);
        setup.hold();
        setup.send("session.text.ended", json!({ "ordinal": 0, "text": text }));
        if text == "done" {
            setup.end();
        }
        setup.release();
        assert_eq!(texts(setup.assistant()), [part("text", text)]);
    }
}

// "delivery, answer and idle boundary survive an earlier transcript read in order"
#[test]
fn delivery_answer_and_idle_boundary_survive_an_earlier_read_in_order() {
    let mut setup = Setup::new();
    setup.hold();
    setup.send("session.inbox.enqueued", json!({ "inboxID": "msg_prompt", "item": { "type": "user", "delivery": "steer", "payload": { "text": "Continue" } } }));
    setup.send("session.inbox.delivered", json!({ "inboxID": "msg_prompt" }));
    setup.start(3);
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Done" }));
    setup.end();
    setup.send("session.execution.succeeded", json!({}));
    setup.release();
    let list = setup.store.messages(SID);
    let kinds: Vec<(&str, &str)> = list.iter().map(|m| (m.id.as_str(), m.kind.as_str())).collect();
    assert_eq!(kinds, [("msg_001", "user"), ("msg_prompt", "user"), (MID, "assistant"), ("msg_7", "idle")]);
    assert_eq!(list[1].text.as_deref(), Some("Continue"));
    assert_eq!(list[1].time.created, 2);
    assert_eq!(texts(&list[2]), [part("text", "Done")]);
    assert_eq!(list[2].finish.as_deref(), Some("stop"));
    assert_eq!(list[3].outcome.as_deref(), Some("succeeded"));
}

// "joining mid-step revalidates the first page when the assistant settles before it loads"
#[test]
fn joining_mid_step_revalidates_the_first_page_when_the_assistant_settles_first() {
    let mut setup = Setup::new();
    let row = json!({ "id": MID, "type": "assistant", "agent": "build", "model": { "providerID": "demo", "id": "model" }, "time": { "created": 1 }, "content": [] });
    setup.server.push(row.clone());
    setup.hold();
    setup.send("session.text.started", json!({ "ordinal": 0 }));
    setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Done" }));
    setup.end();
    setup.send("session.execution.succeeded", json!({}));
    assert!(setup.release());
    let mut settled = row.clone();
    settled["time"] = json!({ "created": 1, "completed": 3 });
    settled["finish"] = json!("stop");
    settled["content"] = json!([{ "type": "text", "text": "Done" }]);
    setup.server = notes(1, 1);
    setup.server.extend([settled, json!({ "id": "msg_4", "type": "idle", "outcome": "succeeded", "time": { "created": 4 } })]);
    setup.sync();
    let a = setup.assistant();
    assert_eq!(texts(a), [part("text", "Done")]);
    assert_eq!((a.finish.as_deref(), a.time.completed), (Some("stop"), Some(3)));
    assert_eq!(setup.ids(), ["msg_001", MID, "msg_4"]);
    assert_eq!(setup.requests.len(), 2);
}

// "a delayed read keeps the longer %s text prefix"
#[test]
fn a_delayed_read_keeps_the_longer_text_prefix() {
    for side in ["server", "local"] {
        let mut setup = Setup::new();
        setup.hold();
        setup.start(1);
        setup.send("session.text.started", json!({ "ordinal": 0 }));
        setup.send("session.text.delta", json!({ "ordinal": 0, "delta": if side == "local" { "Hello" } else { "He" } }));
        let mut row = setup.snapshot();
        row["content"] = json!([{ "type": "text", "text": if side == "server" { "Hello" } else { "He" } }]);
        setup.server.push(row);
        setup.release();
        setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "!" }));
        assert_eq!(texts(setup.assistant()), [part("text", "Hello!")], "{side}");
    }
}

// "a delayed transcript (assistant %s) keeps live progress or a newer server settlement"
#[test]
fn a_delayed_transcript_keeps_live_progress_or_a_newer_server_settlement() {
    for state in ["missing", "empty", "settled"] {
        let mut setup = Setup::new();
        setup.hold();
        setup.send("session.execution.started", json!({}));
        setup.start(1);
        if state != "missing" {
            let mut row = setup.snapshot();
            row["content"] = if state == "settled" { json!([{ "type": "text", "text": "Done" }]) } else { json!([]) };
            row["time"] = if state == "settled" { json!({ "created": 1, "completed": 5 }) } else { json!({ "created": 1 }) };
            setup.server.push(row);
        }
        setup.send("session.text.started", json!({ "ordinal": 0 }));
        setup.release();
        if state == "settled" {
            assert_eq!(setup.assistant().time.completed, Some(5));
            assert_eq!(texts(setup.assistant()), [part("text", "Done")]);
            continue;
        }
        setup.send("session.text.delta", json!({ "ordinal": 0, "delta": "Hi" }));
        assert_eq!(setup.ids(), ["msg_001", MID], "{state}");
        assert_eq!(texts(setup.assistant()), [part("text", "Hi")]);
        setup.send("session.text.ended", json!({ "ordinal": 0, "text": "Hi!" }));
        setup.end();
        setup.send("session.execution.succeeded", json!({}));
        assert_eq!(setup.assistant().finish.as_deref(), Some("stop"));
        assert_eq!(texts(setup.assistant()), [part("text", "Hi!")]);
        setup.server = notes(1, 1);
        setup.resync();
        assert_eq!(setup.ids(), ["msg_001"], "{state}");
    }
}

// ---- solid-compaction.test.ts -------------------------------------------------------------------

fn compaction_event(kind: &str, seq: i64, data: Value) -> Event {
    Event {
        id: if kind == "session.compaction.started" { format!("evt_{seq}") } else { "evt_end".into() },
        created: 10,
        kind: kind.into(),
        durable: Some(Durable { aggregate_id: "ses_compact".into(), seq, version: 1 }),
        data,
        ..Default::default()
    }
}

fn compactions(store: &Store) -> Vec<(String, String)> {
    store.messages("ses_compact").iter().map(|m| (m.id.clone(), m.status.clone().unwrap_or_default())).collect()
}

// "a replayed compaction.%s cannot append or settle the next compaction"
#[test]
fn a_replayed_compaction_settlement_cannot_append_or_settle_the_next() {
    for kind in ["ended", "failed"] {
        let settled = if kind == "ended" { "completed" } else { "failed" };
        let start = |inbox: &str, seq: i64| {
            compaction_event("session.compaction.started", seq, json!({ "sessionID": "ses_compact", "inputID": inbox, "reason": "manual" }))
        };
        let settlement = if kind == "ended" {
            compaction_event("session.compaction.ended", 2, json!({ "sessionID": "ses_compact", "reason": "manual", "text": "Summary" }))
        } else {
            compaction_event("session.compaction.failed", 2, json!({ "sessionID": "ses_compact", "reason": "manual", "error": { "type": "aborted", "message": "Cancelled" } }))
        };
        let read = |list: Vec<Message>| Read { fetched: list.into_iter().rev().collect(), ..Default::default() };
        let mut store = Store::new("/project");
        store.apply(&start("msg_first", 1));
        let snapshot = store.messages("ses_compact").to_vec();
        let joining = snapshot.clone();
        let token = store.message_read_begin("ses_compact").unwrap();
        store.apply(&settlement);
        assert!(!store.message_read_end("ses_compact", token, Some(read(snapshot))));
        let first = &store.messages("ses_compact")[0];
        if kind == "ended" {
            assert_eq!((first.status.as_deref(), first.summary.as_deref()), (Some("completed"), Some("Summary")));
        } else {
            assert_eq!((first.status.as_deref(), first.error.as_ref().map(|e| e.kind.as_str())), (Some("failed"), Some("aborted")));
        }
        let completed = store.messages("ses_compact").to_vec();
        store.apply(&settlement);
        store.apply(&start("msg_second", 3));
        store.apply(&settlement);
        assert_eq!(compactions(&store), [("msg_first".to_string(), settled.to_string()), ("msg_second".to_string(), "running".to_string())]);

        let mut late = Store::new("/project");
        late.apply(&settlement);
        late.apply(&settlement);
        assert_eq!(compactions(&late), [("msg_end".to_string(), settled.to_string())]);

        // A late join can read a page from before the start, during compaction, or after settlement.
        for snapshot in [None, Some(joining.clone()), Some(completed.clone())] {
            let mut join = Store::new("/project");
            let token = join.message_read_begin("ses_compact").unwrap();
            join.apply(&settlement);
            let again = join.message_read_end("ses_compact", token, Some(read(snapshot.clone().unwrap_or_default())));
            assert_eq!(join.messages("ses_compact").len(), 1);
            if again {
                let token = join.message_read_begin("ses_compact").unwrap();
                join.message_read_end("ses_compact", token, Some(read(snapshot.clone().unwrap_or_default())));
            }
            join.apply(&settlement);
            let id = if snapshot.is_some() { "msg_first" } else { "msg_end" };
            assert_eq!(compactions(&join), [(id.to_string(), settled.to_string())], "{kind} {snapshot:?}");
        }
    }
}

// ---- solid-eviction.test.ts ---------------------------------------------------------------------

fn page(id: &str) -> Vec<Message> {
    vec![Message::from_value(json!({ "id": id, "type": "user", "text": id, "time": { "created": 0 } })).unwrap()]
}

fn session(id: &str, parent: Option<&str>) -> SessionInfo {
    serde_json::from_value(json!({
        "id": id, "parentID": parent, "projectID": "global", "title": id, "location": { "directory": "/project" },
        "time": { "created": 1, "updated": 1 },
    }))
    .unwrap()
}

// "evicting a session retires both the active transcript read and its queued replacement"
#[test]
fn evicting_a_session_retires_the_active_read_and_its_queued_replacement() {
    let mut store = Store::new("/project");
    let token = store.message_read_begin("ses_child").unwrap();
    assert_eq!(store.message_read_begin("ses_child"), None);
    store.evict("ses_child");
    assert!(!store.message_read_end("ses_child", token, Some(Read { fetched: page("msg_page"), ..Default::default() })));
    assert!(store.messages("ses_child").is_empty());
    let token = store.message_read_begin("ses_child").unwrap();
    store.message_read_end("ses_child", token, Some(Read { fetched: page("msg_page"), ..Default::default() }));
    assert_eq!(store.messages("ses_child").len(), 1);
}

// "a deleted session's active and queued reads cannot clear a new read"
#[test]
fn a_deleted_sessions_reads_cannot_clear_a_new_read() {
    let mut store = Store::new("/project");
    let active = store.message_read_begin("ses_child").unwrap();
    assert_eq!(store.message_read_begin("ses_child"), None);
    store.apply(&Event { id: "evt_delete".into(), kind: "session.deleted".into(), data: json!({ "sessionID": "ses_child" }), ..Default::default() });
    store.remember(session("ses_child", None));
    let replacement = store.message_read_begin("ses_child").unwrap();
    assert!(!store.message_read_end("ses_child", active, Some(Read { fetched: page("msg_stale"), ..Default::default() })));
    assert!(store.messages("ses_child").is_empty());
    assert!(store.message_reading("ses_child"));
    store.message_read_end("ses_child", replacement, Some(Read { fetched: page("msg_page"), ..Default::default() }));
    assert_eq!(store.messages("ses_child").iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["msg_page"]);
}

// "a late page cannot publish or clear its replacement after %s"
#[test]
fn a_late_page_cannot_publish_or_clear_its_replacement() {
    for action in ["evict", "delete"] {
        let mut store = Store::new("/project");
        let id = "ses_child";
        let sync = |store: &mut Store| {
            let token = store.message_read_begin(id).unwrap();
            store.message_read_end(id, token, Some(Read { fetched: page("msg_page"), next: Some("msg_page".into()), ..Default::default() }));
        };
        sync(&mut store);
        let stale = store.take_older_cursor(id).unwrap();
        if action == "evict" {
            store.evict(id);
        } else {
            store.apply(&Event { id: "evt_delete".into(), kind: "session.deleted".into(), data: json!({ "sessionID": id }), ..Default::default() });
        }
        assert!(store.messages(id).is_empty());
        assert_eq!(store.is_missing(id), action == "delete");
        store.remember(session(id, None));
        sync(&mut store);
        let replacement = store.take_older_cursor(id).unwrap();
        assert_eq!(stale.cursor, replacement.cursor);
        store.prepend_page(id, &stale, page("msg_stale"), None);
        assert_eq!(store.messages(id).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["msg_page"]);
        assert!(store.has_older(id));
        store.prepend_page(id, &replacement, page("msg_older"), None);
        assert_eq!(store.messages(id).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["msg_older", "msg_page"]);
        assert!(!store.has_older(id), "{action}");
    }
}

// "a move replaces the whole location and survives an older %s read"
#[test]
fn a_move_replaces_the_whole_location_and_survives_an_older_read() {
    let mut child = session("ses_child", Some("ses_parent"));
    child.location = LocationRef { directory: "/old".into(), workspace_id: Some("wrk_old".into()) };
    child.subpath = Some("old".into());
    let mut store = Store::new("/project");
    store.remember(child.clone());
    let reading = store.session_read_begin();
    store.apply(&Event {
        id: "evt_move".into(),
        created: 2,
        kind: "session.moved".into(),
        durable: Some(Durable { aggregate_id: "ses_child".into(), seq: 2, version: 1 }),
        data: json!({ "sessionID": "ses_child", "location": { "directory": "/new" }, "projectID": "new" }),
        ..Default::default()
    });
    let moved = LocationRef { directory: "/new".into(), workspace_id: None };
    assert_eq!(store.session("ses_child").unwrap().location, moved);
    let moves = store.session_read_end(reading);
    store.remember_read(child.clone(), &moves);
    let info = store.session("ses_child").unwrap();
    assert_eq!((&info.location, info.project_id.as_str(), info.subpath.as_deref()), (&moved, "new", None));
    let reading = store.session_read_begin();
    let moves = store.session_read_end(reading);
    store.remember_read(child.clone(), &moves);
    assert_eq!(store.session("ses_child").unwrap().location, child.location);
}

fn form(id: &str) -> FormInfo {
    FormInfo { id: id.into(), session_id: "ses_child".into(), title: "Question".into(), fields: vec![json!({ "type": "string", "key": "answer" })], ..Default::default() }
}

fn form_ids(store: &Store) -> Vec<String> {
    store.forms_for("ses_child").iter().map(|f| f.id.clone()).collect()
}

// "form hydration merges creations and cancellations that overtake the list"
#[test]
fn form_hydration_merges_creations_and_cancellations_that_overtake_the_list() {
    let mut store = Store::new("/project");
    let reading = store.form_read_begin("ses_child");
    store.apply(&Event {
        id: "evt_create".into(),
        created: 1,
        location: Some(LocationRef { directory: "/project".into(), workspace_id: None }),
        kind: "form.created".into(),
        data: json!({ "form": form("frm_live") }),
        ..Default::default()
    });
    store.apply(&Event { id: "evt_cancel".into(), created: 2, kind: "form.cancelled".into(), data: json!({ "sessionID": "ses_child", "id": "frm_cancelled" }), ..Default::default() });
    assert_eq!(form_ids(&store), ["frm_live"]);
    assert!(store.form_read_end("ses_child", reading, Some(vec![form("frm_keep"), form("frm_cancelled")])));
    assert_eq!(form_ids(&store), ["frm_keep", "frm_live"]);
    let reading = store.form_read_begin("ses_child");
    store.form_read_end("ses_child", reading, Some(vec![form("frm_keep"), form("frm_cancelled")]));
    assert_eq!(form_ids(&store), ["frm_keep", "frm_cancelled"]);
}

// ---- data.test.tsx (TUI) ------------------------------------------------------------------------

// "syncing a family's permissions and forms wakes its readers only for sessions with something pending"
#[test]
fn syncing_a_familys_permissions_and_forms_changes_only_sessions_with_something_pending() {
    let children: Vec<String> = (0..50).map(|i| format!("ses_child_{i}")).collect();
    let permission = |sid: &str| PermissionRequest { id: "per_waiting".into(), session_id: sid.into(), action: "bash".into(), resources: vec!["ls".into()], ..Default::default() };
    let waiting = FormInfo { id: "frm_waiting".into(), session_id: "ses_child_9".into(), title: "Input requested".into(), ..Default::default() };
    let mut store = Store::new("/project");
    let attention = |store: &Store| -> Vec<String> {
        children
            .iter()
            .flat_map(|id| store.permissions_for(id).into_iter().map(|p| p.id.clone()).chain(store.forms_for(id).into_iter().map(|f| f.id.clone())))
            .collect()
    };
    let mut changes = 0;
    for id in &children {
        let list = if id == "ses_child_7" { vec![permission(id)] } else { vec![] };
        changes += store.apply_permission_list(id, list) as usize;
        let reading = store.form_read_begin(id);
        let forms = if id == "ses_child_9" { vec![waiting.clone()] } else { vec![] };
        changes += store.form_read_end(id, reading, Some(forms)) as usize;
    }
    assert_eq!(attention(&store), ["per_waiting", "frm_waiting"]);
    assert_eq!(changes, 2);
    // Sessions with nothing pending store nothing.
    assert!(!store.permissions.contains_key("ses_child_0") && !store.forms.contains_key("ses_child_0"));

    // A request answered elsewhere still clears on the next read.
    let mut changes = 0;
    for id in &children {
        changes += store.apply_permission_list(id, vec![]) as usize;
    }
    assert_eq!(attention(&store), ["frm_waiting"]);
    assert_eq!(changes, 1);
}
