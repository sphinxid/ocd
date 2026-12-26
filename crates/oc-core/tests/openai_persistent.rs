//! Persistent mode's session side (`plugin/persistent.ts`, 2.6.7 #74258; 2.6.4 #70452 #70814 #70824):
//! provider-openai.test.ts's Persistent tests and session-runner-message.test.ts's persistent effort update.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use oc_ai::types::{Message as LlmMessage, Role};
use oc_core::app::App;
use oc_core::openai_persistent::{self, KEY, OFF};
use oc_core::session::{CreateInput, PromptInput};
use oc_schema::event::SessionEvent;
use oc_schema::types::{LocationRef, Metadata, ModelRef};
use serde_json::{json, Value};

fn global(root: &Path) -> oc_util::Global {
    let dir = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    oc_util::Global {
        home: dir("home"),
        data: dir("data"),
        cache: dir("cache"),
        config: dir("config"),
        state: dir("state"),
        tmp: dir("tmp"),
        bin: dir("bin"),
        log: dir("log"),
        repos: dir("repos"),
    }
}

struct Env {
    app: Arc<App>,
    project: std::path::PathBuf,
    _root: tempfile::TempDir,
}

fn env(config: Value) -> Env {
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let path = oc_util::fs::canonicalize(root.path()).unwrap();
    let project = path.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("opencode.json"), config.to_string()).unwrap();
    let app = App::new(global(&path), oc_storage::Database::memory().unwrap(), "2.6.4");
    Env { app, project, _root: root }
}

