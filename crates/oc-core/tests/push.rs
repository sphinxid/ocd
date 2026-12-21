//! Push notifications (2.4.3): `push-list.test.ts`, `push-sender.test.ts` and `push-watcher.test.ts`. Every post
//! goes to the [`Mock`] relay in this file; nothing reaches a real relay.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oc_core::app::App;
use oc_core::bus::Bus;
use oc_core::push::crypto::{self, PhoneKey};
use oc_core::push::list::{Bell, DevicePatch, DeviceSettings, Level, ListError, Platform, PushList, Register, Settings};
use oc_core::push::sender::{self, Notification, Relay};
use oc_core::push::Push;
use oc_schema::event::SessionEvent;
use oc_schema::types::{LocationRef, ModelRef};
use oc_tools::host::JobRecovery;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

const ID: &str = "12345678-1234-1234-1234-123456789abc";
const SESSION: &str = "ses_push_bells";

fn callback() -> String {
    "https://relay.example.com/v2/notify/sealed-ref".to_string()
}

/// A clock the tests move by hand (`TestClock`), from 0.
#[derive(Clone, Default)]
struct TestClock(Arc<AtomicU64>);

impl TestClock {
    fn clock(&self) -> oc_core::push::list::Clock {
        let now = self.0.clone();
        Arc::new(move || now.load(Ordering::SeqCst))
    }

