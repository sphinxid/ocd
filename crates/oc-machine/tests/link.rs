//! The link (2.4.6 `core/test/machine-link.test.ts`, `machine-frames.test.ts`, `machine-join.test.ts`,
//! `machines.test.ts`), against the stand-in worker on an in-memory carrier.

use std::sync::Arc;

use oc_machine::frames::{self, Carrier};
use oc_machine::identity::{Identity, Key};
use oc_machine::join::{self, InviteReach, Join};
use oc_machine::link::{self, Fixed};
use oc_machine::machines::{Error, Machines};
use oc_machine::noise;
use oc_machine::worker::{self, MemoryCarrier};
use serde_json::{Value, json};

fn hex(s: &str) -> Vec<u8> {
    hex::decode(s).expect("hex")
}

fn home(seed: Option<&[u8]>) -> Arc<Machines> {
    let identity = match seed {
        Some(seed) => Identity::fixed(seed),
        None => Identity::fixed(&rand::random::<[u8; 32]>()),
    };
    Machines::new(oc_storage::Database::memory().expect("db"), Arc::new(identity)).expect("machines")
}

fn printed(text: &str) -> Join {
    join::decode(text).expect("a join string this home printed")
}

async fn serve(machines: &Arc<Machines>, carrier: Arc<MemoryCarrier>, fixed: Fixed) -> Result<link::Served, link::Refused> {
    let identity = machines.identity().clone();
    link::serve(carrier, &identity, machines.as_ref(), &fixed).await
}

#[tokio::test]
async fn reproduces_the_pinned_v1_transcript() {
    let transcript: Value = serde_json::from_str(include_str!("fixtures/link-v1-transcript.json")).expect("json");
    let inputs = &transcript["inputs"];
    let input = |k: &str| hex(inputs[k].as_str().unwrap());
    let machines = home(Some(&input("home_seed")));
    let id = machines.add(inputs["machine"].as_str().unwrap()).await.unwrap();
    let worker_key = Key::from_seed(&input("worker_seed"));
    let invite = printed(&machines.invite(&id, &[], false).await.unwrap());
    // Real invitations are random, so the worker is paired first; the pinned secret is then unknown to the home,
    // which lets the paired key in, the same path a lost welcome takes.
    machines.join(&invite.secret, &worker_key.public).await.unwrap();
    let (home_end, worker_end) = worker::memory_pair();
    let home_fixed = Fixed { static_key: Some(noise::keypair(&input("home_static")).unwrap()), ephemeral: Some(noise::keypair(&input("home_ephemeral")).unwrap()), rekey_interval: None };
    let worker_fixed = Fixed { static_key: Some(noise::keypair(&input("worker_static")).unwrap()), ephemeral: Some(noise::keypair(&input("worker_ephemeral")).unwrap()), rekey_interval: None };
    let serving = tokio::spawn({
        let machines = machines.clone();
        let home_end = home_end.clone();
        async move { serve(&machines, home_end, home_fixed).await }
    });
    let secret: [u8; 32] = input("secret").try_into().unwrap();
    let mut dialed = worker::connect(worker_end.clone(), &invite.home, &worker_key, Some(&secret), &worker_fixed).await.expect("dial");
    assert_eq!(dialed.machine, "gpu");
    dialed.outbox.send(inputs["hello"].as_str().unwrap().as_bytes().to_vec());
    let served = serving.await.unwrap().expect("served");
    assert_eq!(served.hello.instance, "transcript");
    served.outbox.send(inputs["to_worker"].as_str().unwrap().as_bytes().to_vec());
    assert_eq!(dialed.inbox.next().await.unwrap(), inputs["to_worker"].as_str().unwrap().as_bytes());
    dialed.outbox.send(inputs["to_home"].as_str().unwrap().as_bytes().to_vec());
    let mut inbox = served.inbox;
    assert_eq!(inbox.next().await.unwrap(), inputs["to_home"].as_str().unwrap().as_bytes());
    let by_home = home_end.sent.lock().clone();
    let by_worker = worker_end.sent.lock().clone();
    let outputs = &transcript["outputs"];
    let got = json!({
        "home_identity": hex::encode(machines.identity().public_key().unwrap()),
        "worker_identity": hex::encode(worker_key.public),
        "message_1": hex::encode(&by_worker[0]),
        "message_2": hex::encode(&by_home[0]),
        "message_3": hex::encode(&by_worker[1]),
        "welcome": hex::encode(&by_home[1]),
        "hello": hex::encode(&by_worker[2]),
        "to_worker": hex::encode(&by_home[2]),
        "to_home": hex::encode(&by_worker[3]),
    });
    assert_eq!(&got, outputs);
}