impl Env {
    async fn session(&self, model: Option<ModelRef>, agent: Option<&str>, parent: Option<&str>) -> String {
        let location = parent.is_none().then(|| LocationRef { directory: self.project.display().to_string(), workspace_id: None });
        self.app
            .sessions
            .create(CreateInput {
                location,
                parent_id: parent.map(str::to_string),
                model,
                agent: agent.map(str::to_string),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
    }

    fn keys(&self, session: &str) -> Vec<String> {
        oc_core::instruction_entry::list(&self.app.db, session, false).unwrap().into_iter().map(|(key, _, _)| key).collect()
    }

    /// Records each step's reminders as the runner does: the plugin reads its state back from them.
    fn step(&self, session: &str, first: bool, now: i64) -> Vec<(String, Metadata)> {
        let info = self.app.sessions.get(session).unwrap();
        let messages = openai_persistent::step(&self.app.db, &info, first, now).unwrap();
        for (text, metadata) in &messages {
            self.synthetic(session, text, metadata.clone());
        }
        messages
    }

    fn texts(&self, session: &str, first: bool, now: i64) -> Vec<String> {
        self.step(session, first, now).into_iter().map(|(text, _)| text).collect()
    }

    fn synthetic(&self, session: &str, text: &str, metadata: Metadata) {
        self.app
            .bus
            .commit_one(SessionEvent::Synthetic { session_id: session.into(), text: text.into(), description: None, metadata: Some(metadata) })
            .unwrap();
    }

    fn compact(&self, session: &str) {
        for event in [
            json!({"type": "session.compaction.started", "sessionID": session, "reason": "manual"}),
            json!({"type": "session.compaction.ended", "sessionID": session, "reason": "manual", "text": "summary"}),
        ] {
            self.app.bus.commit_one(serde_json::from_value::<SessionEvent>(event).unwrap()).unwrap();
        }
    }
}

fn gateway(id: &str) -> ModelRef {
    ModelRef { provider_id: "gateway".into(), id: id.into(), variant: Some("persistent".into()) }
}

fn astra(variant: &str) -> ModelRef {
    ModelRef { provider_id: "openai".into(), id: "gpt-6.3-astra".into(), variant: Some(variant.into()) }
}

const HOUR: i64 = 3_600_000;

fn budget(text: &str, deadline: &str) -> bool {
    text.starts_with("<developer_instructions># Instructions\n")
        && text.ends_with(&format!("</developer_instructions>\n\nThe task deadline is {deadline}."))
}

fn clock(at: &str) -> String {
    format!("<current_time_reminder>It is {at}.</current_time_reminder>")
}

#[tokio::test]
async fn records_persistent_deadline_and_clock_reminders_before_steps_and_sends_them_as_developer_messages() {
    let env = env(json!({}));
    let session = env.session(Some(astra("persistent")), None, None).await;
    openai_persistent::sync(&env.app.db, &session, true).unwrap();

    let started = env.step(&session, true, 0);
    let texts: Vec<&str> = started.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(budget(texts[0], "1970-01-02 00:00:00 UTC"), "{}", texts[0]);
    assert!(texts[0].contains("Use your 24-hour time budget fully"));
    assert_eq!(texts[1], clock("1970-01-01 00:00:00 UTC"));
    assert_eq!(started[0].1, json!({"openai.persistent-reminder": {"clock": 0, "budget": {"deadline": 86_400_000, "renewed": 0}}}).as_object().unwrap().clone());
    // Nothing happened since, as when a control or a move takes over the boundary: no new turn.
    assert_eq!(env.texts(&session, true, 0), Vec::<String>::new());
    // At most one clock reminder a second.
    assert_eq!(env.texts(&session, false, 0), Vec::<String>::new());
    assert_eq!(env.texts(&session, false, 1_000), vec![clock("1970-01-01 00:00:01 UTC")]);
    let renewed = 12 * HOUR + 1_000;
    assert_eq!(
        env.texts(&session, false, renewed),
        vec![
            "<developer_instructions>The task deadline is 1970-01-02 12:00:01 UTC. This replaces the previous task deadline.</developer_instructions>"
                .to_string(),
            clock("1970-01-01 12:00:01 UTC"),
        ]
    );
    // A compacted window gets the full budget and the time again, even within the second.
    env.compact(&session);
    let texts = env.texts(&session, false, renewed);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(budget(&texts[0], "1970-01-02 12:00:01 UTC"), "{}", texts[0]);
    assert_eq!(texts[1], clock("1970-01-01 12:00:01 UTC"));

    // The request hooks send a reminder as system text.
    let mut reminder = LlmMessage::user_text(started[1].0.clone());
    reminder.metadata = Some(started[1].1.clone().into_iter().collect());
    let mut messages = vec![LlmMessage::user_text("hello"), reminder];
    openai_persistent::as_developer(&mut messages);
    assert_eq!(messages.iter().map(|m| m.role).collect::<Vec<_>>(), vec![Role::User, Role::System]);
    assert_eq!(serde_json::to_value(&messages[1].content).unwrap(), json!([{"type": "text", "text": clock("1970-01-01 00:00:00 UTC")}]));
    assert!(messages[1].metadata.is_none());

    // Turned off: told once that the budget no longer applies.
    openai_persistent::sync(&env.app.db, &session, false).unwrap();
    let off = env.step(&session, false, renewed);
    assert_eq!(off.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>(), vec![OFF]);
    assert_eq!(Value::Object(off[0].1.clone()), json!({"openai.persistent-reminder": {"clock": renewed}}));
    assert_eq!(env.texts(&session, true, renewed), Vec::<String>::new());
}

#[tokio::test]
async fn reads_the_persistent_deadline_back_from_history_so_it_outlives_the_plugins_memory() {
    let env = env(json!({}));
    let session = env.session(Some(astra("persistent")), None, None).await;
    openai_persistent::sync(&env.app.db, &session, true).unwrap();
    // A reminder an earlier process wrote before a compaction, which another process finished.
    env.synthetic(
        &session,
        "<current_time_reminder>It is 1970-01-01 00:00:00 UTC.</current_time_reminder>",
        json!({"openai.persistent-reminder": {"clock": 0, "budget": {"deadline": 3_600_000, "renewed": 0}}}).as_object().unwrap().clone(),
    );
    env.compact(&session);
    // Recovery resumes mid-turn, and the compacted window no longer shows the budget.
    let texts = env.texts(&session, false, 1_000);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].ends_with("The task deadline is 1970-01-01 01:00:00 UTC."), "{}", texts[0]);
    assert_eq!(texts[1], clock("1970-01-01 00:00:01 UTC"));
}

