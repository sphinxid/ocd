//! `solid-data.test.ts` (2.4.3): re-reading the newest page keeps the loaded history (#66035), and a catalog update
//! without a location refreshes every loaded location (#66813). The reads run against a small server whose
//! transcript a test changes between reads; pages follow the server's rules (newest first, a cursor names the message
//! a page continues from).

use super::reread::read_newest;
use super::*;
use crate::api::Client;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

const SID: &str = "ses_refresh";

#[derive(Default)]
struct Server {
    messages: Vec<Value>,
    requests: Vec<String>,
    /// A request (as logged) that waits for the notify before it is answered.
    hold: Option<(String, Arc<Notify>)>,
}

type Shared = Arc<Mutex<Server>>;

fn note(n: usize) -> Value {
    json!({ "id": format!("msg_{n:03}"), "type": "user", "text": format!("Message {n}"), "time": { "created": n } })
}

fn notes(first: usize, last: usize) -> Vec<Value> {
    (first..=last).map(note).collect()
}

fn ids_of(list: &[Value]) -> Vec<String> {
    list.iter().map(|m| m["id"].as_str().unwrap().to_string()).collect()
}

async fn serve(server: Shared) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let server = server.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let target = head.lines().next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string();
                let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target.clone(), String::new()));
                let path = path.trim_start_matches(&format!("/api/session/{SID}")).trim_start_matches('/').to_string();
                let request = if query.is_empty() { path.clone() } else { format!("{path}?{query}") };
                let hold = {
                    let mut s = server.lock().unwrap();
                    s.requests.push(request.clone());
                    s.hold.as_ref().filter(|(r, _)| *r == request).map(|(_, n)| n.clone())
                };
                if let Some(n) = hold {
                    n.notified().await;
                }
                let param = |k: &str| query.split('&').find_map(|p| p.strip_prefix(&format!("{k}=")).map(str::to_string));
                let body = {
                    let s = server.lock().unwrap();
                    if path == "message" {
                        let end = match param("cursor") {
                            Some(c) => s.messages.iter().position(|m| m["id"] == c.as_str()).unwrap_or(0),
                            None => s.messages.len(),
                        };
                        let limit: usize = param("limit").and_then(|l| l.parse().ok()).unwrap_or(20);
                        let page: Vec<Value> = s.messages[end.saturating_sub(limit)..end].iter().rev().cloned().collect();
                        let cursor = page.last().map(|m| json!({ "next": m["id"] })).unwrap_or(json!({}));
                        json!({ "data": page, "cursor": cursor })
                    } else {
                        let found = s.messages.iter().find(|m| format!("message/{}", m["id"].as_str().unwrap()) == path).cloned();
                        json!({ "data": found })
                    }
                }
                .to_string();
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    url
}

struct Setup {
    store: Store,
    client: Client,
    server: Shared,
}

impl Setup {
    async fn new(messages: Vec<Value>) -> Setup {
        let server: Shared = Arc::new(Mutex::new(Server { messages, ..Default::default() }));
        let url = serve(server.clone()).await;
        Setup { store: Store::new("/project"), client: Client::new(&url, None, "/project"), server }
    }

    fn ids(&self) -> Vec<String> {
        self.store.messages(SID).iter().map(|m| m.id.clone()).collect()
    }

    fn set(&self, messages: Vec<Value>) {
        let mut s = self.server.lock().unwrap();
        s.messages = messages;
        s.requests.clear();
    }

    fn requests(&self) -> Vec<String> {
        self.server.lock().unwrap().requests.clone()
    }

    /// `message.sync` as the app runs it.
    async fn sync(&mut self) {
        let history = self.store.history_snapshot(SID);
        let read = read_newest(&self.client, SID, 20, &history).await.unwrap();
        self.store.apply_read(SID, read.fetched, read.refreshed, read.next);
    }

    /// `message.loadMore`, one page or (`all`) pages of 200 to the start, published once.
    async fn load_more(&mut self, all: bool) {
        let Some(cursor) = self.store.take_older_cursor(SID) else { return };
        let (older, next) = page_from(&self.client, cursor.cursor.clone(), all).await;
        self.store.prepend_page(SID, &cursor, older, next);
    }

    fn more(&self) -> bool {
        matches!(self.store.message_cursor.get(SID), Some(Some(_)))
    }
}

async fn page_from(client: &Client, cursor: String, all: bool) -> (Vec<Message>, Option<String>) {
    let mut older = Vec::new();
    let mut next = Some(cursor);
    while let Some(c) = next.take() {
        let page = client.messages_refs(SID, if all { 200 } else { 20 }, Some(&c)).await.unwrap();
        older.extend(page.data.into_iter().filter_map(Message::from_value));
        next = page.cursor.next;
        if !all {
            break;
        }
    }
    (older, next)
}

