use oc_core::instructions::{environment_source, Read, Source};
use oc_core::{bus::Bus, instruction_state, session::{CreateInput, Sessions}};
use oc_schema::types::LocationRef;
use oc_schema::Message;
use serde_json::Value;

fn date(v: &str) -> Source {
    Source::new(
        "core/date",
        Read::Value(Value::String(v.into())),
        |v| Some(format!("Today's date: {}", v.as_str()?)),
        |_, v| Some(format!("Today's date is now: {}", v.as_str()?)),
        None,
    )
}

#[tokio::test]
async fn initial_then_update() {
    let db = oc_storage::Database::memory().unwrap();
    let bus = Bus::new(db.clone());
    let sessions = Sessions::new(bus.clone(), "test");
    let dir = std::env::temp_dir().join(format!("oc-instr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let s = sessions
        .create(CreateInput {
            location: Some(LocationRef { directory: dir.display().to_string(), workspace_id: None }),
            ..Default::default()
        })
        .await
        .unwrap();
    let env = || environment_source("/w", "/w", false, "/tmp/opencode");
    instruction_state::prepare(&bus, &[date("Mon Oct 12 2026"), env()], &s.id).unwrap();
    let base = instruction_state::initial(&bus, &s.id, &[date("x"), env()]).unwrap();
    assert!(base.starts_with("Today's date: Mon Oct 12 2026\n\nHere is some useful information"));
    // unchanged → no event
    instruction_state::prepare(&bus, &[date("Mon Oct 12 2026"), env()], &s.id).unwrap();
    instruction_state::prepare(&bus, &[date("Tue Oct 13 2026"), env()], &s.id).unwrap();
    let msgs = db.session_messages(&s.id).unwrap();
    let systems: Vec<_> = msgs
        .iter()
        .filter_map(|(_, m)| match m {
            Message::System { text, description, .. } => Some((text.clone(), description.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(systems, vec![("Today's date is now: Tue Oct 13 2026".to_string(), Some("Instructions updated: core/date".to_string()))]);
    // the epoch baseline is unchanged within the epoch
    let base2 = instruction_state::initial(&bus, &s.id, &[date("x"), env()]).unwrap();
    assert_eq!(base, base2);
    std::fs::remove_dir_all(&dir).ok();
}

/// instruction-state.test.ts (2.5.1, #69000) "rebuilds the state at any message after the epoch start from the
/// notices' deltas".
#[tokio::test]
async fn rebuilds_the_state_at_any_message_from_the_notices_deltas() {
    let db = oc_storage::Database::memory().unwrap();
    let bus = Bus::new(db.clone());
    let sessions = Sessions::new(bus.clone(), "test");
    let dir = std::env::temp_dir().join(format!("oc-instr-at-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let s = sessions
        .create(CreateInput {
            location: Some(LocationRef { directory: dir.display().to_string(), workspace_id: None }),
            ..Default::default()
        })
        .await
        .unwrap();
    instruction_state::prepare(&bus, &[date("one")], &s.id).unwrap();
    let start = instruction_state::epoch_start(&db, &s.id).unwrap().unwrap();
    instruction_state::prepare(&bus, &[date("two")], &s.id).unwrap();
    instruction_state::prepare(&bus, &[date("three")], &s.id).unwrap();
    let notices: Vec<i64> =
        db.session_messages(&s.id).unwrap().iter().filter(|(_, m)| matches!(m, Message::System { .. })).map(|(seq, _)| *seq).collect();
    let [second, third] = notices[..] else { panic!("{notices:?}") };
    let hashed = |v: &str| {
        serde_json::json!({ "core/date": oc_core::instructions::hash(&Value::String(v.into())) }).as_object().cloned().unwrap()
    };

    let at = instruction_state::at(&db, &s.id, start).unwrap().unwrap();
    assert_eq!((at.epoch_start, at.through_seq, &at.initial, &at.current), (start, start, &hashed("one"), &hashed("one")));
    let at = instruction_state::at(&db, &s.id, third - 1).unwrap().unwrap();
    assert_eq!((at.epoch_start, at.through_seq, &at.initial, &at.current), (start, second, &hashed("one"), &hashed("two")));
    let at = instruction_state::at(&db, &s.id, third).unwrap().unwrap();
    assert_eq!((at.through_seq, &at.current), (third, &hashed("three")));
    assert_eq!(instruction_state::at(&db, &s.id, start - 1).unwrap(), None);
    // The notices record what they changed.
    let deltas: Vec<Value> = db
        .session_messages(&s.id)
        .unwrap()
        .iter()
        .filter_map(|(_, m)| match m {
            Message::System { metadata, .. } => metadata.as_ref().and_then(|m| m.get("instructionDelta")).cloned(),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, [Value::Object(hashed("two")), Value::Object(hashed("three"))]);
    std::fs::remove_dir_all(&dir).ok();
}