#[tokio::test]
async fn a_subagent_and_a_session_without_the_instruction_get_no_reminders() {
    let env = env(json!({}));
    let parent = env.session(Some(astra("persistent")), None, None).await;
    let child = env.session(Some(astra("persistent")), None, Some(&parent)).await;
    openai_persistent::sync(&env.app.db, &child, true).unwrap();
    assert_eq!(env.texts(&child, true, 0), Vec::<String>::new());
    assert_eq!(env.texts(&parent, true, 0), Vec::<String>::new());
    // A reminder without a budget leaves nothing to call off.
    env.synthetic(&parent, OFF, json!({"openai.persistent-reminder": {"clock": 0}}).as_object().unwrap().clone());
    assert_eq!(env.texts(&parent, false, 0), Vec::<String>::new());
}

/// Polls until the session's instruction keys are `want` (the selection subscription runs on its own task).
async fn keys_become(env: &Env, session: &str, want: &[&str]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let keys = env.keys(session);
        if keys == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "keys {keys:?}, want {want:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_persistent_instructions_in_session_context_while_the_variant_or_the_agents_model_selects_it() {
    let env = env(json!({
        "agent": {
            "build": {"model": "openai/gpt-6.3-astra#persistent"},
            "plain": {"model": "openai/gpt-6.3-astra"}
        },
        "providers": {"gateway": {
            "name": "Gateway",
            "package": "@opencode/ai/providers/openai/responses",
            "settings": {"apiKey": "test", "baseURL": "http://127.0.0.1:9/v1"},
            "models": {
                "astra": {"variants": [{"id": "persistent", "settings": {"reasoningEffort": "disabled"}}]},
                "plain": {"variants": [{"id": "persistent", "settings": {"reasoningEffort": "high"}}]}
            }
        }}
    }));
    let services = oc_core::services::default_services(&env.app);
    let engine = oc_core::runner::Engine::new(env.app.clone(), &services);
    engine.install();
    let prompt = |session: String| {
        let app = env.app.clone();
        async move { app.sessions.prompt(&session, PromptInput { text: "start".into(), ..Default::default() }).await.unwrap() }
    };

    let session = env.session(Some(astra("persistent")), None, None).await;
    assert_eq!(env.keys(&session), Vec::<String>::new());
    // A prompt syncs before its first step reads instructions.
    prompt(session.clone()).await;
    assert_eq!(env.keys(&session), vec![KEY]);
    let value = oc_core::instruction_entry::list(&env.app.db, &session, false).unwrap().remove(0).1.unwrap();
    assert!(value.as_str().unwrap().starts_with("<persistent_mode>\nPersistent mode is active until a later update disables it."));
    env.app.sessions.switch_model(&session, astra("high")).unwrap();
    keys_become(&env, &session, &[]).await;
    // A tombstone stays, so the next step says the context no longer applies.
    let all = oc_core::instruction_entry::list(&env.app.db, &session, true).unwrap();
    assert_eq!(all, vec![(KEY.to_string(), None, true)]);
    env.app.sessions.switch_model(&session, astra("persistent")).unwrap();
    keys_become(&env, &session, &[KEY]).await;
    env.app.sessions.switch_model(&session, ModelRef { provider_id: "google".into(), id: "gemini-2.5-pro".into(), variant: None }).unwrap();
    keys_become(&env, &session, &[]).await;
    // 2.6.7 (#74258): another provider's `persistent` variant that turns effort off is Persistent mode too, one that
    // keeps an effort isn't.
    env.app.sessions.switch_model(&session, gateway("astra")).unwrap();
    keys_become(&env, &session, &[KEY]).await;
    env.app.sessions.switch_model(&session, gateway("plain")).unwrap();
    keys_become(&env, &session, &[]).await;
    env.app.sessions.switch_model(&session, gateway("astra")).unwrap();
    keys_become(&env, &session, &[KEY]).await;
    env.app.sessions.switch_model(&session, ModelRef { provider_id: "anthropic".into(), id: "claude".into(), variant: None }).unwrap();
    keys_become(&env, &session, &[]).await;

    // Without its own model, the session follows its agent's.
    let session = env.session(None, Some("build"), None).await;
    prompt(session.clone()).await;
    assert_eq!(env.keys(&session), vec![KEY]);
    env.app.sessions.switch_agent(&session, "plain").unwrap();
    keys_become(&env, &session, &[]).await;
    // The default agent when the session names none.
    let session = env.session(None, None, None).await;
    prompt(session.clone()).await;
    assert_eq!(env.keys(&session), vec![KEY]);
}