#[tokio::test]
async fn reading_the_newest_page_again_keeps_the_loaded_history() {
    let mut revert = notes(1, 25);
    revert.extend(notes(36, 38));
    let cases: [(&str, Vec<Value>, Vec<&str>); 3] = [
        ("after fewer new messages than a page", notes(1, 35), vec!["message?limit=20&order=desc"]),
        ("after more new messages than a page", notes(1, 60), vec!["message?limit=20&order=desc", "message?limit=20&cursor=msg_041"]),
        ("without the messages a revert removed", revert, vec!["message?limit=20&order=desc"]),
    ];
    for (name, server, requests) in cases {
        let mut setup = Setup::new(notes(1, 30)).await;
        setup.sync().await;
        setup.load_more(true).await;
        assert_eq!(setup.ids(), ids_of(&notes(1, 30)), "{name}");

        setup.set(server.clone());
        setup.sync().await;
        assert_eq!(setup.ids(), ids_of(&server), "{name}");
        assert_eq!(setup.requests(), requests, "{name}");
        // The history was loaded to its start, and still is.
        assert!(!setup.more(), "{name}");
    }
}

#[tokio::test]
async fn a_newest_page_too_far_ahead_replaces_the_history_and_the_older_page_that_continued_it() {
    let mut setup = Setup::new(notes(1, 40)).await;
    setup.sync().await;
    let older = Arc::new(Notify::new());
    setup.server.lock().unwrap().hold = Some(("message?limit=20&cursor=msg_021".into(), older.clone()));
    let cursor = setup.store.take_older_cursor(SID).unwrap();
    let client = setup.client.clone();
    let from = cursor.cursor.clone();
    let paging = tokio::spawn(async move { page_from(&client, from, false).await });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while setup.requests().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "the older page was never asked for");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    setup.server.lock().unwrap().messages = notes(1, 340);
    setup.sync().await;
    older.notify_one();
    let (page, next) = paging.await.unwrap();
    setup.store.prepend_page(SID, &cursor, page, next);

    // Messages 41 to 120 were never read, so nothing before them may show.
    assert_eq!(setup.ids(), ids_of(&notes(121, 340)));
    // The read gives up after three older pages.
    assert_eq!(
        setup.requests()[2..],
        ["message?limit=20&order=desc", "message?limit=20&cursor=msg_321", "message?limit=40&cursor=msg_301", "message?limit=140&cursor=msg_261"]
    );
    setup.load_more(false).await;
    assert_eq!(setup.ids(), ids_of(&notes(101, 340)));
}

#[tokio::test]
async fn a_kept_message_that_was_still_running_is_read_again() {
    let tool = |state: Value| {
        json!({
            "id": "msg_005", "type": "assistant", "agent": "build", "model": { "providerID": "provider", "id": "model" },
            "time": { "created": 5, "completed": 5 },
            "content": [{ "type": "tool", "id": "call_shell", "name": "shell", "time": { "created": 5, "ran": 5 }, "state": state }],
        })
    };
    let with = |state: Value, last: usize| {
        let mut list = notes(1, 4);
        list.push(tool(state));
        list.extend(notes(6, last));
        list
    };
    let mut setup = Setup::new(with(json!({ "status": "running", "input": {}, "metadata": {} }), 30)).await;
    setup.sync().await;
    setup.load_more(true).await;

    setup.set(with(json!({ "status": "completed", "input": {}, "content": [{ "type": "text", "text": "done" }] }), 33));
    setup.sync().await;

    let m = setup.store.messages(SID).iter().find(|m| m.id == "msg_005").unwrap();
    assert!(matches!(&m.content[0], Content::Tool(t) if t.state.status == "completed"));
    assert_eq!(setup.requests(), ["message?limit=20&order=desc", "message/msg_005"]);
}

