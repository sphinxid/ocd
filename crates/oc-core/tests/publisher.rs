//! The stream publisher against provider data it must tolerate or reject (2.4.5, #68075), and the live text it keeps
//! for message reads mid-stream (#68097).

use std::sync::Arc;

use oc_ai::LLMEvent;
use oc_core::publisher::{Input, Publisher};
use oc_core::{bus::Bus, session::{CreateInput, Sessions}};
use oc_schema::message::AssistantContent;
use oc_schema::types::{LocationRef, ModelRef};
use oc_schema::Message;

async fn setup() -> (Bus, String, Arc<Publisher>, tempfile::TempDir) {
    let db = oc_storage::Database::memory().unwrap();
    let bus = Bus::new(db);
    let dir = tempfile::tempdir().unwrap();
    let session = Sessions::new(bus.clone(), "test")
        .create(CreateInput {
            location: Some(LocationRef { directory: dir.path().display().to_string(), workspace_id: None }),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    let publisher = Publisher::new(
        bus.clone(),
        Input {
            session_id: session.clone(),
            agent: "build".into(),
            model: ModelRef { id: "m".into(), provider_id: "p".into(), variant: None },
            credential_id: None,
            provider_metadata_key: "p".into(),
            started: 1,
            assistant_message_id: oc_schema::id::message(),
            pending_snapshot: None,
        },
    );
    (bus, session, publisher, dir)
}

fn start(id: &str, name: &str) -> LLMEvent {
    LLMEvent::ToolInputStart { id: id.into(), name: name.into(), namespace: None, provider_executed: None, provider_metadata: None }
}

fn delta(id: &str, name: &str, text: &str) -> LLMEvent {
    LLMEvent::ToolInputDelta { id: id.into(), name: name.into(), namespace: None, text: text.into(), input: None }
}

/// "ignores a repeated tool input start before input arrives": a relay may repeat a block start; the deltas that
/// follow continue the open call.
#[tokio::test]
async fn a_repeated_tool_input_start_before_input_is_ignored() {
    let (bus, session, publisher, _dir) = setup().await;
    publisher.publish(&start("call_1", "read")).await.unwrap();
    publisher.publish(&start("call_1", "read")).await.unwrap();
    publisher.publish(&delta("call_1", "read", "{\"path\":\"a\"}")).await.unwrap();
    let tools = bus
        .db()
        .session_messages(&session)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::Assistant(a) => Some(a.content.iter().filter(|c| matches!(c, AssistantContent::Tool { .. })).count()),
            _ => None,
        })
        .sum::<usize>();
    assert_eq!(tools, 1);
}

/// A start once input began, or one that renames the open call, is an invariant violation (a defect).
#[tokio::test]
async fn a_tool_input_start_after_input_or_with_another_name_is_rejected() {
    let (_bus, _session, publisher, _dir) = setup().await;
    publisher.publish(&start("call_1", "read")).await.unwrap();
    publisher.publish(&delta("call_1", "read", "{")).await.unwrap();
    let error = publisher.publish(&start("call_1", "read")).await.unwrap_err();
    assert_eq!(error.to_string(), "Duplicate tool input start: call_1");

    let (_bus, _session, publisher, _dir) = setup().await;
    publisher.publish(&start("call_2", "read")).await.unwrap();
    let error = publisher.publish(&start("call_2", "write")).await.unwrap_err();
    assert_eq!(error.to_string(), "Tool input name changed for call_2: read -> write");
}

/// `LiveText`: the open text part's streamed text is readable until the part ends.
#[tokio::test]
async fn published_text_is_live_until_its_part_ends() {
    let (_bus, _session, publisher, _dir) = setup().await;
    let id = publisher.assistant_message_id.clone();
    let read = || {
        let mut message = serde_json::json!({"id": id, "type": "assistant", "content": [{"type": "text", "text": ""}]});
        oc_core::live_text::overlay(&mut message);
        message["content"][0]["text"].as_str().unwrap().to_string()
    };
    publisher.publish(&LLMEvent::TextStart { id: "t".into(), provider_metadata: None }).await.unwrap();
    publisher.publish(&LLMEvent::TextDelta { id: "t".into(), text: "Hel".into(), provider_metadata: None }).await.unwrap();
    publisher.publish(&LLMEvent::TextDelta { id: "t".into(), text: "lo".into(), provider_metadata: None }).await.unwrap();
    // Deltas are published in batches; what clients were sent so far is what reads see.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while read() != "Hello" {
        assert!(std::time::Instant::now() < deadline, "the deltas were not published: {:?}", read());
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    publisher.publish(&LLMEvent::TextEnd { id: "t".into(), text: None, provider_metadata: None }).await.unwrap();
    assert_eq!(read(), "");
}