/// With `opencode.provider.openai.persistent-reminders` disabled (from 2.6.7 the plugin with the instruction sync), its
/// prompt hook never runs: not even on the first prompt after a restart, before the location's plugins activated (the
/// prompt-cache model found a fresh server removing a Persistent entry set through the API).
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_persistent_plugin_leaves_the_persistent_entry_alone_before_activation() {
    let env = env(json!({"plugins": ["-opencode.provider.openai.persistent-reminders"]}));
    let services = oc_core::services::default_services(&env.app);
    let engine = oc_core::runner::Engine::new(env.app.clone(), &services);
    engine.install();
    let session = env.session(None, None, None).await;
    oc_core::instruction_entry::put(&env.app.db, &session, KEY, &json!("Persistent mode is active.")).unwrap();
    env.app.sessions.prompt(&session, PromptInput { text: "start".into(), ..Default::default() }).await.unwrap();
    assert_eq!(env.keys(&session), vec![KEY]);
    env.app.sessions.switch_agent(&session, "plan").unwrap();
    engine.persistent_sync(&session).await;
    assert_eq!(env.keys(&session), vec![KEY]);
}

/// With `opencode.provider.openai` disabled the sync still runs (2.6.7: it moved to the Persistent plugin).
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_openai_plugin_no_longer_stops_the_sync() {
    let env = env(json!({"plugins": ["-opencode.provider.openai"]}));
    let services = oc_core::services::default_services(&env.app);
    let engine = oc_core::runner::Engine::new(env.app.clone(), &services);
    engine.install();
    let session = env.session(Some(astra("persistent")), None, None).await;
    env.app.sessions.prompt(&session, PromptInput { text: "start".into(), ..Default::default() }).await.unwrap();
    assert_eq!(env.keys(&session), vec![KEY]);
}

/// session-runner-message.test.ts "maps %s persistent variant switches to disabled effort updates" (openai and,
/// from 2.6.7, opencode).
#[test]
fn maps_openai_persistent_variant_switches_to_disabled_effort_updates() {
    let switched: oc_schema::Message = serde_json::from_value(json!({
        "type": "model-switched",
        "id": "msg_model_switched_persistent",
        "model": astra("persistent"),
        "previous": astra("high"),
        "time": {"created": 0},
    }))
    .unwrap();
    let messages = oc_core::lower::to_llm_message(&switched, &astra("persistent"), "openai");
    assert_eq!(serde_json::to_value(&messages).unwrap(), serde_json::to_value(vec![LlmMessage::effort(Some("disabled".into()), Some("high".into()))]).unwrap());
    // Another provider's `persistent` turns effort off too (2.6.7, #74258).
    let other = ModelRef { provider_id: "opencode".into(), ..astra("persistent") };
    let switched: oc_schema::Message = serde_json::from_value(json!({
        "type": "model-switched", "id": "msg_other", "model": other.clone(), "previous": ModelRef { variant: Some("high".into()), ..other.clone() },
        "time": {"created": 0},
    }))
    .unwrap();
    let messages = oc_core::lower::to_llm_message(&switched, &other, "openai");
    assert_eq!(serde_json::to_value(&messages).unwrap(), serde_json::to_value(vec![LlmMessage::effort(Some("disabled".into()), Some("high".into()))]).unwrap());
}
