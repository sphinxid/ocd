//! PTY WebSocket transports (spec 06 §9).

use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde_json::json;

use crate::app::App;
use crate::auth::TicketScope;
use crate::backend::{
    PersistentPtyAttachRequest, PersistentPtyEvent, PtyAttachRequest, PtyRole,
};
use crate::context::RequestContext;
use crate::cors::is_allowed_request_origin;
use crate::error::ApiError;
use crate::generated::{Backend, PtyGetRequest};
use crate::router::{Call, parse_js_number};

/// Replay frames carry at most this many UTF-16 code units.
pub const REPLAY_CHUNK: usize = 64 * 1024;

/// Split replay text into chunks of ≤ `REPLAY_CHUNK` UTF-16 code units (never splitting a
/// character).
pub fn replay_chunks(data: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (i, ch) in data.char_indices() {
        let n = ch.len_utf16();
        if units + n > REPLAY_CHUNK {
            out.push(&data[start..i]);
            start = i;
            units = 0;
        }
        units += n;
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

/// `0x00` + UTF-8 JSON `{"cursor":n}`.
pub fn meta_frame(cursor: i64) -> Vec<u8> {
    let mut out = vec![0u8];
    out.extend_from_slice(json!({ "cursor": cursor }).to_string().as_bytes());
    out
}

/// Framed persistent-PTY input: `[type:u8][cols:u16 BE][rows:u16 BE][payload…]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramedInput<'a> {
    Control { cols: u16, rows: u16 },
    Input { cols: u16, rows: u16, payload: &'a [u8] },
}

/// Decode a framed input message; `None` = ignore.
pub fn decode_framed(data: &[u8]) -> Option<FramedInput<'_>> {
    if data.len() < 5 {
        return None;
    }
    let cols = u16::from_be_bytes([data[1], data[2]]);
    let rows = u16::from_be_bytes([data[3], data[4]]);
    if cols == 0 || rows == 0 {
        return None;
    }
    match data[0] {
        0 => Some(FramedInput::Control { cols, rows }),
        1 => Some(FramedInput::Input { cols, rows, payload: &data[5..] }),
        _ => None,
    }
}

pub(crate) fn close(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame { code, reason: reason.into() }))
}

pub(crate) fn ticket(call: &Call) -> Option<&str> {
    call.query_raw("ticket").filter(|t| !t.is_empty())
}

/// `GET /api/pty/{ptyID}/connect`.
pub(crate) async fn connect(app: &App, call: Call, ws: Option<WebSocketUpgrade>) -> Result<Response, ApiError> {
    if !is_allowed_request_origin(&call.headers, &app.cors) {
        return Err(ApiError::Empty(StatusCode::FORBIDDEN));
    }
    let pty_id = call.path_str("ptyID", Some("^pty"))?;
    let location = call.ctx.location.clone();
    if let Some(t) = ticket(&call) {
        let scope = TicketScope::pty(&pty_id, Some(location.directory.clone()), location.workspace_id.clone());
        if !app.tickets.consume(t, &scope) {
            return Err(ApiError::Empty(StatusCode::FORBIDDEN));
        }
    }
    app.check_location(&location)?;
    if app.backend.pty_get(&call.ctx, PtyGetRequest { pty_id: pty_id.clone() }).await.is_err() {
        return Err(ApiError::Empty(StatusCode::NOT_FOUND));
    }
    let cursor = call
        .query_raw("cursor")
        .and_then(parse_js_number)
        .filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 && *n >= -1.0)
        .map(|n| n as i64);
    let Some(ws) = ws else { return Err(ApiError::defect("pty.connect requires a WebSocket upgrade")) };
    let backend = app.backend.clone();
    let ctx = call.ctx.clone();
    Ok(ws.on_upgrade(move |socket| run_pty(socket, backend, ctx, PtyAttachRequest { pty_id, cursor })))
}

async fn run_pty(socket: WebSocket, backend: Arc<dyn Backend>, ctx: RequestContext, req: PtyAttachRequest) {
    let (mut sink, mut stream) = socket.split();
    let attachment = match backend.pty_connect(&ctx, req).await {
        Ok(a) => a,
        Err(e) => {
            let reason = if e == ApiError::pty_exited() { "session exited" } else { "session not found" };
            let _ = sink.send(close(4404, reason)).await;
            return;
        }
    };
    let control = attachment.control.clone();
    let mut output = attachment.output;
    let mut shutdown = attachment.shutdown.unwrap_or_else(|| futures::FutureExt::boxed(futures::future::pending::<()>()));
    let ok = async {
        for chunk in replay_chunks(&attachment.replay) {
            sink.send(Message::Text(chunk.into())).await.ok()?;
        }
        sink.send(Message::Binary(Bytes::from(meta_frame(attachment.cursor)))).await.ok()?;
        Some(())
    }
    .await;
    if ok.is_some() {
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => { let _ = sink.send(close(1012, "location shut down")).await; break }
                out = output.next() => match out {
                    Some(text) => if sink.send(Message::Text(text.into())).await.is_err() { break },
                    None => {
                        // The location's shutdown ends its PTYs too; that close is the shutdown's.
                        let code = if futures::FutureExt::now_or_never(&mut shutdown).is_some() { 1012 } else { 1000 };
                        let reason = if code == 1012 { "location shut down" } else { "" };
                        let _ = sink.send(close(code, reason)).await;
                        break
                    }
                },
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => control.write(t.as_str()),
                    Some(Ok(Message::Binary(b))) => if let Ok(s) = std::str::from_utf8(&b) { control.write(s) },
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => break,
                },
            }
        }
    }
    control.detach();
}