fn synthetic(n: usize, seq: usize) -> Event {
    Event {
        id: format!("evt_{n:03}"),
        created: n as i64,
        kind: "session.synthetic".into(),
        data: json!({ "sessionID": SID, "text": "Synthetic", "seq": seq }),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_transcript_events_built_keeps_its_start_only_when_its_creation_is_known() {
    // (created, first, more)
    let cases: [(Option<&str>, usize, bool); 3] = [(None, 16, true), (Some("event"), 11, false), (Some("here"), 11, false)];
    for (created, first, more) in cases {
        let mut setup = Setup::new(notes(if created.is_some() { 11 } else { 1 }, 35)).await;
        match created {
            Some("here") => setup.store.admit_session(SID, LocationRef { directory: "/project".into(), workspace_id: None }, None, None),
            Some(_) => {
                setup.store.apply(&Event {
                    id: "evt_created".into(),
                    kind: "session.created".into(),
                    data: json!({ "sessionID": SID, "projectID": "project", "location": { "directory": "/project" }, "slug": "refresh", "version": "2" }),
                    ..Default::default()
                });
            }
            None => {}
        }
        for (i, n) in (11..=35).enumerate() {
            setup.store.apply(&synthetic(n, i + 1));
        }
        assert_eq!(setup.ids(), ids_of(&notes(11, 35)), "{created:?}");

        setup.sync().await;
        // Only a read gives a cursor to the messages before a transcript that events built.
        assert_eq!(setup.ids(), ids_of(&notes(first, 35)), "{created:?}");
        assert_eq!(setup.more(), more, "{created:?}");
    }
}

#[tokio::test]
async fn an_input_that_waits_or_was_delivered_while_its_events_were_missed() {
    let input = json!({ "id": "msg_input", "type": "user", "text": "Queued", "time": { "created": 31 } });
    let steps: Vec<Value> = (1..=25)
        .map(|i| json!({ "id": format!("msg_step_{i:02}"), "type": "synthetic", "text": "Synthetic", "time": { "created": 31 + i } }))
        .collect();
    for delivered in [false, true] {
        let mut setup = Setup::new(notes(1, 30)).await;
        setup.sync().await;
        setup.store.apply(&Event {
            id: "evt_input".into(),
            created: 31,
            kind: "session.inbox.enqueued".into(),
            data: json!({ "sessionID": SID, "inboxID": "msg_input", "item": { "type": "user", "delivery": "queue", "payload": { "text": "Queued" } } }),
            ..Default::default()
        });
        for (i, step) in steps.iter().enumerate() {
            let id = step["id"].as_str().unwrap().replace("msg_", "evt_");
            setup.store.apply(&Event { id, created: 32 + i as i64, kind: "session.synthetic".into(), data: json!({ "sessionID": SID, "text": "Synthetic" }), ..Default::default() });
        }
        // The row sits where the input was admitted: before the steps that ran while it waited.
        let mut want = notes(11, 30);
        want.push(input.clone());
        want.extend(steps.clone());
        assert_eq!(setup.ids(), ids_of(&want));

        // Delivered, the input follows the steps on the server and is the oldest message of the newest page.
        let mut server = notes(1, 30);
        server.extend(steps.clone());
        if delivered {
            server.push(input.clone());
            server.extend(notes(57, 75));
        }
        setup.set(server.clone());
        // An inbox read that lands first stops listing a delivered input, and leaves its row where it was admitted.
        if delivered {
            setup.store.apply_pending(SID, Vec::new());
        }
        assert_eq!(setup.store.pending_has_input(SID, "msg_input"), !delivered);
        setup.sync().await;

        let want = if delivered {
            ids_of(&server[10..])
        } else {
            let mut w = notes(11, 30);
            w.extend(steps.clone());
            w.push(input.clone());
            ids_of(&w)
        };
        assert_eq!(setup.ids(), want, "delivered={delivered}");
        if !delivered {
            continue;
        }

        // The read placed the input, so the next read keeps it with the rest of the history.
        server.extend(notes(76, 85));
        setup.set(server.clone());
        setup.sync().await;
        assert_eq!(setup.ids(), ids_of(&server[10..]));
    }
}

#[test]
fn an_agent_update_without_a_location_refreshes_the_agents_of_every_loaded_location() {
    let mut s = Store::new("/project");
    for dir in ["/project", "/other"] {
        s.location_mut(dir).agents = Some(Vec::new());
    }
    // A location that never loaded its agents is left alone.
    s.location_mut("/third").commands = Some(Vec::new());
    let fx = s.apply(&Event { id: "evt_agents_registered".into(), created: 1, kind: "agent.updated".into(), data: json!({}), ..Default::default() });
    assert_eq!(fx, [Effect::Catalog("/other".into(), Catalog::Agents), Effect::Catalog("/project".into(), Catalog::Agents)]);
    // With a location, only that location reloads.
    let mut e = Event { id: "evt_skills".into(), created: 2, kind: "skill.updated".into(), data: json!({}), ..Default::default() };
    s.location_mut("/other").skills = Some(Vec::new());
    s.location_mut("/project").skills = Some(Vec::new());
    e.location = Some(LocationRef { directory: "/other".into(), workspace_id: None });
    assert_eq!(s.apply(&e), [Effect::Catalog("/other".into(), Catalog::Skills)]);
}