#[tokio::test]
async fn enrols_an_invited_machine_reconnects_it_without_its_secret_and_refuses_a_stranger() {
    let machines = home(None);
    machines.add("gpu").await.unwrap();
    let invite = printed(&machines.invite("gpu", &[InviteReach::Url("http://127.0.0.1:1".into())], false).await.unwrap());
    assert_eq!(invite.reach, vec![InviteReach::Url("http://127.0.0.1:1".into())]);
    let key = Key::from_seed(&[9u8; 32]);
    let (h, w) = worker::memory_pair();
    let serving = tokio::spawn({
        let machines = machines.clone();
        async move { serve(&machines, h, Fixed::default()).await }
    });
    let dialed = worker::connect(w, &invite.home, &key, Some(&invite.secret), &Fixed::default()).await.expect("enrolled");
    dialed.send(&worker::hello("/home/w", "one"));
    assert_eq!(serving.await.unwrap().expect("served").machine, "gpu");
    assert_eq!(machines.identify(&key.public), Ok("gpu".into()));
    // A reconnect: no secret.
    let (h, w) = worker::memory_pair();
    let serving = tokio::spawn({
        let machines = machines.clone();
        async move { serve(&machines, h, Fixed::default()).await }
    });
    let dialed = worker::connect(w, &invite.home, &key, None, &Fixed::default()).await.expect("reconnected");
    dialed.send(&worker::hello("/home/w", "one"));
    assert!(serving.await.unwrap().is_ok());
    // A stranger, and a spent secret.
    for secret in [None, Some(invite.secret)] {
        let (h, w) = worker::memory_pair();
        let serving = tokio::spawn({
            let machines = machines.clone();
            async move { serve(&machines, h, Fixed::default()).await }
        });
        let stranger = Key::from_seed(&[3u8; 32]);
        let dial = tokio::time::timeout(std::time::Duration::from_secs(2), worker::connect(w, &invite.home, &stranger, secret.as_ref(), &Fixed::default())).await;
        assert!(!matches!(dial, Ok(Ok(_))));
        assert!(serving.await.unwrap().is_err());
    }
}

#[tokio::test]
async fn never_writes_message_3_to_a_home_that_does_not_prove_the_pinned_key() {
    let machines = home(None);
    machines.add("gpu").await.unwrap();
    let invite = printed(&machines.invite("gpu", &[], false).await.unwrap());
    let (h, w) = worker::memory_pair();
    tokio::spawn({
        let machines = machines.clone();
        let h = h.clone();
        async move { serve(&machines, h, Fixed::default()).await }
    });
    let other = Key::from_seed(&[4u8; 32]).public;
    let result = worker::connect(w.clone(), &other, &Key::from_seed(&[9u8; 32]), Some(&invite.secret), &Fixed::default()).await;
    assert!(result.is_err());
    // Only message 1 left the worker: the secret never reached a home it could not prove.
    assert_eq!(w.sent.lock().len(), 1);
}

#[tokio::test]
async fn refuses_each_handshake_message_one_byte_short_or_long() {
    for delta in [-1i64, 1] {
        let machines = home(None);
        machines.add("gpu").await.unwrap();
        let (h, w) = worker::memory_pair();
        let serving = tokio::spawn({
            let machines = machines.clone();
            async move { serve(&machines, h, Fixed::default()).await }
        });
        w.send(vec![1u8; (link::FIRST as i64 + delta) as usize]).await;
        assert!(serving.await.unwrap().is_err());
    }
}