/// `GET /api/experimental/persistent-pty/{ptyID}/connect`.
pub(crate) async fn persistent_connect(app: &App, call: Call, ws: Option<WebSocketUpgrade>) -> Result<Response, ApiError> {
    if !is_allowed_request_origin(&call.headers, &app.cors) {
        return Err(ApiError::Empty(StatusCode::FORBIDDEN));
    }
    let pty_id = call.path_str("ptyID", Some("^pty"))?;
    if let Some(t) = ticket(&call) {
        let scope = TicketScope::pty(&pty_id, None, None);
        if !app.tickets.consume(t, &scope) {
            return Err(ApiError::Empty(StatusCode::FORBIDDEN));
        }
    }
    let cursor = parse_js_number(call.query_raw("cursor").unwrap_or("0"))
        .filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= 9_007_199_254_740_991.0)
        .ok_or(ApiError::Empty(StatusCode::BAD_REQUEST))? as u64;
    let role = if call.query_raw("role") == Some("observer") { PtyRole::Observer } else { PtyRole::Controller };
    let framed = call.query_raw("input_protocol") == Some("1");
    let attachment_id = call.query_raw("attachment_id").map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let takeover = call.query_raw("takeover") == Some("true");
    let Some(ws) = ws else { return Err(ApiError::defect("persistentPty.connect requires a WebSocket upgrade")) };
    let backend = app.backend.clone();
    let ctx = call.ctx.clone();
    let req = PersistentPtyAttachRequest { pty_id, cursor, attachment_id, role, takeover };
    Ok(ws.on_upgrade(move |socket| run_persistent(socket, backend, ctx, req, framed)))
}

/// How long a persistent terminal's socket may go without a frame before it gets [`KEEPALIVE_FRAME`] (2.6.4,
/// #70302): a reverse proxy drops a WebSocket that carries nothing for its read timeout (nginx's is 60 s), so a
/// terminal whose program is quiet, such as a watcher, would otherwise be disconnected. Plain PTY sockets get none.
pub const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
/// Clients ignore text frames they don't know.
pub const KEEPALIVE_FRAME: &str = r#"{"type":"keepalive"}"#;

/// `runPtySocket`'s writer: sends the queued frames in order until a close frame, a failed send or the end of the
/// queue; with `keepalive`, its frame whenever nothing else was sent for its interval.
async fn write_frames<S>(mut sink: S, mut outbox: tokio::sync::mpsc::UnboundedReceiver<Message>, keepalive: Option<(Message, std::time::Duration)>)
where
    S: futures::Sink<Message> + Unpin,
{
    loop {
        let next = match &keepalive {
            Some((frame, interval)) => tokio::time::timeout(*interval, outbox.recv()).await.unwrap_or_else(|_| Some(frame.clone())),
            None => outbox.recv().await,
        };
        let Some(msg) = next else { return };
        let closing = matches!(msg, Message::Close(_));
        if sink.send(msg).await.is_err() || closing {
            return;
        }
    }
}

