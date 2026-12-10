//! What every artifact provider is run against (2.4.6 `core/test/lib/artifact-conformance.ts`, #66227). Each
//! provider's answer to each fixture is pinned in [`LOCAL`] and [`CONSOLE`], rather than read from its capabilities, so
//! a provider that over-promises fails.

use async_trait::async_trait;
use oc_core::artifact::{CreateInput, Error, Files, Info, Service, UpdateInput};
use serde_json::{Value, json};

pub const PNG: [u8; 12] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d];

fn server(version: u32) -> String {
    format!("export default {{ fetch: (request) => Response.json({{ url: request.url, version: {version} }}) }}")
}

fn text(files: &[(&str, &str)]) -> Files {
    files.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect()
}

fn app(manifest: Value, files: &[(&str, &str)]) -> Files {
    let mut out = vec![("artifact.json".to_string(), manifest.to_string().into_bytes())];
    out.extend(text(files));
    out
}

/// The fixtures, in upstream's order: name, files and entry.
pub fn fixtures() -> Vec<(&'static str, Files, Option<&'static str>)> {
    let mut binary = text(&[("index.html", "<img src='./logo.png'>")]);
    binary.push(("logo.png".into(), PNG.to_vec()));
    vec![
        ("markdown-doc", text(&[("index.md", "# Report\n\nAll good.")]), None),
        ("static-binary", binary, None),
        ("nested-entry", text(&[("docs/guide.html", "<h1>Guide</h1>")]), Some("docs/guide.html")),
        ("spa-index", app(json!({"assets": "dist", "spa": true}), &[("dist/index.html", "<div id='app'></div>"), ("src/main.ts", "")]), None),
        ("fetch-echo", app(json!({"server": "server.js"}), &[("server.js", &server(1))]), None),
        (
            "sqlite",
            app(
                json!({"server": "server.js", "bindings": [{"name": "DB", "kind": "sqlite", "migrations": ["migrations"]}]}),
                &[("server.js", &server(1)), ("migrations/0001_init.sql", "CREATE TABLE note (id integer PRIMARY KEY);")],
            ),
            None,
        ),
        ("blob", app(json!({"server": "server.js", "bindings": [{"name": "FILES", "kind": "blob"}]}), &[("server.js", &server(1))]), None),
        ("cron", app(json!({"server": "server.js", "crons": [{"schedule": "0 * * * *", "path": "/tasks/hourly"}]}), &[("server.js", &server(1))]), None),
    ]
}

/// The local provider's matrix: true where it accepts.
pub const LOCAL: [(&str, bool); 8] = [
    ("markdown-doc", true),
    ("static-binary", true),
    ("nested-entry", true),
    ("spa-index", false),
    ("fetch-echo", false),
    ("sqlite", false),
    ("blob", false),
    ("cron", false),
];

/// The Console provider's matrix.
pub const CONSOLE: [(&str, bool); 8] = [
    ("markdown-doc", true),
    ("static-binary", true),
    ("nested-entry", false),
    ("spa-index", false),
    ("fetch-echo", false),
    ("sqlite", false),
    ("blob", false),
    ("cron", false),
];

/// A provider under test.
#[async_trait]
pub trait Subject: Send + Sync {
    fn provider(&self) -> &str;
    /// What a reader of the artifact gets at `path`, relative to its URL, or `None` when the host serves nothing there.
    async fn fetch(&self, info: &Info, path: &str) -> Option<Vec<u8>>;
    /// How many requests the host has had, so a refusal can show it had none.
    fn calls(&self) -> usize;
}

fn with(files: &Files, path: &str, bytes: &[u8]) -> Files {
    let mut out = files.clone();
    match out.iter_mut().find(|(k, _)| k == path) {
        Some(slot) => slot.1 = bytes.to_vec(),
        None => out.push((path.to_string(), bytes.to_vec())),
    }
    out
}

/// Runs every fixture through create, fetch, update and delete, then checks a moved destination refuses changes.
pub async fn run(service: &Service<'_>, subject: &dyn Subject, matrix: &[(&str, bool)]) {
    let provider = subject.provider().to_string();
    for (name, files, entry) in fixtures() {
        let accept = matrix.iter().find(|(n, _)| *n == name).map(|(_, a)| *a).unwrap();
        let calls = subject.calls();
        let created = service
            .create(CreateInput { title: name.into(), provider: Some(provider.clone()), files: files.clone(), entry: entry.map(String::from), ..Default::default() })
            .await;
        if !accept {
            assert!(created.is_err(), "{provider} refuses {name}");
            assert_eq!(subject.calls(), calls, "{provider} sends nothing for {name}");
            let titles: Vec<String> = service.list(None, None).unwrap().into_iter().map(|i| i.title).collect();
            assert!(!titles.contains(&name.to_string()), "{titles:?}");
            continue;
        }
        let info = created.unwrap_or_else(|e| panic!("{provider} should accept {name}: {e}"));
        let declared: Value = files
            .iter()
            .find(|(k, _)| k == "artifact.json")
            .map(|(_, v)| serde_json::from_slice(v).unwrap())
            .unwrap_or(json!({}));
        assert!(declared.get("server").is_none(), "no provider here runs server code");
        let entry_path = match declared.get("assets").and_then(Value::as_str) {
            Some(assets) => format!("{assets}/{}", info.entry),
            None => info.entry.clone(),
        };
        let expected = files.iter().find(|(k, _)| *k == entry_path).map(|(_, v)| v.clone()).unwrap_or_default();
        assert_eq!(subject.fetch(&info, &info.entry).await, Some(expected), "{provider} {name}");
        if name == "static-binary" {
            assert_eq!(subject.fetch(&info, "logo.png").await, Some(PNG.to_vec()));
            assert_eq!(service.get(&info.id).await.unwrap()["omitted"], json!({ "logo.png": PNG.len() }));
        }
        let updated = service
            .update(&info.id, UpdateInput { files: with(&files, &entry_path, b"<p>v2</p>"), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(updated.url, info.url);
        assert_eq!(subject.fetch(&updated, &updated.entry).await, Some(b"<p>v2</p>".to_vec()));
        service.remove(&info.id).await.unwrap();
        assert_eq!(subject.fetch(&info, &info.entry).await, None);
    }

    let pinned = service
        .create(CreateInput { title: "Pinned".into(), provider: Some(provider.clone()), files: fixtures()[0].1.clone(), ..Default::default() })
        .await
        .unwrap();
    service.app.db.artifact_set_destination(&pinned.id, Some("elsewhere")).unwrap();
    let calls = subject.calls();
    let moved = service.update(&pinned.id, UpdateInput { files: text(&[("index.md", "# Moved")]), ..Default::default() }).await;
    assert!(matches!(moved, Err(Error::Invalid { .. })), "{moved:?}");
    let removed = service.remove(&pinned.id).await;
    assert!(matches!(removed, Err(Error::Invalid { .. })), "{removed:?}");
    assert_eq!(subject.calls(), calls);
    assert_eq!(service.info(&pinned.id).unwrap().id, pinned.id);
}