#[tokio::test]
async fn sends_hello_refused_to_a_paired_worker_on_another_protocol() {
    for (protocol, recommends) in [(2, true), (4, false)] {
        let machines = home(None);
        machines.add("gpu").await.unwrap();
        let invite = printed(&machines.invite("gpu", &[], false).await.unwrap());
        let (h, w) = worker::memory_pair();
        let serving = tokio::spawn({
            let machines = machines.clone();
            async move { serve(&machines, h, Fixed::default()).await }
        });
        let mut dialed = worker::connect(w, &invite.home, &Key::from_seed(&[9u8; 32]), Some(&invite.secret), &Fixed::default()).await.unwrap();
        let mut hello = worker::hello("/home/w", "one");
        hello["protocol"] = json!(protocol);
        dialed.send(&hello);
        let refused = serving.await.unwrap().err().expect("refused");
        assert!(refused.hello_refused);
        let hint = dialed.next().await.expect("hint");
        assert_eq!(hint["type"], "hello-refused");
        assert_eq!(hint["minProtocol"], 3);
        assert_eq!(hint.get("recommendedVersion").is_some(), recommends);
        let status = &machines.list()[0]["status"];
        assert_eq!(status, &json!({ "type": "incompatible", "reason": { "type": "protocol-mismatch", "worker": protocol, "server": 3 } }));
    }
}

#[tokio::test]
async fn frames_split_a_long_message_and_refuse_one_over_max_message() {
    let (a, b) = worker::memory_pair();
    let mut i = noise::Handshake::new(true, b"p", &noise::generate_keypair(), None);
    let mut r = noise::Handshake::new(false, b"p", &noise::generate_keypair(), None);
    r.read(&i.write(&[]).unwrap()).unwrap();
    i.read(&r.write(&[]).unwrap()).unwrap();
    r.read(&i.write(&[]).unwrap()).unwrap();
    let (mut send, _) = frames::rekeying(i.split().unwrap(), 4);
    let (_, mut receive) = frames::rekeying(r.split().unwrap(), 4);
    let message = vec![b'x'; frames::PIECE * 2 + 5];
    frames::write(a.as_ref(), &mut send, &message).await.unwrap();
    assert_eq!(a.sent.lock().len(), 3);
    assert_eq!(a.sent.lock()[0].len(), frames::MAX_FRAME);
    assert_eq!(frames::read(b.as_ref(), &mut receive).await.unwrap(), message);
    // Rekeyed after the 4th message on both sides: still in step.
    for _ in 0..3 {
        frames::write(a.as_ref(), &mut send, b"{}").await.unwrap();
        assert_eq!(frames::read(b.as_ref(), &mut receive).await.unwrap(), b"{}");
    }
    assert_eq!(frames::write(a.as_ref(), &mut send, &vec![0u8; frames::MAX_MESSAGE + 1]).await, Err(frames::FrameError::TooLong));
}

#[tokio::test]
async fn machines_names_invites_and_joins() {
    let machines = home(None);
    assert_eq!(machines.add("Local").await, Err(Error::InvalidName("Local".into())));
    assert_eq!(machines.add("local").await, Err(Error::InvalidName("local".into())));
    assert_eq!(Error::InvalidName("x".into()).to_string(), "\"x\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\".");
    machines.add("gpu").await.unwrap();
    assert_eq!(machines.add("gpu").await, Err(Error::AlreadyExists("gpu".into())));
    assert_eq!(machines.list(), vec![json!({ "id": "gpu", "status": { "type": "unpaired" } })]);
    let old = printed(&machines.invite("gpu", &[], false).await.unwrap());
    let new = printed(&machines.invite("gpu", &[], false).await.unwrap());
    // The older join string was replaced.
    assert_eq!(machines.join(&old.secret, &[5; 32]).await, Err(Error::InvalidJoin));
    assert_eq!(machines.join(&new.secret, &[5; 31]).await, Err(Error::InvalidJoin));
    assert_eq!(machines.join(&new.secret, &[5; 32]).await, Ok("gpu".into()));
    assert_eq!(machines.join(&new.secret, &[5; 32]).await, Err(Error::InvalidJoin));
    assert_eq!(machines.list()[0]["status"], json!({ "type": "offline" }));
    assert_eq!(machines.invite("gpu", &[], false).await, Err(Error::AlreadyPaired("gpu".into())));
    assert_eq!(Error::AlreadyPaired("gpu".into()).to_string(), "\"gpu\" is already paired. Use replace to pair it again.");
    let long = vec![InviteReach::Url("x".repeat(4000))];
    assert!(matches!(machines.invite("gpu", &long, true).await, Err(Error::JoinTooLong(n)) if n > 4096));
    assert_eq!(Error::JoinTooLong(5000).to_string(), "Join string is 5000 characters, exceeding the 4096-character limit.");
    assert!(machines.remove("gpu").await);
    assert!(!machines.remove("gpu").await);
    assert_eq!(machines.identify(&[5; 32]), Err(Error::UnknownKey));
}