async fn run_persistent(
    socket: WebSocket,
    backend: Arc<dyn Backend>,
    ctx: RequestContext,
    req: PersistentPtyAttachRequest,
    framed: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let attachment_id = req.attachment_id.clone();
    let attachment = match backend.experimental_persistent_pty_connect(&ctx, req).await {
        Ok(a) => a,
        Err(_) => {
            let _ = sink.send(close(4404, "terminal unavailable")).await;
            return;
        }
    };
    let control = attachment.control.clone();
    let cols = attachment.info.size.cols as u16;
    let rows = attachment.info.size.rows as u16;
    let attached = json!({
        "type": "attached",
        "attachmentID": attachment_id,
        "inputProtocol": if framed { 1 } else { 0 },
        "info": attachment.info,
        "role": attachment.role,
        "generation": attachment.generation,
        "replay": {
            "requestedOffset": attachment.replay.requested_offset,
            "availableOffset": attachment.replay.available_offset,
            "endOffset": attachment.replay.end_offset,
            "truncated": attachment.replay.truncated,
        },
    });
    let end_offset = attachment.replay.end_offset;
    let replay = attachment.replay.data.clone();
    let mut events = attachment.events;
    // One writer drains the outbox so the replay, live output and the close frame keep their order.
    let (outbox, queued) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let _ = outbox.send(Message::Text(attached.to_string().into()));
    if !replay.is_empty() {
        let _ = outbox.send(Message::Binary(replay));
    }
    let _ = outbox.send(Message::Text(json!({ "type": "replay_complete", "endOffset": end_offset }).to_string().into()));
    let writer = write_frames(sink, queued, Some((Message::Text(KEEPALIVE_FRAME.into()), KEEPALIVE_INTERVAL)));
    tokio::pin!(writer);
    let mut writing = true;
    loop {
        tokio::select! {
            _ = &mut writer => { writing = false; break }
            ev = events.next() => {
                let msg = match ev {
                    Some(PersistentPtyEvent::Output(b)) => Message::Binary(b),
                    Some(PersistentPtyEvent::Resized { cols, rows, generation, checkpoint }) => Message::Text(
                        json!({
                            "type": "resized",
                            "cols": cols,
                            "rows": rows,
                            "generation": generation,
                            "checkpoint": base64::engine::general_purpose::STANDARD.encode(&checkpoint),
                        })
                        .to_string()
                        .into(),
                    ),
                    Some(PersistentPtyEvent::Json(v)) => Message::Text(crate::support::to_js_string(&v).unwrap_or_default().into()),
                    None => { let _ = outbox.send(close(1000, "")); break }
                };
                let _ = outbox.send(msg);
            }
            msg = stream.next() => {
                let data: Bytes = match msg {
                    Some(Ok(Message::Text(t))) => Bytes::copy_from_slice(t.as_str().as_bytes()),
                    Some(Ok(Message::Binary(b))) => b,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                };
                if !framed {
                    control.input(cols, rows, data).await;
                    continue;
                }
                match decode_framed(&data) {
                    Some(FramedInput::Control { cols, rows }) => control.control(cols, rows).await,
                    Some(FramedInput::Input { cols, rows, payload }) => {
                        control.input(cols, rows, Bytes::copy_from_slice(payload)).await
                    }
                    None => {}
                }
            }
        }
    }
    // Let the writer send what is queued (the close frame), then stop.
    drop(outbox);
    if writing {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), writer).await;
    }
    control.detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_counts_utf16_units() {
        let s = "a".repeat(REPLAY_CHUNK + 1);
        let c = replay_chunks(&s);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].len(), REPLAY_CHUNK);
        // astral chars count 2 units and are never split
        let s = "😀".repeat(REPLAY_CHUNK / 2 + 1);
        let c = replay_chunks(&s);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].chars().count(), REPLAY_CHUNK / 2);
        assert!(replay_chunks("").is_empty());
    }

    // pty-socket.test.ts (2.6.4, #70302) "writes the keepalive frame only while no other output was written for its
    // interval".
    #[tokio::test(start_paused = true)]
    async fn keepalive_only_after_a_quiet_interval() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (outbox, queued) = tokio::sync::mpsc::unbounded_channel();
        let keepalive = Message::Text("keepalive".into());
        let writer = tokio::spawn(write_frames(sink, queued, Some((keepalive.clone(), std::time::Duration::from_secs(20)))));
        let settle = || async {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        };
        let mut drain = || {
            let mut out = Vec::new();
            while let Ok(Some(m)) = written.try_next() {
                out.push(m);
            }
            out
        };
        settle().await;
        tokio::time::advance(std::time::Duration::from_secs(19)).await;
        settle().await;
        assert_eq!(drain(), vec![]);
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(drain(), vec![keepalive.clone()]);

        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        outbox.send(Message::Text("output".into())).unwrap();
        settle().await;
        tokio::time::advance(std::time::Duration::from_secs(19)).await;
        settle().await;
        assert_eq!(drain(), vec![Message::Text("output".into())]);
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(drain(), vec![keepalive]);

        // A close frame is the last one sent.
        outbox.send(close(1000, "")).unwrap();
        writer.await.unwrap();
        assert!(matches!(drain().as_slice(), [Message::Close(_)]));
    }

    #[test]
    fn meta_and_framed() {
        assert_eq!(meta_frame(42), b"\x00{\"cursor\":42}".to_vec());
        assert_eq!(decode_framed(&[0, 0, 80, 0, 24]), Some(FramedInput::Control { cols: 80, rows: 24 }));
        assert_eq!(decode_framed(&[1, 0, 80, 0, 24, b'x']), Some(FramedInput::Input { cols: 80, rows: 24, payload: b"x" }));
        assert_eq!(decode_framed(&[1, 0, 0, 0, 24, b'x']), None);
        assert_eq!(decode_framed(&[2, 0, 80, 0, 24]), None);
        assert_eq!(decode_framed(&[1, 0, 80, 0]), None);
    }
}