    fn adjust(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

fn input(public_key: &str) -> Register {
    Register {
        callback_url: callback(),
        expires_at: 10_000,
        public_key: public_key.to_string(),
        platform: Platform::Android,
        name: "Pixel".into(),
        settings: None,
    }
}

fn phone_key() -> String {
    PhoneKey::generate().public
}

fn bell(level: Level, until: Option<u64>) -> Bell {
    Bell { level, until }
}

fn list() -> (PushList, oc_storage::Database, Bus, TestClock) {
    let db = oc_storage::Database::memory().unwrap();
    let bus = Bus::new(db.clone());
    let clock = TestClock::default();
    (PushList::new(db.clone(), bus.clone(), clock.clock()), db, bus, clock)
}

fn register(list: &PushList, id: &str, input: &Register) -> Result<String, ListError> {
    list.register(id, input).unwrap()
}

// ---- PushList ----------------------------------------------------------------------------------

#[test]
fn registers_a_phone_and_lists_it_without_its_url_or_keys() {
    let (list, ..) = list();
    let registered = register(&list, ID, &input(&phone_key())).unwrap();
    assert_eq!(base64_len(&registered), 65);
    let info = serde_json::to_value(list.info().unwrap()).unwrap();
    assert_eq!(
        info,
        json!({
            "settings": {"paused": false},
            "devices": [{
                "id": ID, "name": "Pixel", "platform": "android", "expiresAt": 10_000,
                "settings": {"default": "all"}, "paused": false, "sessions": {},
                "time": {"created": 0, "updated": 0},
            }],
            "sessions": {},
        })
    );
}

fn base64_len(text: &str) -> usize {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(text).unwrap().len()
}

#[test]
fn keeps_the_server_key_for_the_same_phone_key_and_makes_a_new_one_for_a_new_phone_key() {
    let (list, _, _, clock) = list();
    let key = phone_key();
    let first = register(&list, ID, &input(&key)).unwrap();
    clock.adjust(1_000);
    let renewed = register(
        &list,
        ID,
        &Register { name: "Pixel 9".into(), expires_at: 20_000, settings: Some(DeviceSettings { default: Level::Attention }), ..input(&key) },
    )
    .unwrap();
    assert_eq!(renewed, first);
    let device = list.info().unwrap().devices.remove(0);
    assert_eq!(device.name, "Pixel 9");
    assert_eq!(device.expires_at, 20_000);
    assert_eq!(device.settings, DeviceSettings { default: Level::Attention });
    assert_eq!((device.time.created, device.time.updated), (0, 1_000));

    let replaced = register(&list, ID, &input(&phone_key())).unwrap();
    assert_ne!(replaced, first);
}

#[test]
fn accepts_an_https_callback_url_on_any_relay() {
    let (list, ..) = list();
    for url in ["https://relay.example.com/v2/notify/x", "https://other.example.com:443?device=x"] {
        register(&list, ID, &Register { callback_url: url.into(), ..input(&phone_key()) }).unwrap();
    }
}

#[test]
fn rejects_callback_urls_that_are_not_https_and_bad_phone_keys() {
    let (list, ..) = list();
    let key = phone_key();
    let urls = ["http://relay.example.com/v2/notify/x", "https://user:pass@relay.example.com/v2/notify/x", "relay.example.com/v2/notify/x"];
    for url in urls {
        let refused = register(&list, ID, &Register { callback_url: url.into(), ..input(&key) });
        assert_eq!(refused, Err(ListError::Invalid("callbackURL must be an https URL with no username or password".into())), "{url}");
    }
    use base64::Engine as _;
    let bad = base64::engine::general_purpose::STANDARD.encode([4u8; 65]);
    assert_eq!(
        register(&list, ID, &input(&bad)),
        Err(ListError::Invalid("publicKey must be a base64 uncompressed P-256 public key".into()))
    );
    assert_eq!(register(&list, ID, &Register { expires_at: 0, ..input(&key) }), Err(ListError::Invalid("expiresAt must be in the future".into())));
    assert_eq!(list.info().unwrap().devices, vec![]);
}

#[test]
fn drops_phones_whose_callback_url_has_expired_and_removes_phones_on_request() {
    let (list, db, _, clock) = list();
    register(&list, ID, &input(&phone_key())).unwrap();
    clock.adjust(10_000);
    assert_eq!(list.info().unwrap().devices, vec![]);
    assert_eq!(db.kv_get(&format!("push:device:{ID}")).unwrap(), None);

    register(&list, ID, &Register { expires_at: 50_000, ..input(&phone_key()) }).unwrap();
    list.remove(ID).unwrap();
    list.remove(ID).unwrap();
    assert_eq!(list.info().unwrap().devices, vec![]);
}

#[test]
fn removes_a_gone_phone_only_while_it_still_has_the_url_that_was_gone() {
    let (list, ..) = list();
    register(&list, ID, &input(&phone_key())).unwrap();
    let renewed = format!("{}-renewed", callback());
    register(&list, ID, &Register { callback_url: renewed.clone(), ..input(&phone_key()) }).unwrap();
    list.remove_gone(ID, &callback()).unwrap();
    assert_eq!(list.info().unwrap().devices.len(), 1);
    list.remove_gone(ID, &renewed).unwrap();
    assert_eq!(list.info().unwrap().devices, vec![]);
}

#[test]
fn starts_afresh_when_a_phone_registers_over_its_own_expired_entry() {
    let (list, _, _, clock) = list();
    let key = phone_key();
    let first = register(&list, ID, &input(&key)).unwrap();
    list.update(ID, &DevicePatch { paused: Some(true), settings: None }).unwrap().unwrap();
    clock.adjust(10_000);
    let again = register(&list, ID, &Register { expires_at: 50_000, ..input(&key) }).unwrap();
    assert_ne!(again, first);
    assert!(!list.info().unwrap().devices[0].paused);
}

#[test]
fn keeps_a_phones_pause_level_and_bells_when_it_registers_again() {
    let (list, _, _, clock) = list();
    register(&list, ID, &input(&phone_key())).unwrap();
    assert!(list.update(ID, &DevicePatch { paused: Some(true), settings: None }).unwrap().unwrap().paused);
    let updated = list.update(ID, &DevicePatch { paused: None, settings: Some(DeviceSettings { default: Level::Attention }) }).unwrap().unwrap();
    assert!(updated.paused);
    assert_eq!(updated.settings, DeviceSettings { default: Level::Attention });
    assert_eq!(list.set_device_bell(ID, SESSION, &bell(Level::None, Some(5_000))).unwrap(), Ok(bell(Level::None, Some(5_000))));
    register(&list, ID, &input(&phone_key())).unwrap();

    let device = list.info().unwrap().devices.remove(0);
    assert!(device.paused);
    assert_eq!(device.settings, DeviceSettings { default: Level::Attention });
    assert_eq!(serde_json::to_value(&device.sessions).unwrap(), json!({ SESSION: {"level": "none", "until": 5_000} }));

    clock.adjust(5_000);
    assert!(list.info().unwrap().devices[0].sessions.is_empty());

    register(&list, ID, &Register { settings: Some(DeviceSettings { default: Level::None }), ..input(&phone_key()) }).unwrap();
    assert_eq!(list.info().unwrap().devices[0].settings, DeviceSettings { default: Level::None });
}

#[test]
fn answers_not_found_for_an_unknown_phone_and_rejects_a_past_until() {
    let (list, _, _, clock) = list();
    let not_found = Err(ListError::NotFound(ID.into()));
    assert_eq!(list.update(ID, &DevicePatch { paused: Some(true), settings: None }).unwrap().map(|_| ()), not_found);
    assert_eq!(list.set_device_bell(ID, SESSION, &bell(Level::All, None)).unwrap().map(|_| ()), not_found);
    assert_eq!(list.remove_device_bell(ID, SESSION).unwrap(), not_found);
    assert_eq!(ListError::NotFound(ID.into()).to_string(), format!("No phone registered with ID {ID}."));

    clock.adjust(1_000);
    let past = ListError::Invalid("until must be in the future".into());
    assert_eq!(list.set_session_bell(SESSION, &bell(Level::None, Some(1_000))).unwrap(), Err(past.clone()));
    assert_eq!(list.set_settings(&Settings { paused: true, until: Some(500) }).unwrap(), Err(past));
}

#[test]
fn pauses_everything_until_a_time() {
    let (list, _, _, clock) = list();
    let settings = |paused, until| Settings { paused, until };
    assert_eq!(list.info().unwrap().settings, settings(false, None));
    assert_eq!(list.set_settings(&settings(true, Some(2_000))).unwrap(), Ok(settings(true, Some(2_000))));
    assert_eq!(list.info().unwrap().settings, settings(true, Some(2_000)));
    clock.adjust(2_000);
    assert_eq!(list.info().unwrap().settings, settings(false, None));
    assert_eq!(list.set_settings(&settings(false, Some(9_000))).unwrap(), Ok(settings(false, None)));
    assert_eq!(list.set_settings(&settings(false, Some(1_000))).unwrap(), Ok(settings(false, None)));
}

#[test]
fn leaves_expired_bells_out_of_an_updated_phone() {
    let (list, _, _, clock) = list();
    register(&list, ID, &input(&phone_key())).unwrap();
    list.set_device_bell(ID, SESSION, &bell(Level::None, Some(5_000))).unwrap().unwrap();
    clock.adjust(5_000);
    assert!(list.update(ID, &DevicePatch { paused: Some(true), settings: None }).unwrap().unwrap().sessions.is_empty());
}

#[test]
fn drops_a_deleted_sessions_bells_and_tells_clients_about_every_change() {
    let (list, _, bus, _) = list();
    let mut rx = bus.subscribe();
    let mut updates = || {
        let mut n = 0;
        while let Ok(event) = rx.try_recv() {
            assert_eq!(event.kind, "experimental.push.updated");
            assert_eq!(event.data, json!({}));
            assert_eq!(event.location, None);
            n += 1;
        }
        n
    };
    register(&list, ID, &input(&phone_key())).unwrap();
    list.set_device_bell(ID, SESSION, &bell(Level::Attention, None)).unwrap().unwrap();
    list.set_session_bell(SESSION, &bell(Level::None, None)).unwrap().unwrap();
    assert_eq!(serde_json::to_value(list.info().unwrap().sessions).unwrap(), json!({ SESSION: {"level": "none"} }));
    assert_eq!(updates(), 3);

    list.forget_session(SESSION).unwrap();
    assert_eq!(updates(), 1);
    let info = list.info().unwrap();
    assert!(info.sessions.is_empty());
    assert!(info.devices[0].sessions.is_empty());
    // Nothing to forget a second time.
    list.forget_session(SESSION).unwrap();

    list.remove_session_bell(SESSION).unwrap();
    list.remove_device_bell(ID, SESSION).unwrap().unwrap();
    list.remove(ID).unwrap();
    assert_eq!(updates(), 1);
}

#[test]
fn stores_phones_the_way_2_4_3_reads_them() {
    let (list, db, ..) = list();
    let key = phone_key();
    let server = register(&list, ID, &input(&key)).unwrap();
    let stored = db.kv_get(&format!("push:device:{ID}")).unwrap().unwrap();
    let keys: Vec<&str> = stored.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["id", "name", "platform", "callbackURL", "expiresAt", "phoneKey", "serverKey", "secret", "settings", "sessions", "paused", "createdAt", "updatedAt"]
    );
    assert_eq!(stored["phoneKey"], json!(key));
    assert_eq!(stored["serverKey"], json!(server));
    assert_eq!(base64_len(stored["secret"].as_str().unwrap()), 32);

    // A row that does not decode is dropped, and one with an id that is not a canonical UUID too.
    db.kv_set("push:device:00000000-0000-4000-8000-000000000009", &json!({"id": "x"})).unwrap();
    let mut upper = stored.clone();
    upper["id"] = json!(ID.to_uppercase());
    db.kv_set(&format!("push:device:{}", ID.to_uppercase()), &upper).unwrap();
    assert_eq!(list.info().unwrap().devices.len(), 1);
    assert_eq!(db.kv_scan("push:device:", None, None).unwrap().0.len(), 1);
}

// ---- PushSender --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Call {
    path: String,
    sealed: String,
    silent: Option<bool>,
}