/// A worker dialled in with `key` (and `secret`, to enrol) and served, before the home serves it as a machine.
async fn dialed(machines: &Arc<Machines>, key: &Key, secret: Option<[u8; 32]>) -> (link::Served, worker::WorkerLink) {
    let (h, w) = worker::memory_pair();
    let serving = tokio::spawn({
        let machines = machines.clone();
        async move { serve(&machines, h, Fixed::default()).await }
    });
    let home: [u8; 32] = machines.identity().public_key().unwrap();
    let worker = worker::connect(w, &home, key, secret.as_ref(), &Fixed::default()).await.expect("dialled");
    worker.send(&worker::hello("/home/w", "one"));
    (serving.await.unwrap().expect("served"), worker)
}

/// Serves the link as its machine until it is lost, replaced or refused.
fn connected(machines: &Arc<Machines>, served: link::Served) -> tokio::task::JoinHandle<Result<(), Error>> {
    let machines = machines.clone();
    tokio::spawn(async move {
        let (id, connection) = oc_machine::driver::Connection::from_served(served);
        machines.connect(&id, connection).await
    })
}

fn status(machines: &Machines, id: &str) -> Value {
    machines.list().into_iter().find(|m| m["id"] == id).expect("listed")["status"].clone()
}

async fn online(machines: &Machines, id: &str) {
    for _ in 0..500 {
        if status(machines, id)["type"] == "online" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{id} never came online: {}", status(machines, id));
}

async fn paired(machines: &Arc<Machines>, id: &str, key: &Key, replace: bool) {
    let printed = printed(&machines.invite(id, &[], replace).await.unwrap());
    assert_eq!(machines.join(&printed.secret, &key.public).await, Ok(id.to_string()));
}

#[tokio::test]
async fn refuses_a_served_link_whose_proved_key_its_machine_replaced_before_the_home_served_it() {
    let machines = home(None);
    machines.add("gpu").await.unwrap();
    let key = Key::from_seed(&[9u8; 32]);
    paired(&machines, "gpu", &key, false).await;
    let (served, _worker) = dialed(&machines, &key, None).await;
    assert_eq!(served.key.as_deref(), Some(base64_url(&key.public).as_str()));
    // The handshake is through with the old key, and the machine is paired again before the home serves it.
    paired(&machines, "gpu", &Key::from_seed(&[8u8; 32]), true).await;
    let refused = tokio::time::timeout(std::time::Duration::from_secs(10), connected(&machines, served)).await.expect("refused at once");
    assert_eq!(refused.unwrap(), Err(Error::UnknownKey));
    assert_eq!(status(&machines, "gpu"), json!({ "type": "offline" }));
}

#[tokio::test]
async fn disconnects_a_machine_whose_key_is_replaced_and_serves_the_new_key() {
    let machines = home(None);
    machines.add("gpu").await.unwrap();
    let old = Key::from_seed(&[9u8; 32]);
    paired(&machines, "gpu", &old, false).await;
    let (served, mut worker) = dialed(&machines, &old, None).await;
    let serving = connected(&machines, served);
    online(&machines, "gpu").await;
    let machine = machines.get("gpu").unwrap();
    let spawning = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(oc_machine::driver::Spawn { argv: vec!["sleep".into(), "9".into()], cwd: "/".into(), ..Default::default() }).await }
    });
    let start = worker.next().await.expect("start");
    worker.send(&json!({ "type": "started", "id": start["id"], "pid": 7 }));
    let process = spawning.await.unwrap().unwrap();

    // Re-pairing with the same key is the same worker: left alone.
    paired(&machines, "gpu", &old, true).await;
    assert_eq!(status(&machines, "gpu")["type"], "online");
    assert!(process.is_running());

    let replacement = Key::from_seed(&[8u8; 32]);
    paired(&machines, "gpu", &replacement, true).await;
    // The worker the old key proved no longer serves the machine, and its process went with it.
    assert_eq!(process.exit().await.unwrap_err(), oc_machine::MachineError::Unknown { machine: "gpu".into() });
    assert_eq!(serving.await.unwrap(), Ok(()));
    assert_eq!(status(&machines, "gpu"), json!({ "type": "offline" }));
    assert_eq!(machines.identify(&old.public), Err(Error::UnknownKey));
    assert_eq!(machines.identify(&replacement.public), Ok("gpu".into()));

    // The new key's worker connects without a secret, and the machine serves it.
    let (served, _worker) = dialed(&machines, &replacement, None).await;
    let _serving = connected(&machines, served);
    online(&machines, "gpu").await;
}

