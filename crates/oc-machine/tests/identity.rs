//! Identity and join strings (2.4.5 `core/test/machine-join.test.ts`).

use oc_machine::identity::{self, Identity};
use oc_machine::join::{self, InviteReach, Join};
use serde_json::{Value, json};

#[test]
fn join_strings_round_trip_and_refuse_what_the_worker_would() {
    let value = Join { home: [1; 32], secret: [2; 32], expires: 123, reach: vec![InviteReach::Url("http://a".into()), InviteReach::Iroh] };
    let text = join::encode(&value);
    assert!(text.starts_with("ocjoin_"));
    assert_eq!(join::decode(&text), Some(value.clone()));
    assert_eq!(join::decode(&text.replacen("ocjoin_", "ocjoim_", 1)), None);
    assert_eq!(join::decode(&format!("{text}{}", "A".repeat(4097))), None);
    assert_eq!(join::encoded_length(&value.reach, 123), text.len());
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let wire = |v: Value| format!("ocjoin_{}", b64.encode(v.to_string()));
    let key = b64.encode([1u8; 32]);
    assert!(join::decode(&wire(json!({ "v": 2, "home": key, "secret": key, "expires": 1, "reach": [] }))).is_none());
    assert!(join::decode(&wire(json!({ "v": 1, "home": b64.encode([1u8; 31]), "secret": key, "expires": 1, "reach": [] }))).is_none());
    assert!(join::decode(&wire(json!({ "v": 1, "home": key, "secret": key, "expires": -1, "reach": [] }))).is_none());
    let kept = join::decode(&wire(json!({ "v": 1, "home": key, "secret": key, "expires": 1, "reach": [{ "type": "carrier-pigeon" }, { "type": "url", "url": "http://b" }] }))).unwrap();
    assert_eq!(kept.reach, vec![InviteReach::Url("http://b".into())]);
}

#[test]
fn the_home_key_is_made_once_kept_and_refused_when_others_can_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = Identity::new(dir.path()).public_key().unwrap();
    assert_eq!(Identity::new(dir.path()).public_key().unwrap(), first);
    let file = dir.path().join("machine").join("home-key");
    let signature = Identity::new(dir.path()).sign(b"hi").unwrap();
    assert!(identity::verify(&first, b"hi", &signature));
    assert!(!identity::verify(&first[..31], b"hi", &signature));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = Identity::new(dir.path()).public_key().unwrap_err().to_string();
        assert!(error.contains("its mode 644 lets other users read it"), "{error}");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(&file, [1u8; 5]).unwrap();
    let error = Identity::new(dir.path()).public_key().unwrap_err().to_string();
    assert!(error.contains("expected a 32-byte key, found 5 bytes") && error.ends_with("so it is never replaced."), "{error}");
}

/// 2.6.4 `kv.test.ts` "treats invalid JSON as a miss without replacing a damaged machine key" (#70271): a KV home key
/// is made only when the row is absent; a damaged one is refused and left as it was.
#[test]
fn a_kv_home_key_is_made_only_when_absent_and_a_damaged_one_is_kept() {
    let db = oc_storage::Database::memory().unwrap();
    db.with(|c| c.execute("INSERT INTO kv VALUES ('machine.home-key', '{', 0, 0)", [])).unwrap();
    assert_eq!(db.kv_get(identity::KV_KEY).unwrap(), None);
    let error = Identity::kv(db.clone()).public_key().unwrap_err().to_string();
    assert!(error.contains("machine.home-key: stored home key is not a string"), "{error}");
    let raw = |db: &oc_storage::Database| -> String {
        db.with(|c| c.query_row("SELECT value FROM kv WHERE key = 'machine.home-key'", [], |r| r.get(0))).unwrap()
    };
    assert_eq!(raw(&db), "{");

    // Not a string, not base64url, the wrong length, or not the exact round trip: refused, never replaced.
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let padded = format!("{}=", b64.encode([3u8; 32]));
    for (value, reason) in [
        (json!(7), "stored home key is not a string"),
        (json!("not base64url!"), "expected a 32-byte base64url key"),
        (json!(b64.encode([1u8; 31])), "expected a 32-byte base64url key"),
        (json!(padded), "expected a 32-byte base64url key"),
    ] {
        db.kv_set(identity::KV_KEY, &value).unwrap();
        let error = Identity::kv(db.clone()).public_key().unwrap_err().to_string();
        assert!(error.contains(reason) && error.ends_with("so it is never replaced."), "{value}: {error}");
        assert_eq!(db.kv_get(identity::KV_KEY).unwrap(), Some(value));
    }

    // An absent key is made once and kept.
    db.kv_remove(identity::KV_KEY).unwrap();
    let first = Identity::kv(db.clone()).public_key().unwrap();
    let stored = db.kv_get(identity::KV_KEY).unwrap().unwrap();
    assert_eq!(b64.decode(stored.as_str().unwrap()).unwrap().len(), 32);
    assert_eq!(Identity::kv(db.clone()).public_key().unwrap(), first);
    let seeded = oc_storage::Database::memory().unwrap();
    seeded.kv_set(identity::KV_KEY, &json!(b64.encode([9u8; 32]))).unwrap();
    assert_eq!(Identity::kv(seeded).public_key().unwrap(), identity::Key::from_seed(&[9u8; 32]).public);
}
