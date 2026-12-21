//! Disconnect causes on one client connection, ported from upstream's `core/test/mcp/client.test.ts` (2.6.4, #72293).
//! The server is an in-memory fake behind an attached socket transport: it answers the handshake, lists `echo` and
//! `click`, answers `echo` with its text and holds every `click` until the test answers it.

use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use oc_mcp::transport::socket::{Socket, SocketTransport};
use oc_mcp::transport::{Transport, TransportEvent};
use oc_mcp::{CallToolContent, ClientInfo, Connection, McpError};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Default)]
struct Fake {
    /// The ids of the `click` calls the fake holds.
    clicks: Mutex<Vec<Value>>,
    /// The request ids of `notifications/cancelled`.
    cancelled: Mutex<Vec<Value>>,
    transport: OnceLock<Weak<SocketTransport>>,
}

struct FakeSocket(Arc<Fake>);

impl Socket for FakeSocket {
    fn send(&self, text: String) {
        let fake = self.0.clone();
        tokio::spawn(async move { fake.receive(serde_json::from_str(&text).unwrap()) });
    }

    fn close(&self, _code: u16) {}
}

impl Fake {
    fn deliver(&self, message: Value) {
        if let Some(transport) = self.transport.get().and_then(Weak::upgrade) {
            transport.deliver(&message.to_string());
        }
    }

    /// The server goes away.
    fn close(&self) {
        if let Some(transport) = self.transport.get().and_then(Weak::upgrade) {
            transport.ended();
        }
    }

    fn receive(&self, message: Value) {
        let method = message["method"].as_str().unwrap_or("");
        let id = message.get("id").cloned();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        let response = match method {
            "initialize" => reply(json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1.0.0"},
            })),
            "tools/list" => reply(json!({"tools": [
                {"name": "echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                {"name": "click", "inputSchema": {"type": "object"}},
            ]})),
            "tools/call" if message["params"]["name"] == "click" => {
                self.clicks.lock().push(id.unwrap_or(Value::Null));
                return;
            }
            "tools/call" => reply(json!({"content": [{"type": "text", "text": message["params"]["arguments"]["text"]}]})),
            "notifications/cancelled" => {
                self.cancelled.lock().push(message["params"]["requestId"].clone());
                return;
            }
            _ if id.is_some() => reply(json!({})),
            _ => return,
        };
        self.deliver(response);
    }
}

struct Connected {
    fake: Arc<Fake>,
    connection: Arc<Connection>,
    /// The transport's event sink, to report a transport error the way the SDK's `onerror` does.
    events: mpsc::UnboundedSender<TransportEvent>,
    closed: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

async fn connect() -> Connected {
    let fake = Arc::new(Fake::default());
    let (tx, rx) = mpsc::unbounded_channel();
    let transport = SocketTransport::new(Arc::new(FakeSocket(fake.clone())), tx.clone());
    let _ = fake.transport.set(Arc::downgrade(&transport));
    let transport: Arc<dyn Transport> = transport;
    let dir = tempfile::tempdir().unwrap();
    let connection = Connection::attach("fixture", transport, rx, dir.path(), None, &ClientInfo::default()).await.unwrap();
    let connection = Arc::new(connection);
    let closed: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = closed.clone();
    let weak = Arc::downgrade(&connection);
    connection.on_close(move |reason| {
        seen.lock().push(reason);
        // Like the connection scope upstream closes from `onClose`.
        if let Some(connection) = weak.upgrade() {
            tokio::spawn(async move { connection.close().await });
        }
    });
    Connected { fake, connection, events: tx, closed, _dir: dir }
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..3000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn text(content: &[CallToolContent]) -> Vec<String> {
    content
        .iter()
        .map(|c| match c {
            CallToolContent::Text { text } => text.clone(),
            _ => String::new(),
        })
        .collect()
}

fn click(connection: &Arc<Connection>) -> tokio::task::JoinHandle<Result<oc_mcp::CallToolResult, McpError>> {
    let connection = connection.clone();
    tokio::spawn(async move { connection.call_tool("click", None, None).await })
}

#[tokio::test]
async fn a_late_tool_response_after_cancellation_does_not_explain_a_later_disconnect() {
    let Connected { fake, connection, closed, .. } = connect().await;
    let first = click(&connection);
    until("the click", || fake.clicks.lock().len() == 1).await;
    let id = fake.clicks.lock()[0].clone();
    first.abort();
    until("the cancellation", || !fake.cancelled.lock().is_empty()).await;
    assert_eq!(fake.cancelled.lock()[0], id);
    fake.deliver(json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true, "content": [{"type": "text", "text": "tab is gone"}]}}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(closed.lock().is_empty());
    let echoed = connection.call_tool("echo", Some(json!({"text": "ok"})), None).await.unwrap();
    assert_eq!(text(&echoed.content), ["ok"]);

    let pending = click(&connection);
    until("the second click", || fake.clicks.lock().len() == 2).await;
    fake.close();
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "Connection closed");
    assert_eq!(*closed.lock(), ["Connection closed"]);
}

#[tokio::test]
async fn an_in_flight_call_keeps_the_transport_error_when_on_close_closes_the_connection() {
    let Connected { fake, connection, events, closed, .. } = connect().await;
    let pending = click(&connection);
    until("the click", || fake.clicks.lock().len() == 1).await;
    let error = "MCP server process exited with code 1: boom";
    events.send(TransportEvent::Error(McpError::other(error))).unwrap();
    fake.deliver(json!({"jsonrpc": "2.0", "id": "late", "result": {}}));
    fake.close();
    let failure = pending.await.unwrap().unwrap_err();
    assert_eq!(*closed.lock(), [format!("Connection closed: {error}")]);
    assert_eq!(failure.to_string(), format!("Connection closed: {error}"));
}

#[tokio::test]
async fn intentional_shutdown_clears_earlier_transport_errors() {
    let Connected { connection, events, closed, .. } = connect().await;
    events.send(TransportEvent::Error(McpError::other("temporary failure"))).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    connection.close().await;
    until("the close", || !closed.lock().is_empty()).await;
    assert_eq!(*closed.lock(), ["Connection closed"]);
}