#[tokio::test]
async fn refuses_a_key_another_process_already_paired_as_one_join_refusal() {
    let db = oc_storage::Database::memory().expect("db");
    let machines = Machines::new(db.clone(), Arc::new(Identity::fixed(&[1u8; 32]))).expect("machines");
    machines.add("gpu").await.unwrap();
    let key = [9u8; 32];
    // Another process paired `box` with this key after this one loaded the table, so only the unique index knows.
    db.with(|c| c.execute("INSERT INTO machine (id, key, time_created) VALUES ('box', ?, 0)", [base64_url(&key)])).unwrap();
    let printed = printed(&machines.invite("gpu", &[], false).await.unwrap());
    assert_eq!(machines.join(&printed.secret, &key).await, Err(Error::InvalidJoin));
    assert_eq!(machines.identify(&key), Err(Error::UnknownKey));
    assert_eq!(status(&machines, "gpu"), json!({ "type": "unpaired" }));
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Both ends of a fresh Noise transport, rekeying as the link does.
fn ciphers() -> ((frames::SendCipher, frames::ReceiveCipher), (frames::SendCipher, frames::ReceiveCipher)) {
    let mut i = noise::Handshake::new(true, b"p", &noise::generate_keypair(), None);
    let mut r = noise::Handshake::new(false, b"p", &noise::generate_keypair(), None);
    r.read(&i.write(&[]).unwrap()).unwrap();
    i.read(&r.write(&[]).unwrap()).unwrap();
    r.read(&i.write(&[]).unwrap()).unwrap();
    (frames::rekeying(i.split().unwrap(), frames::REKEY_INTERVAL), frames::rekeying(r.split().unwrap(), frames::REKEY_INTERVAL))
}

/// A carrier whose first send waits until it is let go, counting the sends that went through.
struct Gated {
    inner: Arc<MemoryCarrier>,
    held: std::sync::atomic::AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
    sends: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Carrier for Gated {
    async fn send(&self, message: Vec<u8>) {
        if self.held.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.started.notify_one();
            let _ = self.release.acquire().await.expect("open");
        }
        self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.send(message).await;
    }

    async fn receive(&self) -> Result<Vec<u8>, frames::Closed> {
        self.inner.receive().await
    }
}

fn gated(inner: Arc<MemoryCarrier>) -> Arc<Gated> {
    Arc::new(Gated {
        inner,
        held: true.into(),
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        sends: 0.into(),
    })
}

#[tokio::test]
async fn sends_prioritized_messages_ahead_of_queued_normal_ones_keeping_each_lane_in_order() {
    let (a, b) = worker::memory_pair();
    let ((send, receive), (_, mut peer)) = ciphers();
    let carrier = gated(a);
    let opened = frames::open(carrier.clone(), send, receive);
    opened.outbox.send_bulk(b"normal:1".to_vec());
    carrier.started.notified().await;
    opened.outbox.send_bulk(b"normal:2".to_vec());
    opened.outbox.send(b"high:1".to_vec());
    opened.outbox.send_bulk(b"normal:3".to_vec());
    opened.outbox.send(b"high:2".to_vec());
    carrier.release.add_permits(1);
    let mut received = Vec::new();
    for _ in 0..5 {
        received.push(String::from_utf8(frames::read(b.as_ref(), &mut peer).await.unwrap()).unwrap());
    }
    assert_eq!(received, ["normal:1", "high:1", "high:2", "normal:2", "normal:3"]);
}

#[tokio::test]
async fn drops_queued_messages_of_both_lanes_when_the_link_ends() {
    let (a, _b) = worker::memory_pair();
    let ((send, receive), _) = ciphers();
    let carrier = gated(a);
    let mut opened = frames::open(carrier.clone(), send, receive);
    opened.outbox.send_bulk(b"normal:1".to_vec());
    carrier.started.notified().await;
    opened.outbox.send_bulk(b"normal:2".to_vec());
    opened.outbox.send(b"high:1".to_vec());
    opened.inbox.end();
    assert_eq!(opened.inbox.next().await, None);
    opened.outbox.send(b"high:after".to_vec());
    opened.outbox.send_bulk(b"normal:after".to_vec());
    carrier.release.add_permits(1);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // Only the message already on its way went out.
    assert_eq!(carrier.sends.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn prioritizes_control_and_small_fs_messages_ahead_of_queued_bulk_writes_on_a_served_link() {
    let machines = home(None);
    machines.add("gpu").await.unwrap();
    let key = Key::from_seed(&[9u8; 32]);
    paired(&machines, "gpu", &key, false).await;
    let (served, mut worker) = dialed(&machines, &key, None).await;
    use base64::Engine;
    let b64 = |n: usize, fill: u8| base64::engine::general_purpose::STANDARD.encode(vec![fill; n]);
    let bulk1 = json!({ "type": "fs", "req": 1, "call": "write", "path": "/bulk1", "bytes": b64(20 * 1024, 1) });
    let bulk2 = json!({ "type": "fs", "req": 2, "call": "append", "path": "/bulk2", "bytes": b64(20 * 1024, 2) });
    let small = json!({ "type": "fs", "req": 3, "call": "write", "path": "/small", "bytes": b64(1024, 3) });
    let stat = json!({ "type": "fs", "req": 4, "call": "stat", "path": "/probe" });
    let control = json!({ "type": "release", "id": "ctrl" });
    for message in [&bulk1, &bulk2, &small, &stat, &control] {
        link::send_to_worker(&served.outbox, message);
    }
    let mut delivered = Vec::new();
    for _ in 0..5 {
        delivered.push(worker.next().await.expect("message"));
    }
    assert_eq!(delivered, [small, stat, control, bulk1, bulk2]);
    // 16 KiB is still small; one byte more is bulk.
    let write = |n: usize| json!({ "type": "fs", "req": 5, "call": "write", "path": "/x", "bytes": b64(n, 0) });
    assert!(link::prioritize_to_worker(&write(link::BULK_WRITE_THRESHOLD)));
    assert!(!link::prioritize_to_worker(&write(link::BULK_WRITE_THRESHOLD + 1)));
    assert!(link::prioritize_to_worker(&json!({ "type": "stdin", "id": "p", "req": 6, "data": b64(60 * 1024, 0) })));
}

/// Every log line written while `run` runs, as text.
async fn logged<F: std::future::Future<Output = ()>>(run: F) -> String {
    #[derive(Clone, Default)]
    struct Lines(Arc<parking_lot::Mutex<Vec<u8>>>);
    impl std::io::Write for Lines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
    let guard = tracing::subscriber::set_default(subscriber);
    run.await;
    drop(guard);
    String::from_utf8(lines.0.lock().clone()).unwrap()
}

#[tokio::test]
async fn logs_a_warning_on_a_broken_or_undecodable_frame_but_not_on_a_closed_carrier() {
    // A carrier that closes is how a link ends: nothing is logged.
    let closed = logged(async {
        let (a, b) = worker::memory_pair();
        let ((send, receive), _) = ciphers();
        let mut opened = frames::open(a, send, receive);
        drop(b);
        assert_eq!(opened.inbox.next().await, None);
    })
    .await;
    assert_eq!(closed, "");

    // A frame with an unknown tag.
    let bad_frame = logged(async {
        let (a, b) = worker::memory_pair();
        let ((send, receive), (mut peer, _)) = ciphers();
        let mut opened = frames::open(a, send, receive);
        b.send(peer.encrypt(&[2, 65]).unwrap()).await;
        assert_eq!(opened.inbox.next().await, None);
    })
    .await;
    assert_eq!(bad_frame.matches("WARN").count(), 1, "{bad_frame}");
    assert!(bad_frame.contains("Link frame read failed: BadFrame"), "{bad_frame}");

    // A frame that does not decrypt.
    let corrupt = logged(async {
        let (a, b) = worker::memory_pair();
        let ((send, receive), _) = ciphers();
        let mut opened = frames::open(a, send, receive);
        b.send(vec![0u8; 40]).await;
        assert_eq!(opened.inbox.next().await, None);
    })
    .await;
    assert_eq!(corrupt.matches("WARN").count(), 1, "{corrupt}");
    assert!(corrupt.contains("BadMessage"), "{corrupt}");

    // A whole message that is not one the worker sends ends the connection with a warning.
    let undecodable = logged(async {
        let (a, b) = worker::memory_pair();
        let ((send, receive), (mut peer, _)) = ciphers();
        let opened = frames::open(a, send, receive);
        let machine = oc_machine::driver::Machine::new("gpu");
        let hello = oc_machine::wire::Hello::decode(&worker::hello("/home/w", "one")).unwrap();
        let connection = oc_machine::driver::Connection {
            hello,
            key: None,
            outbox: opened.outbox,
            inbound: oc_machine::driver::Inbound::Link(opened.inbox),
            describe: None,
        };
        frames::write(b.as_ref(), &mut peer, b"hello").await.unwrap();
        machine.connect(connection).await;
    })
    .await;
    assert_eq!(undecodable.matches("WARN").count(), 1, "{undecodable}");
    assert!(undecodable.contains("Link frame decode failed"), "{undecodable}");
    assert!(undecodable.contains("bytes=5"), "{undecodable}");
}

// 2.5.1 (#69227, `machine-frames.test.ts`): binary payloads round-trip through the wire's base64, which the platform's
// own decoder now reads, and malformed base64 is still refused.
#[test]
fn round_trips_binary_wire_payloads_via_base64_and_rejects_malformed_base64() {
    use oc_machine::wire::{FileCall, FromWorker, bytes, decode_base64};
    for payload in [Vec::new(), rand::random_iter::<u8>().take(257).collect(), rand::random_iter::<u8>().take(256 * 1024 + 3).collect::<Vec<u8>>()] {
        let call = FileCall::Write("/tmp/data.bin".into(), payload.clone());
        let encoded = call.encode(1);
        assert!(encoded["bytes"].is_string());
        assert_eq!(encoded.to_string().len(), call.encoded_len(1));
        assert_eq!(bytes(encoded.get("bytes")).expect("decodes"), payload);
    }
    let output = |data: &str| FromWorker::decode(&json!({ "type": "output", "id": "proc-1", "offset": 0, "stream": "stdout", "data": data }));
    assert!(output("not!valid*base64").is_none());
    assert!(matches!(output("aGkK"), Some(FromWorker::Output { data, .. }) if data == b"hi\n"));
    // What `Uint8Array.fromBase64` takes and refuses, as Bun 1.4.4 answers.
    let cases: &[(&str, Option<&[u8]>)] = &[
        ("aGkK", Some(b"hi\n")),
        ("aGk", Some(b"hi")),
        ("aGk=", Some(b"hi")),
        ("a Gk K", Some(b"hi\n")),
        ("aGkK\n", Some(b"hi\n")),
        ("aGl=", Some(b"hi")),
        ("aG==", Some(b"h")),
        ("aG", Some(b"h")),
        ("aG\t==", Some(b"h")),
        ("aG=\n=", Some(b"h")),
        ("", Some(b"")),
        ("a", None),
        ("aGk==", None),
        ("aG=k", None),
        ("aG=", None),
        ("aGkK=", None),
        ("aGkKa", None),
        ("aGkK====", None),
        ("=", None),
        ("==", None),
        ("aGkK-_", None),
        ("aGkK\u{a0}", None),
        ("aGkK\u{b}", None),
        ("not!valid*base64", None),
    ];
    for (text, expected) in cases {
        assert_eq!(decode_base64(text).as_deref(), *expected, "{text:?}");
    }
}
