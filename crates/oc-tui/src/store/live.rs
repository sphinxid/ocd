//! Live updates that arrive while a read is in flight (2.6.7, #74465; `client/src/solid/data.ts`).
//!
//! A transcript read can miss a live transition and still know more than the store about a sibling part, so the
//! store tracks which rows and parts live events changed during the read and merges them into its result. Text and
//! reasoning parts are addressed by their ordinal within their kind, tool parts by their call ID.

use crate::api::types::{Content, FormInfo, LocationRef, Message};
use std::collections::HashMap;

/// `PartChange`: how a live event changed a part while a read was in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartChange {
    Updated,
    Ended,
    Progress,
}

/// Only new rows sit outside the history window. Updates to existing rows keep their place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowChange {
    Added,
    Updated,
}

/// A text or reasoning part whose start this client saw (`live`), or one a read replaced while it streamed
/// (`reloaded`): that one waits for its ended event's full text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Live,
    Reloaded,
}

/// `MessageRead`: a session's transcript read in flight, and what live events changed meanwhile.
#[derive(Clone, Debug, Default)]
pub struct MessageRead {
    /// Only the newest read publishes: an evicted or replaced read no longer matches.
    pub token: u64,
    pub rows: HashMap<String, RowChange>,
    /// Keyed `<message>:tool:<id>` or `<message>:<kind>:<ordinal>`.
    pub parts: HashMap<String, PartChange>,
    /// A compaction settlement that arrived before its running row was loaded.
    pub fallback: Option<String>,
    /// A durable event could not be applied: the transcript is read once more after this read.
    pub missed: bool,
    /// The transcript is read again once this read settles (an invalidation, or a miss).
    pub again: bool,
}

impl MessageRead {
    /// `message.missed`: re-read once after the in-flight snapshot.
    pub fn miss(&mut self) {
        if !self.missed {
            self.missed = true;
            self.again = true;
        }
    }
}

/// A `session.moved` that raced a session read: it wins over the read's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub location: LocationRef,
    pub project_id: String,
    pub subpath: Option<String>,
}

/// `formUpdates`: form events that arrive while a session's form list is in flight, in arrival order (the form, or
/// `None` once it was answered or cancelled).
#[derive(Clone, Debug, Default)]
pub struct FormRead {
    pub token: u64,
    pub updates: Vec<(String, Option<FormInfo>)>,
}

impl FormRead {
    pub fn set(&mut self, id: &str, form: Option<FormInfo>) {
        match self.updates.iter_mut().find(|(f, _)| f == id) {
            Some(entry) => entry.1 = form,
            None => self.updates.push((id.to_string(), form)),
        }
    }
}

/// The identity of each part, as the stream addresses it: a tool call ID, or a zero-based ordinal within text or
/// reasoning.
fn keyed(row: &Message) -> Vec<(String, Content)> {
    let (mut text, mut reasoning) = (0, 0);
    row.content
        .iter()
        .map(|part| {
            let key = match part {
                Content::Tool(t) => format!("tool:{}", t.id),
                Content::Text { .. } => {
                    text += 1;
                    format!("text:{}", text - 1)
                }
                Content::Reasoning { .. } => {
                    reasoning += 1;
                    format!("reasoning:{}", reasoning - 1)
                }
            };
            (key, part.clone())
        })
        .collect()
}

fn text_len(part: &Content) -> usize {
    match part {
        Content::Text { text, .. } | Content::Reasoning { text, .. } => text.len(),
        Content::Tool(_) => 0,
    }
}

/// `mergeAssistant`: a read of an assistant that live events changed meanwhile. A settled part in the read wins; a
/// live part wins when it moved further than the read's (a longer prefix, an ended text, a later tool state).
pub fn merge_assistant(server: &Message, current: &Message, changes: &HashMap<String, PartChange>) -> Message {
    let mut content = keyed(server);
    for (key, part) in keyed(current) {
        let Some(change) = changes.get(&format!("{}:{key}", current.id)).copied() else { continue };
        let Some(at) = content.iter().position(|(k, _)| *k == key) else {
            content.push((key, part));
            continue;
        };
        let read = &content[at].1;
        match (read, &part) {
            (Content::Tool(r), Content::Tool(p)) => {
                if r.state.status == "completed" || r.state.status == "error" {
                    continue;
                }
                let longer = r.state.input.as_str().map(str::len).unwrap_or(0) > p.state.input.as_str().map(str::len).unwrap_or(0);
                if p.state.status == "streaming" && (r.state.status == "running" || longer) {
                    continue;
                }
                if p.state.status == "running" && r.state.status == "running" {
                    if change == PartChange::Progress {
                        let mut merged = r.clone();
                        merged.state.metadata = p.state.metadata.clone();
                        content[at].1 = Content::Tool(merged);
                    }
                    continue;
                }
                content[at].1 = part;
            }
            (Content::Tool(_), _) | (_, Content::Tool(_)) => {}
            (Content::Reasoning { time: Some(t), .. }, _) if t.completed.is_some() => {}
            _ if server.time.completed.is_some() => {}
            _ => {
                if change == PartChange::Ended || text_len(&part) > text_len(read) {
                    content[at].1 = part;
                }
            }
        }
    }
    let latest = if server.time.completed.is_none() { current } else { server };
    let mut merged = latest.clone();
    // A retry can be scheduled or cleared after the failed step has already settled.
    merged.retry = if current.time.completed.is_some() { current.retry.clone() } else { latest.retry.clone() };
    merged.time.first_token = server.time.first_token.or(current.time.first_token);
    merged.time.streamed = server.time.streamed.or(current.time.streamed);
    merged.content = content.into_iter().map(|(_, part)| part).collect();
    merged.touch();
    merged
}
