//! The models.dev plugin's catalog view (2.5.1 `plugin/models-dev.ts`): the location's `model_speeds` and
//! `model_promotions` flags pick the list a catalog is built from, and a flag change rebuilds it from the other view
//! (upstream re-applies the catalog on `flags.changes()` for either key). `model_speeds` is opt-in only, so
//! `all_flags` turns on promotions alone. The catalog comes from a file (`OPENCODE_MODELS_PATH`), never from
//! models.dev.

use std::sync::Arc;

use oc_config::schema::{Entry, Info};
use serde_json::{Value, json};

fn catalog() -> Value {
    let base = json!({
        "type": "chat", "release_date": "2026-01-01", "modalities": {"input": ["text"], "output": ["text"]},
        "limit": {"context": 128000, "output": 8192},
        "api": {"responses": {"base_url": "https://acme.invalid/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/responses"}}}
    });
    let caps = json!({"tools": {"supported": true}, "reasoning": {"supported": false}, "temperature": true});
    let model = |id: &str, name: &str, extra: Value| {
        let mut m = base.clone();
        let o = m.as_object_mut().unwrap();
        o.insert("id".into(), json!(id));
        o.insert("name".into(), json!(name));
        o.insert("capabilities".into(), caps.clone());
        for (k, v) in extra.as_object().unwrap() {
            o.insert(k.clone(), v.clone());
        }
        m
    };
    json!({
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
            "acme-1": model("acme-1", "Acme One", json!({
                "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "temperature": true,
                                 "service_tier": ["priority", "flex"]},
                "cost": {"text": {"input": {"price": 2}, "output": {"price": 10}},
                         "multipliers": [
                            {"when": {"date": {"lt": "2999-01-01"}}, "factor": 0.5},
                            {"when": {"service_tier": {"equals": "flex"}}, "factor": 0.5},
                            {"when": {"service_tier": {"equals": "priority"}}, "factor": 2}]}
            })),
            "acme-3": model("acme-3", "Acme Three", json!({
                "cost": {"text": {"input": {"price": 1}, "output": {"price": 4}},
                         "multipliers": [{"when": {"date": {"lte": "2998-12-31"}}, "factor": 0}]}
            })),
        }}
    })
}

fn entries(experimental: Value) -> Vec<Entry> {
    let info = Info::from_value(&json!({ "experimental": experimental })).expect("config document");
    vec![Entry::document(None, info)]
}

/// The `acme` models as `/api/model` lists them: ID, enabled, and `experimental` when there is one.
fn acme(catalog: &oc_ai::catalog::Catalog) -> Vec<(String, bool, Value)> {
    let record = catalog.record("acme").expect("acme is listed");
    record
        .models
        .values()
        .map(|m| (m.id.clone(), m.enabled, serde_json::to_value(&m.experimental).unwrap()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_flags_pick_the_catalog_view_and_a_change_rebuilds_it() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("models.json");
    std::fs::write(&file, catalog().to_string()).unwrap();
    // SAFETY: this test binary runs only this test, set up before any thread reads the environment.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        std::env::set_var("OPENCODE_MODELS_PATH", &file);
        std::env::set_var("ACME_API_KEY", "test");
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let db = oc_storage::Database::memory().unwrap();
    let bus = oc_core::bus::Bus::new(db.clone());
    let models = Arc::new(oc_core::models::Models::new(db, bus, "latest", "1.2.3"));
    let key = Some("/loc");

    // Both flags off (a release): the models as listed, no speeds, no promotions.
    let off = models.catalog_at(&entries(json!({})), key).await.unwrap();
    assert_eq!(
        acme(&off),
        [("acme-1".to_string(), true, Value::Null), ("acme-3".to_string(), true, Value::Null)]
    );
    assert_eq!(models.catalog_builds(key), 1);

    // `model_promotions` on: what models.dev charges against the usual price, and until when.
    let promotions = models.catalog_at(&entries(json!({"model_promotions": true})), key).await.unwrap();
    assert_eq!(
        acme(&promotions),
        [
            ("acme-1".to_string(), true, json!({"promotion": {"factor": 0.5, "until": "2999-01-01"}})),
            ("acme-3".to_string(), true, json!({"promotion": {"factor": 0, "until": "2999-01-01"}})),
        ]
    );
    assert_eq!(models.catalog_builds(key), 2, "a flag change rebuilds the catalog");
    // The price stays the usual one: the promotion only says what models.dev charges against it.
    assert_eq!(promotions.model("acme", "acme-1").unwrap().cost[0].input, 2.0);

    // `all_flags` turns on promotions but not speeds, which are opt-in only.
    let all = models.catalog_at(&entries(json!({"all_flags": true, "machines": false})), key).await.unwrap();
    assert_eq!(acme(&all), acme(&promotions));

    // `model_speeds` named: each service tier is a model of its own, marked as a speed of its model.
    let speeds = models.catalog_at(&entries(json!({"model_speeds": true})), key).await.unwrap();
    let speed = |id: &str, faster: bool| json!({"speed": {"base": "acme-1", "id": id, "faster": faster}});
    let mut listed = acme(&speeds);
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        listed,
        [
            ("acme-1".to_string(), true, Value::Null),
            ("acme-1-fast".to_string(), true, speed("fast", true)),
            ("acme-1-flex".to_string(), true, speed("flex", false)),
            ("acme-3".to_string(), true, Value::Null),
        ]
    );
    // A speed is priced by its tier and asks for it with the request.
    let fast = speeds.model("acme", "acme-1-fast").unwrap();
    assert_eq!(fast.cost[0].input, 4.0);
    assert_eq!(fast.settings.as_ref().and_then(|s| s.get("serviceTier")), Some(&json!("priority")));
    assert!(speeds.available_models().iter().any(|m| m.id == "acme-1-fast"));

    // Disabling the model takes its speeds with it.
    let mut disabled = entries(json!({"model_speeds": true}));
    disabled.push(Entry::document(
        None,
        Info::from_value(&json!({"providers": {"acme": {"models": {"acme-1": {"disabled": true}}}}})).unwrap(),
    ));
    let without = models.catalog_at(&disabled, key).await.unwrap();
    let enabled = |id: &str| without.model("acme", id).map(|m| m.enabled);
    assert_eq!((enabled("acme-1"), enabled("acme-1-fast"), enabled("acme-1-flex")), (Some(false), Some(false), Some(false)));

    // Turning the flags off again serves the first view, and the same entries reuse the rebuilt catalog.
    let builds = models.catalog_builds(key);
    let again = models.catalog_at(&entries(json!({})), key).await.unwrap();
    assert_eq!(acme(&again), acme(&off));
    assert_eq!(models.catalog_builds(key), builds + 1);
    let reused = models.catalog_at(&entries(json!({})), key).await.unwrap();
    assert!(reused.ptr_eq(&again));
}