/// The relay: answers by the last segment of the callback URL, and records every post. Never touches the network.
#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<Call>>,
}

#[async_trait::async_trait]
impl Relay for Mock {
    async fn post(&self, url: &str, body: &Value) -> Option<u16> {
        let path = url::Url::parse(url).unwrap().path().to_string();
        let call = Call {
            path: path.clone(),
            sealed: body["box"].as_str().unwrap().to_string(),
            silent: body.get("silent").and_then(Value::as_bool),
        };
        self.calls.lock().push(call);
        let last = path.rsplit('/').next().unwrap_or_default();
        Some(match last {
            "gone" => 410,
            "missing" => 404,
            "busy" => 429,
            "broken" => 503,
            "silent" => return None,
            _ => 202,
        })
    }
}

impl Mock {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn to(&self, last: &str) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.path.ends_with(&format!("/{last}"))).collect()
    }

    async fn until(&self, what: impl Fn(&[Call]) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !what(&self.calls.lock()) {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for the relay: {:?}", self.calls());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A registered phone, with the secret it works out from the server's key.
struct Phone {
    id: String,
    secret: String,
}

impl Phone {
    fn open(&self, sealed: &str) -> Value {
        serde_json::from_str(&crypto::open(&self.secret, &self.id, sealed).expect("the box opens")).unwrap()
    }
}

fn phone(push: &Push, id: &str, path: &str, settings: Option<DeviceSettings>) -> Phone {
    let key = PhoneKey::generate();
    let input = Register {
        callback_url: format!("https://relay.example.com/v2/notify/{path}"),
        expires_at: oc_schema::id::now_ms() + 86_400_000,
        public_key: key.public.clone(),
        platform: Platform::Android,
        name: path.into(),
        settings,
    };
    let server = push.list.register(id, &input).unwrap().unwrap();
    Phone { id: id.into(), secret: key.secret(&server, id).unwrap() }
}

fn service() -> (Arc<Push>, Arc<Mock>, oc_storage::Database) {
    let db = oc_storage::Database::memory().unwrap();
    let mock = Arc::new(Mock::default());
    let push = Push::new(db.clone(), Bus::new(db.clone()), mock.clone(), oc_core::push::list::system_clock());
    (push, mock, db)
}

const SENDER_SESSION: &str = "ses_push_sender";

fn finished() -> Notification {
    Notification {
        id: SENDER_SESSION.into(),
        kind: "turn",
        session_id: SENDER_SESSION.into(),
        directory: "/home/me/shop".into(),
        time: 1_000,
        title: "Fix the login bug".into(),
        body: "Finished".into(),
        data: object(json!({"outcome": "succeeded"})),
        attention: false,
    }
}

fn question() -> Notification {
    Notification {
        id: "frm_1".into(),
        kind: "form",
        session_id: SENDER_SESSION.into(),
        directory: "/home/me/shop".into(),
        time: 1_000,
        title: "Fix the login bug".into(),
        body: "Which database?".into(),
        data: object(json!({"formID": "frm_1"})),
        attention: true,
    }
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

mod ids {
    pub const OK: &str = "00000000-0000-4000-8000-000000000001";
    pub const GONE: &str = "00000000-0000-4000-8000-000000000002";
    pub const BROKEN: &str = "00000000-0000-4000-8000-000000000003";
    pub const QUIET: &str = "00000000-0000-4000-8000-000000000004";
    pub const MISSING: &str = "00000000-0000-4000-8000-000000000005";
    pub const BUSY: &str = "00000000-0000-4000-8000-000000000006";
    pub const SILENT: &str = "00000000-0000-4000-8000-000000000007";
}

#[tokio::test]
async fn sends_an_encrypted_notification_removes_gone_phones_and_retries_failing_relays_twice() {
    let (push, mock, _) = service();
    let ok = phone(&push, ids::OK, "ok", None);
    phone(&push, ids::GONE, "gone", None);
    phone(&push, ids::MISSING, "missing", None);
    phone(&push, ids::BUSY, "busy", None);
    phone(&push, ids::BROKEN, "broken", None);
    phone(&push, ids::SILENT, "silent", None);
    phone(&push, ids::QUIET, "quiet", Some(DeviceSettings { default: Level::Attention }));

    push.sender.send(&finished());
    push.sender.settled().await;

    assert_eq!(mock.to("quiet"), vec![]);
    assert_eq!(mock.to("busy").len(), 1);
    assert_eq!(mock.to("broken").len(), 3);
    // No answer in time is retried like a failing relay.
    assert_eq!(mock.to("silent").len(), 3);
    let delivered = mock.to("ok").remove(0);
    assert_eq!(delivered.silent, None);
    assert_eq!(
        ok.open(&delivered.sealed),
        json!({
            "v": 1, "type": "turn", "id": SENDER_SESSION, "time": 1_000, "sessionID": SENDER_SESSION,
            "directory": "/home/me/shop", "title": "Fix the login bug", "body": "Finished",
            "data": {"outcome": "succeeded"},
        })
    );
    let mut devices: Vec<String> = push.list.info().unwrap().devices.into_iter().map(|device| device.id).collect();
    devices.sort();
    let mut expected = vec![ids::OK, ids::BROKEN, ids::QUIET, ids::BUSY, ids::SILENT];
    expected.sort();
    assert_eq!(devices, expected);
}

#[tokio::test]
async fn follows_pauses_then_the_phones_bell_the_shared_bell_and_the_phones_default() {
    let (push, mock, _) = service();
    phone(&push, ids::OK, "ok", None);
    phone(&push, ids::QUIET, "quiet", Some(DeviceSettings { default: Level::Attention }));

    push.list.set_session_bell(SENDER_SESSION, &bell(Level::None, None)).unwrap().unwrap();
    push.list.set_device_bell(ids::QUIET, SENDER_SESSION, &bell(Level::All, None)).unwrap().unwrap();
    push.sender.send(&finished());
    push.sender.settled().await;

    push.list.update(ids::QUIET, &DevicePatch { paused: Some(true), settings: None }).unwrap().unwrap();
    push.list.remove_session_bell(SENDER_SESSION).unwrap();
    push.sender.send(&question());
    push.sender.settled().await;

    push.list.set_settings(&Settings { paused: true, until: None }).unwrap().unwrap();
    push.sender.send(&question());
    push.sender.settled().await;
    let order: Vec<String> = mock.calls().iter().map(|call| call.path.rsplit('/').next().unwrap().to_string()).collect();
    assert_eq!(order, ["quiet", "ok"]);
}

#[tokio::test]
async fn clears_a_notification_silently_once_on_the_phones_that_got_it() {
    let (push, mock, _) = service();
    let ok = phone(&push, ids::OK, "ok", None);
    phone(&push, ids::QUIET, "quiet", Some(DeviceSettings { default: Level::Attention }));

    push.sender.clear(&[SENDER_SESSION.into()], 2_000);
    push.sender.settled().await;
    assert_eq!(mock.calls(), vec![]);

    push.sender.send(&finished());
    push.sender.settled().await;
    push.sender.clear(&[SENDER_SESSION.into(), "frm_unknown".into()], 2_000);
    push.sender.settled().await;
    push.sender.clear(&[SENDER_SESSION.into()], 2_000);
    push.sender.settled().await;

    let calls = mock.calls();
    let seen: Vec<(String, Option<bool>)> = calls.iter().map(|call| (call.path.rsplit('/').next().unwrap().to_string(), call.silent)).collect();
    assert_eq!(seen, [("ok".to_string(), None), ("ok".to_string(), Some(true))]);
    let opened = ok.open(&calls[1].sealed);
    assert_eq!(opened, json!({"v": 1, "type": "clear", "ids": [SENDER_SESSION], "time": 2_000}));
    assert_eq!(serde_json::to_string(&opened).unwrap(), format!(r#"{{"v":1,"type":"clear","ids":["{SENDER_SESSION}"],"time":2000}}"#));
}

#[tokio::test]
async fn clears_a_paused_phone_and_every_notification_of_a_session() {
    let (push, mock, db) = service();
    let ok = phone(&push, ids::OK, "ok", None);
    push.sender.send(&finished());
    push.sender.send(&question());
    push.sender.send(&Notification { id: "frm_other".into(), session_id: "ses_other".into(), ..question() });
    push.sender.settled().await;
    assert_eq!(db.kv_get("push:sent:frm_1").unwrap(), Some(json!({"sessionID": SENDER_SESSION, "devices": [ids::OK]})));
    push.list.update(ids::OK, &DevicePatch { paused: Some(true), settings: None }).unwrap().unwrap();
    push.sender.clear_session(SENDER_SESSION, 3_000);
    push.sender.settled().await;
    let cleared: Vec<Value> = mock.calls()[3..].iter().map(|call| ok.open(&call.sealed)["ids"][0].clone()).collect();
    assert_eq!(cleared, [json!("frm_1"), json!(SENDER_SESSION)]);
    assert_eq!(db.kv_scan("push:sent:", None, None).unwrap().0.len(), 1);
}

fn byte_len(text: &str) -> usize {
    text.len()
}

fn matches_cut(value: &Value, fill: char) -> bool {
    let text = value.as_str().unwrap();
    text.ends_with('…') && text.trim_end_matches('…').chars().all(|c| c == fill) && text.len() > 1
}

#[test]
fn cuts_bulk_before_small_facts_so_the_box_fits_the_relay() {
    for body in ["é".repeat(5_000), "漢".repeat(1_500), "\n".repeat(3_000)] {
        let text = sender::message(&Notification { body: body.clone(), ..question() });
        assert!(byte_len(&text) <= 2600);
        let expected: String = body.chars().take(199).collect::<String>() + "…";
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["body"], json!(expected));
    }
    let data = json!({
        "requestID": "per_1",
        "replySessionID": SENDER_SESSION,
        "action": "shell",
        "resources": ["git push", "x".repeat(5_000), "ls"],
        "save": ["git push *"],
        "decisions": ["once", "always", "reject"],
    });
    let permission = Notification { kind: "permission", body: "Needs permission: shell".into(), data: object(data.clone()), ..question() };
    let text = sender::message(&permission);
    assert!(byte_len(&text) <= 2600);
    assert!(byte_len(&text) > 2580);
    let cut = serde_json::from_str::<Value>(&text).unwrap()["data"].clone();
    assert!(matches_cut(&cut["resources"][1], 'x'));
    let mut expected = data.clone();
    expected["resources"] = json!(["git push", cut["resources"][1].clone()]);
    expected["resourceCount"] = json!(3);
    expected["truncated"] = json!(true);
    assert_eq!(cut, expected);

    let resources: Vec<String> = (0..300).map(|i| format!("mkdir -p src/dir{i}")).collect();
    let mut many = object(data.clone());
    many.insert("resources".into(), json!(resources));
    let many = sender::message(&Notification { kind: "permission", data: many, ..question() });
    assert!(byte_len(&many) <= 2600);
    let many: Value = serde_json::from_str(&many).unwrap();
    assert!(many["data"]["resources"].as_array().unwrap().iter().all(|r| !r.as_str().unwrap().contains('…')));
    assert_eq!(many["data"]["resourceCount"], json!(300));

    let options = json!([{"label": "A"}, {"label": "abcd", "value": "b"}, {"label": "Z".repeat(100)}]);
    let described: Vec<Value> = options
        .as_array()
        .unwrap()
        .iter()
        .map(|option| {
            let mut option = option.clone();
            option["description"] = json!("An option");
            option
        })
        .collect();
    let field = json!({"key": "q0", "type": "string", "description": "b".repeat(3_000), "options": described});
    let cut = sender::message(&Notification { data: object(json!({"formID": "frm_1", "inlineReply": true, "fields": [field]})), ..question() });
    assert!(byte_len(&cut) <= 2600);
    let cut: Value = serde_json::from_str(&cut).unwrap();
    assert!(matches_cut(&cut["data"]["fields"][0]["description"], 'b'));
    assert_eq!(
        cut["data"],
        json!({
            "formID": "frm_1",
            "fields": [{"key": "q0", "type": "string", "description": cut["data"]["fields"][0]["description"].clone(), "options": options}],
            "truncated": true,
        })
    );

    // More options than fit: only the ids and small facts go out, and the app fetches the form.
    let paths: Vec<Value> = (0..100).map(|i| json!({"label": format!("src/components/feature-{i}/index.tsx")})).collect();
    let most = sender::message(&Notification {
        data: object(json!({
            "formID": "frm_1", "replySessionID": SENDER_SESSION, "kind": "question", "fieldCount": 1, "inlineReply": true,
            "fields": [{"key": "q0", "type": "string", "options": paths}],
        })),
        ..question()
    });
    assert_eq!(
        most,
        json!({
            "v": 1, "type": "form", "id": "frm_1", "time": 1_000, "sessionID": SENDER_SESSION, "attention": true,
            "title": "Fix the login bug", "body": "Which database?",
            "data": {"formID": "frm_1", "replySessionID": SENDER_SESSION, "kind": "question", "fieldCount": 1, "truncated": true},
        })
        .to_string()
    );

    let error = json!({"type": "provider.rate-limit", "message": "e".repeat(3_000), "status": 429, "retryAfterMs": 30_000});
    let failed = sender::message(&Notification {
        body: "Failed".into(),
        data: object(json!({"outcome": "failed", "text": "a".repeat(500), "error": error})),
        ..finished()
    });
    assert!(byte_len(&failed) <= 2600);
    let failed: Value = serde_json::from_str(&failed).unwrap();
    assert!(matches_cut(&failed["data"]["error"]["message"], 'e'));
    let mut expected_error = error.clone();
    expected_error["message"] = failed["data"]["error"]["message"].clone();
    assert_eq!(failed["data"], json!({"outcome": "failed", "error": expected_error, "truncated": true}));

    assert_eq!(
        sender::message(&question()),
        json!({
            "v": 1, "type": "form", "id": "frm_1", "time": 1_000, "sessionID": SENDER_SESSION, "directory": "/home/me/shop",
            "attention": true, "title": "Fix the login bug", "body": "Which database?", "data": {"formID": "frm_1"},
        })
        .to_string()
    );
}

// ---- PushWatcher -------------------------------------------------------------------------------

fn global(root: &Path) -> oc_util::Global {
    let g = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    oc_util::Global {
        home: g("home"),
        data: g("data"),
        cache: g("cache"),
        config: g("config"),
        state: g("state"),
        tmp: g("tmp"),
        bin: g("bin"),
        log: g("log"),
        repos: g("repos"),
    }
}

struct Watched {
    app: Arc<App>,
    push: Arc<Push>,
    mock: Arc<Mock>,
    parent: String,
    child: String,
    grandchild: String,
    directory: String,
    message: String,
    active: Arc<Mutex<Vec<String>>>,
    background: Arc<Mutex<Vec<JobRecovery>>>,
    _tmp: tempfile::TempDir,
}

const WATCHED_ID: &str = "00000000-0000-4000-8000-000000000001";

impl Watched {
    async fn new() -> Watched {
        let tmp = tempfile::tempdir().unwrap();
        let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
        let project = root.join("push");
        std::fs::create_dir_all(&project).unwrap();
        let app = App::new(global(&root.join("g")), oc_storage::Database::memory().unwrap(), "test");
        let mock = Arc::new(Mock::default());
        let push = Push::new(app.db.clone(), app.bus.clone(), mock.clone(), oc_core::push::list::system_clock());
        let (active, background) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (a, b) = (active.clone(), background.clone());
        push.set_running(Arc::new(move |_| (a.lock().clone(), b.lock().clone())));
        let create = |title: &'static str, parent: Option<String>| {
            let location = parent.is_none().then(|| LocationRef { directory: project.display().to_string(), workspace_id: None });
            let app = app.clone();
            async move {
                let input = oc_core::session::CreateInput { location, parent_id: parent, title: Some(title.into()), ..Default::default() };
                app.sessions.create(input).await.unwrap()
            }
        };
        let parent = create("Fix the login bug", None).await;
        let child = create("Look for the cause", Some(parent.id.clone())).await;
        let grandchild = create("Read the logs", Some(child.id.clone())).await;
        // The parent's newest assistant message: reasoning, then text.
        let message = oc_schema::id::message();
        let model = ModelRef { id: "model".into(), provider_id: "provider".into(), variant: None };
        let events = vec![
            SessionEvent::StepStarted {
                session_id: parent.id.clone(),
                assistant_message_id: message.clone(),
                agent: "build".into(),
                model,
                credential_id: None,
                snapshot: None,
                started: 0,
            },
            SessionEvent::ReasoningStarted { session_id: parent.id.clone(), assistant_message_id: message.clone(), ordinal: 0, native: None },
            SessionEvent::ReasoningEnded {
                session_id: parent.id.clone(),
                assistant_message_id: message.clone(),
                ordinal: 0,
                text: "Check the session code".into(),
                native: None,
            },
            SessionEvent::TextStarted { session_id: parent.id.clone(), assistant_message_id: message.clone(), ordinal: 1 },
            SessionEvent::TextEnded {
                session_id: parent.id.clone(),
                assistant_message_id: message.clone(),
                ordinal: 1,
                text: "Fixed the login bug.".into(),
                native: None,
            },
        ];
        for event in events {
            app.bus.commit_one(event).unwrap();
        }
        // Watching from here, so the setup's step is not a turn.
        push.watch(&app);
        let directory = parent.location.directory.clone();
        Watched {
            app,
            push,
            mock,
            parent: parent.id,
            child: child.id,
            grandchild: grandchild.id,
            directory,
            message,
            active,
            background,
            _tmp: tmp,
        }
    }

    /// Registers the phone, and answers with its secret.
    fn phone(&self) -> Phone {
        phone(&self.push, WATCHED_ID, "ok", None)
    }

    fn publish(&self, kind: &str, data: Value) -> oc_core::bus::Event {
        self.app.bus.publish(kind, data, None)
    }

    fn step(&self, session: &str) {
        self.publish("session.step.started", json!({"sessionID": session}));
    }

    async fn boxes(&self, n: usize) -> Vec<Call> {
        self.mock.until(|calls| calls.len() >= n).await;
        // Let anything else in flight land, so a count above `n` shows.
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.push.sender.settled().await;
        let calls = self.mock.calls();
        assert_eq!(calls.len(), n, "{calls:?}");
        calls
    }
}

#[tokio::test]
async fn notifies_when_a_top_level_session_finishes_a_model_turn_or_fails() {
    let w = Watched::new().await;
    let key = w.phone();

    w.step(&w.child);
    w.publish("session.execution.succeeded", json!({"sessionID": w.child}));
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    w.step(&w.parent);
    w.publish("session.execution.interrupted", json!({"sessionID": w.parent, "reason": "user"}));
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    w.step(&w.parent);
    let succeeded = w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    w.boxes(1).await;
    let error = json!({"type": "provider.rate-limit", "message": "x", "status": 429, "retryAfterMs": 30_000});
    let failed = w.publish("session.execution.failed", json!({"sessionID": w.parent, "error": error}));
    let boxes = w.boxes(2).await;

    let opened: Vec<Value> = boxes.iter().map(|call| key.open(&call.sealed)).collect();
    assert_eq!(
        opened,
        [
            json!({
                "v": 1, "type": "turn", "id": w.parent, "time": succeeded.created, "sessionID": w.parent,
                "directory": w.directory, "title": "Fix the login bug", "body": "Finished",
                "data": {
                    "outcome": "succeeded", "messageID": w.message,
                    "idleMessageID": oc_schema::id::message_from_event(&succeeded.id), "text": "Fixed the login bug.",
                },
            }),
            json!({
                "v": 1, "type": "turn", "id": w.parent, "time": failed.created, "sessionID": w.parent,
                "directory": w.directory, "title": "Fix the login bug", "body": "Failed",
                "data": {
                    "outcome": "failed", "idleMessageID": oc_schema::id::message_from_event(&failed.id),
                    "error": {"type": "provider.rate-limit", "message": "x", "status": 429, "retryAfterMs": 30_000},
                },
            }),
        ]
    );
}

#[tokio::test]
async fn sends_only_the_last_500_characters_of_the_turns_text_and_nothing_without_a_phone() {
    let w = Watched::new().await;
    // No phone: the turn is not sent, and nothing is recorded.
    w.step(&w.parent);
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(w.mock.calls(), vec![]);

    let key = w.phone();
    let message = oc_schema::id::message();
    let model = ModelRef { id: "model".into(), provider_id: "provider".into(), variant: None };
    let text = format!("  {}{}\n", "a".repeat(10), "漢".repeat(500));
    for event in [
        SessionEvent::StepStarted { session_id: w.parent.clone(), assistant_message_id: message.clone(), agent: "build".into(), model, credential_id: None, snapshot: None, started: 0 },
        SessionEvent::TextStarted { session_id: w.parent.clone(), assistant_message_id: message.clone(), ordinal: 0 },
        SessionEvent::TextEnded { session_id: w.parent.clone(), assistant_message_id: message.clone(), ordinal: 0, text, native: None },
    ] {
        w.app.bus.commit_one(event).unwrap();
    }
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    let boxes = w.boxes(1).await;
    let data = key.open(&boxes[0].sealed)["data"].clone();
    assert_eq!(data["text"], json!("漢".repeat(500)));
    assert_eq!(data["messageID"], json!(message));
}

#[tokio::test]
async fn holds_a_finished_turn_while_a_subagent_runs_and_counts_the_background_work_still_running() {
    let w = Watched::new().await;
    let key = w.phone();

    *w.active.lock() = vec![w.parent.clone(), w.child.clone()];
    w.step(&w.parent);
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    w.step(&w.parent);
    w.publish("session.execution.failed", json!({"sessionID": w.parent, "error": {"type": "unknown", "message": "x"}}));
    w.boxes(1).await;

    // A grandchild reports to the child, and a shell may never end, so neither holds the push.
    *w.active.lock() = vec![w.parent.clone(), w.grandchild.clone()];
    *w.background.lock() = vec![JobRecovery::Shell { session_id: w.parent.clone(), shell_id: "sh_1".into(), command: "bun dev".into(), persistent: None }];
    w.step(&w.parent);
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    let boxes = w.boxes(2).await;

    let data: Vec<Value> = boxes.iter().map(|call| key.open(&call.sealed)["data"].clone()).collect();
    assert_eq!((data[0]["outcome"].clone(), data[0]["background"].clone()), (json!("failed"), json!({"subagent": 1})));
    assert_eq!((data[1]["outcome"].clone(), data[1]["background"].clone()), (json!("succeeded"), json!({"shell": 1, "subagent": 1})));
}

fn form(id: &str, session: &str, kind: &str) -> Value {
    json!({
        "id": id,
        "sessionID": session,
        "title": "Questions",
        "metadata": {"kind": kind, "tool": {"messageID": "msg_1", "id": "call_1"}},
        "fields": [
            {
                "key": "q0", "title": "Database", "description": "Which database?", "type": "string",
                "options": [
                    {"value": "Postgres", "label": "Postgres", "description": "The production database"},
                    {"value": "sqlite", "label": "SQLite"},
                ],
                "custom": true,
            },
            {"key": "q1", "title": "Seed", "type": "boolean"},
        ],
    })
}

#[tokio::test]
async fn asks_for_questions_and_permissions_also_from_subagents_under_the_top_level_session() {
    let w = Watched::new().await;
    let key = w.phone();

    w.publish("form.created", json!({"form": form("frm_other", &w.child, "elicitation")}));
    w.publish("form.created", json!({"form": form("frm_global", "global", "question")}));
    let created = w.publish("form.created", json!({"form": form("frm_1", &w.grandchild, "question")}));
    w.boxes(1).await;
    let asked = w.publish(
        "permission.asked",
        json!({
            "id": "per_1", "sessionID": w.child, "action": "bash", "resources": ["git push"], "save": ["git push *"],
            "source": {"type": "tool", "messageID": "msg_2", "id": "call_2"}, "message": "Pushes to main",
        }),
    );
    let boxes = w.boxes(2).await;

    let opened: Vec<Value> = boxes.iter().map(|call| key.open(&call.sealed)).collect();
    assert_eq!(
        opened,
        [
            json!({
                "v": 1, "type": "form", "id": "frm_1", "time": created.created, "sessionID": w.parent,
                "directory": w.directory, "attention": true, "title": "Fix the login bug", "body": "Which database?",
                "data": {
                    "formID": "frm_1", "replySessionID": w.grandchild, "kind": "question", "fieldCount": 2,
                    "source": {"type": "tool", "messageID": "msg_1", "id": "call_1"},
                    "fields": [{
                        "key": "q0", "type": "string", "title": "Database", "description": "Which database?", "custom": true,
                        "options": [
                            {"label": "Postgres", "description": "The production database"},
                            {"label": "SQLite", "value": "sqlite"},
                        ],
                    }],
                },
            }),
            json!({
                "v": 1, "type": "permission", "id": "per_1", "time": asked.created, "sessionID": w.parent,
                "directory": w.directory, "attention": true, "title": "Fix the login bug", "body": "Needs permission: bash",
                "data": {
                    "requestID": "per_1", "replySessionID": w.child, "action": "bash", "resources": ["git push"],
                    "save": ["git push *"], "decisions": ["once", "always", "reject"], "message": "Pushes to main",
                    "source": {"type": "tool", "messageID": "msg_2", "id": "call_2"},
                },
            }),
        ]
    );
    // Key order as 2.4.3 builds the message.
    let raw = crypto::open(&key.secret, &key.id, &boxes[1].sealed).unwrap();
    assert!(raw.starts_with(&format!(r#"{{"v":1,"type":"permission","id":"per_1","time":{},"sessionID":"{}","directory":"#, asked.created, w.parent)), "{raw}");
}

#[tokio::test]
async fn clears_a_notification_once_it_is_answered_interrupted_or_followed_by_a_new_prompt() {
    let w = Watched::new().await;
    let key = w.phone();
    let ask = |id: &str| w.publish("permission.asked", json!({"id": id, "sessionID": w.child, "action": "bash", "resources": ["git push"]}));
    let prompt = |kind: &str| {
        w.publish(
            "session.inbox.enqueued",
            json!({"sessionID": w.parent, "inboxID": oc_schema::id::message(), "item": {"type": kind, "payload": {"text": "Next"}, "delivery": "steer"}}),
        )
    };

    // Nothing was sent for these, so nothing is cleared.
    w.publish("permission.replied", json!({"sessionID": w.child, "requestID": "per_unknown", "reply": "once"}));
    prompt("user");

    ask("per_1");
    let boxes = w.boxes(1).await;
    // Nothing to save, so "always" isn't offered.
    assert_eq!(key.open(&boxes[0].sealed)["data"]["decisions"], json!(["once", "reject"]));
    let replied = w.publish("permission.replied", json!({"sessionID": w.child, "requestID": "per_1", "reply": "once"}));
    w.boxes(2).await;

    w.publish(
        "form.created",
        json!({"form": {
            "id": "frm_1", "sessionID": w.child, "title": "Questions", "metadata": {"kind": "question"},
            "fields": [{"key": "q0", "title": "Database", "type": "string", "custom": true}],
        }}),
    );
    let boxes = w.boxes(3).await;
    // A form with one field can be answered from the notification.
    assert_eq!(
        key.open(&boxes[2].sealed)["data"],
        json!({
            "formID": "frm_1", "replySessionID": w.child, "kind": "question", "fieldCount": 1, "inlineReply": true,
            "fields": [{"key": "q0", "type": "string", "title": "Database", "custom": true}],
        })
    );
    let cancelled = w.publish("form.cancelled", json!({"id": "frm_1", "sessionID": w.child}));
    w.boxes(4).await;

    // An interrupted request gets no reply.
    ask("per_2");
    w.boxes(5).await;
    let interrupted = w.publish("session.execution.interrupted", json!({"sessionID": w.child, "reason": "user"}));
    w.boxes(6).await;

    w.step(&w.parent);
    w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
    w.boxes(7).await;
    prompt("synthetic");
    let prompted = prompt("user");
    w.boxes(8).await;

    // Archiving or deleting the session removes whatever is still showing for it.
    for gone in ["session.archived", "session.deleted"] {
        let before = w.mock.calls().len();
        ask("per_3");
        w.step(&w.parent);
        w.publish("session.execution.succeeded", json!({"sessionID": w.parent}));
        w.boxes(before + 2).await;
        w.publish(gone, json!({"sessionID": w.parent}));
        let boxes = w.boxes(before + 4).await;
        let mut cleared: Vec<Value> = boxes[before + 2..].iter().map(|call| key.open(&call.sealed)["ids"][0].clone()).collect();
        cleared.sort_by_key(|id| id.to_string());
        let mut expected = vec![json!(w.parent), json!("per_3")];
        expected.sort_by_key(|id| id.to_string());
        assert_eq!(cleared, expected, "{gone}");
        assert!(boxes[before + 2..].iter().all(|call| call.silent == Some(true)));
    }

    let calls = w.mock.calls();
    let silent: Vec<Option<bool>> = calls[..8].iter().map(|call| call.silent).collect();
    assert_eq!(silent, [None, Some(true), None, Some(true), None, Some(true), None, Some(true)]);
    let cleared: Vec<Value> = calls[..8].iter().filter(|call| call.silent == Some(true)).map(|call| key.open(&call.sealed)).collect();
    assert_eq!(
        cleared,
        [
            json!({"v": 1, "type": "clear", "ids": ["per_1"], "time": replied.created}),
            json!({"v": 1, "type": "clear", "ids": ["frm_1"], "time": cancelled.created}),
            json!({"v": 1, "type": "clear", "ids": ["per_2"], "time": interrupted.created}),
            json!({"v": 1, "type": "clear", "ids": [w.parent], "time": prompted.created}),
        ]
    );
}

#[tokio::test]
async fn clears_a_finished_turn_once_it_is_viewed_but_not_by_a_view_reported_as_the_turn_ends() {
    let w = Watched::new().await;
    let key = w.phone();
    let ask = |id: &str| w.publish("permission.asked", json!({"id": id, "sessionID": w.parent, "action": "bash", "resources": ["git push"]}));

    ask("per_1");
    w.step(&w.parent);
    w.publish("session.execution.failed", json!({"sessionID": w.parent, "error": {"type": "unknown", "message": "x"}}));
    w.boxes(3).await;
    ask("per_2");
    w.boxes(4).await;

    // The session was open when the turn ended, so nobody has necessarily seen it.
    w.publish("session.viewed", json!({"sessionID": w.parent, "idle": oc_schema::id::now_ms()}));
    w.publish("permission.replied", json!({"sessionID": w.parent, "requestID": "per_2", "reply": "once"}));
    w.boxes(5).await;
    ask("per_3");
    w.boxes(6).await;
    w.publish("session.viewed", json!({"sessionID": w.parent, "idle": oc_schema::id::now_ms() - 60_000}));
    let boxes = w.boxes(7).await;

    // A view never clears a pending permission: only its answer does.
    let seen: Vec<(Value, Value)> = boxes[3..]
        .iter()
        .map(|call| {
            let item = key.open(&call.sealed);
            let id = item.get("id").cloned().unwrap_or_else(|| item["ids"][0].clone());
            (item["type"].clone(), id)
        })
        .collect();
    assert_eq!(
        seen,
        [
            (json!("permission"), json!("per_2")),
            (json!("clear"), json!("per_2")),
            (json!("permission"), json!("per_3")),
            (json!("clear"), json!(w.parent)),
        ]
    );
}

#[tokio::test]
async fn forgets_a_deleted_sessions_bells() {
    let w = Watched::new().await;
    w.phone();
    w.push.list.set_device_bell(WATCHED_ID, &w.parent, &bell(Level::None, None)).unwrap().unwrap();
    w.push.list.set_session_bell(&w.parent, &bell(Level::Attention, None)).unwrap().unwrap();
    w.app.sessions.remove(&w.parent).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let info = w.push.list.info().unwrap();
        if info.sessions.is_empty() && info.devices[0].sessions.is_empty() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the bells stayed: {info:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
