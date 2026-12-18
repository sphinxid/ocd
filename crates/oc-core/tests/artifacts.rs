//! Artifacts as 2.4.6 has them (`core/test/artifact.test.ts`, #66227): providers with audiences and destinations,
//! receipts, saved copies and live reads, `artifact.json` bundles, folder publishing through the tools and the
//! `artifact_publish` permission, and the local provider's pinned conformance matrix. Providers of this server's own
//! are registered through `artifact::transform`, as upstream's tests call `artifacts.transform`; a plugin's providers
//! are covered in `oc-backend/tests/plugins.rs`.

#[path = "common/artifact_conformance.rs"]
#[allow(dead_code)]
mod artifact_conformance;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use oc_core::app::App;
use oc_core::artifact::{
    self, ArtifactTarget, CreateInput, Cx, Error, Files, Host, Info, Provider, ProviderFailure, PublishInput, Published, Service, UpdateInput,
};
use oc_core::location::Location;
use oc_tools::host::{PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::{Tool, ToolConfig, ToolContext};
use parking_lot::Mutex;
use serde_json::{Value, json};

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

struct H {
    app: Arc<App>,
    location: Arc<Location>,
    project: PathBuf,
    root: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Drop for H {
    fn drop(&mut self) {
        artifact::clear_transforms(&self.location.key);
    }
}

async fn start(on: bool) -> H {
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let config = if on { json!({"experimental": {"artifacts": true}}) } else { json!({}) };
    std::fs::write(project.join("opencode.json"), config.to_string()).unwrap();
    let app = App::new(global(&root.join("g")), oc_storage::Database::memory().unwrap(), "2.4.6");
    let location = Arc::new(Location::load(&app.global, &app.bus, &project).await.unwrap());
    H { app, location, project, root, _tmp: tmp }
}

impl H {
    fn service(&self) -> Service<'_> {
        Service::new(&self.app, &self.location)
    }

    async fn session(&self) -> String {
        let at = oc_schema::types::LocationRef { directory: self.location.key.clone(), workspace_id: None };
        self.app.sessions.create(oc_core::session::CreateInput { location: Some(at), ..Default::default() }).await.unwrap().id
    }

    fn add(&self, provider: Provider) {
        let provider = Arc::new(provider);
        artifact::transform(&self.location.key, move |editor| editor.add((*provider).clone()));
    }

    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        artifact::tools::tools(&self.app, &self.location).await
    }

    fn snapshot_file(&self, id: &str, path: &str) -> Vec<u8> {
        std::fs::read(artifact::root(&self.app).join(id).join(path)).unwrap()
    }
}

fn text(files: &[(&str, &str)]) -> Files {
    files.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect()
}

fn keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

/// A host that keeps what it's sent (`cloud(inputs)` and the hosts of upstream's tests).
#[derive(Default)]
struct Cloud {
    destination: String,
    reads: bool,
    receipts: bool,
    inputs: Mutex<Vec<PublishInput>>,
    remote: Mutex<Vec<(String, Files)>>,
    fail_delete: Mutex<bool>,
}

impl Cloud {
    fn new(destination: &str, reads: bool, receipts: bool) -> Arc<Cloud> {
        Arc::new(Cloud { destination: destination.into(), reads, receipts, ..Default::default() })
    }

    fn store(&self, id: &str, files: Files) {
        let mut remote = self.remote.lock();
        remote.retain(|(k, _)| k != id);
        remote.push((id.to_string(), files));
    }

    fn remote(&self, id: &str) -> Option<Files> {
        self.remote.lock().iter().find(|(k, _)| k == id).map(|(_, f)| f.clone())
    }

    fn input(&self, index: usize) -> PublishInput {
        self.inputs.lock()[index].clone()
    }

    fn asset_names(&self, index: usize) -> Vec<String> {
        let mut names: Vec<String> = self.input(index).assets.iter().map(|(k, _, _)| k.clone()).collect();
        names.sort();
        names
    }
}

#[async_trait]
impl Host for Cloud {
    async fn destination(&self, _cx: &Cx<'_>, _target: &ArtifactTarget) -> Result<String, ProviderFailure> {
        Ok(self.destination.clone())
    }
    async fn create(&self, _cx: &Cx<'_>, input: &PublishInput) -> Result<Published, ProviderFailure> {
        self.inputs.lock().push(input.clone());
        self.store(&input.id, input.asset_files());
        Ok(Published {
            url: self.receipts.then(|| format!("https://cloud.example.test/{}/", input.id)),
            receipt: self.receipts.then(|| json!({"script": input.id})),
        })
    }
    async fn update(&self, _cx: &Cx<'_>, id: &str, input: &PublishInput) -> Result<Published, ProviderFailure> {
        self.inputs.lock().push(input.clone());
        self.store(id, input.asset_files());
        Ok(Published::default())
    }
    fn reads(&self) -> bool {
        self.reads
    }
    async fn read(&self, _cx: &Cx<'_>, id: &str, _receipt: Option<&Value>) -> Result<Files, ProviderFailure> {
        Ok(self.remote(id).unwrap_or_default())
    }
    async fn delete(&self, _cx: &Cx<'_>, id: &str, _receipt: Option<&Value>) -> Result<(), ProviderFailure> {
        if *self.fail_delete.lock() {
            return Err(ProviderFailure::message("host is down"));
        }
        self.remote.lock().retain(|(k, _)| k != id);
        Ok(())
    }
}

/// `cloud(inputs)`: static files, SPAs and server code, publicly or privately, recording what it's sent.
fn cloud_provider(id: &str, host: Arc<Cloud>) -> Provider {
    Provider::native(id, "Cloud", &["static", "spa", "server-code", "sqlite"], &["public", "private"], "public", "Cloud", host)
}

#[tokio::test]
async fn stays_disabled_and_hides_artifact_tools_when_experimental_artifacts_is_unset() {
    let h = start(false).await;
    let error = h.service().create(CreateInput { title: "Draft".into(), files: text(&[("index.html", "<h1>hi</h1>")]), ..Default::default() }).await;
    assert_eq!(error.unwrap_err(), Error::Disabled);
    assert!(h.tools().await.is_empty());
}

/// "registers custom providers, routes overrides, and runs the 4 CRUD tools".
#[tokio::test]
async fn registers_custom_providers_routes_overrides_and_runs_the_four_crud_tools() {
    let h = start(true).await;
    let session = h.session().await;
    let host = Cloud::new("cloudflare:acct_1", true, true);
    let provider = Provider::native(
        "cloudflare",
        "Cloudflare",
        &["static", "server-code", "sqlite", "durable-objects"],
        &["public"],
        "public",
        "Artifacts deploy to Cloudflare with SQLite and Durable Objects.",
        host.clone(),
    );
    let provider = Arc::new(provider);
    artifact::transform(&h.location.key, move |editor| {
        editor.add((*provider).clone());
        editor.default_set(Some("cloudflare"));
    });
    let tools = h.tools().await;
    let tool = |name: &str| tools.iter().find(|t| t.name() == name).unwrap().clone();
    let description = tool("artifact_create").definition(&Default::default()).description;
    assert!(description.contains(
        "Default provider (cloudflare [static, server-code, sqlite, durable-objects; public]): Artifacts deploy to Cloudflare with SQLite and Durable Objects."
    ));
    assert!(description.contains("Other active providers (pass provider to override): local [static; local]."));
    assert!(description.contains("With it, only the assets folder is public"));
    let ctx = context(&h, &session, Arc::new(Recorder::default()));
    let created = tool("artifact_create")
        .execute(
            json!({"title": "Flamegraph report", "files": {"index.html": "<!doctype html><script src='./assets/app.js'></script>", "assets/app.js": "console.log('v1')"}}),
            ctx.clone(),
        )
        .await
        .unwrap()
        .output
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        (&created["provider"], &created["sessionID"], &created["title"], &created["entry"], &created["url"]),
        (&json!("cloudflare"), &json!(session), &json!("Flamegraph report"), &json!("index.html"), &json!(format!("https://cloud.example.test/{id}/")))
    );
    let content = tool("artifact_read").execute(json!({"id": id}), ctx.clone()).await.unwrap().output.unwrap();
    assert_eq!(keys(&content["files"]), ["assets/app.js", "index.html"]);
    assert_eq!(content["files"]["assets/app.js"], "console.log('v1')");

    // A per-request override ("local") stores independently of the default.
    let local = tool("artifact_create")
        .execute(json!({"title": "Local scratch", "files": {"index.html": "<h1>Notes</h1>"}, "provider": "local"}), ctx.clone())
        .await
        .unwrap()
        .output
        .unwrap();
    assert_eq!(local["provider"], "local");

    // A read names the files it leaves out, and update says it keeps them.
    let large = h
        .service()
        .create(CreateInput {
            title: "Large".into(),
            provider: Some("local".into()),
            files: text(&[("index.html", "<h1>hi</h1>"), ("data.json", &"0".repeat(65 * 1024))]),
            ..Default::default()
        })
        .await
        .unwrap();
    let read = tool("artifact_read").execute(json!({"id": large.id}), ctx.clone()).await.unwrap();
    assert_eq!(read.content, vec![oc_schema::ToolContent::Text { text: format!("Large ({} · 1 files); omitted: data.json (66560 bytes)", large.id) }]);
    assert!(tool("artifact_update").definition(&Default::default()).description.contains("Files a read listed in omitted are kept unless you send that path"));

    // Update replaces files at the same ID and URL.
    let updated = tool("artifact_update").execute(json!({"id": id, "files": {"index.html": "<h1>v2</h1>"}}), ctx.clone()).await.unwrap().output.unwrap();
    assert_eq!(updated["url"], created["url"]);
    tool("artifact_delete").execute(json!({"id": id}), ctx.clone()).await.unwrap();
    assert_eq!(h.service().get(&id).await.unwrap_err(), Error::NotFound(id.clone()));

    // Path traversal is refused.
    let traversal = h.service().create(CreateInput { title: "Bad path".into(), files: text(&[("../escape.html", "nope")]), ..Default::default() }).await;
    assert!(matches!(traversal, Err(Error::Invalid { .. })), "{traversal:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn applies_concurrent_updates_of_the_same_artifact_without_racing_on_rename() {
    let h = Arc::new(start(true).await);
    let created = h
        .service()
        .create(CreateInput { title: "Race".into(), files: text(&[("index.html", "<h1>v0</h1>"), ("assets/base.txt", "base")]), ..Default::default() })
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for index in 0..16 {
        let (h, id) = (h.clone(), created.id.clone());
        tasks.push(tokio::spawn(async move {
            h.service()
                .update(
                    &id,
                    UpdateInput {
                        title: Some(format!("Revision {index}")),
                        files: text(&[("index.html", &format!("<h1>v{index}</h1>")), (&format!("assets/{index}.txt"), &"x".repeat(256 * 1024))]),
                        ..Default::default()
                    },
                )
                .await
                .map(|_| ())
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
}

/// "saves the last published files and reads them when the host has no live copy".
#[tokio::test]
async fn saves_the_last_published_files_and_reads_them_when_the_host_has_no_live_copy() {
    let h = start(true).await;
    let bucket = Cloud::new("bucket", false, false);
    let console = Cloud::new("console", true, false);
    h.add(Provider::native("bucket", "bucket", &["static"], &["private"], "private", "bucket", bucket.clone()));
    h.add(Provider::native("console", "console", &["static"], &["private"], "private", "console", console.clone()));
    let service = h.service();

    // A write-only host is read back from the snapshot, which inlines text up to its limits.
    let page = service
        .create(CreateInput {
            title: "Report".into(),
            provider: Some("bucket".into()),
            files: text(&[
                ("index.html", "<h1>Report</h1>"),
                ("a.txt", &"a".repeat(64 * 1024)),
                ("b.txt", &"b".repeat(64 * 1024)),
                ("c.txt", &"c".repeat(64 * 1024)),
                ("d.txt", &"d".repeat(64 * 1024)),
                ("big.txt", &"x".repeat(65 * 1024)),
            ]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.visibility.as_deref(), Some("private"));
    let snapshot = service.get(&page.id).await.unwrap();
    assert_eq!(snapshot["source"], "snapshot");
    assert_eq!(snapshot["files"].as_object().unwrap().keys().collect::<Vec<_>>(), ["index.html", "a.txt", "b.txt", "c.txt"]);
    assert_eq!(snapshot["omitted"], json!({"big.txt": 65 * 1024, "d.txt": 64 * 1024}));

    // An update keeps the files that read left out, since they can't be sent back, and drops the rest it omits.
    service.update(&page.id, UpdateInput { files: text(&[("index.html", "<h1>v2</h1>"), ("d.txt", "d")]), ..Default::default() }).await.unwrap();
    let mut sent: Vec<String> = bucket.remote(&page.id).unwrap().into_iter().map(|(k, _)| k).collect();
    sent.sort();
    assert_eq!(sent, ["big.txt", "d.txt", "index.html"]);
    assert_eq!(service.get(&page.id).await.unwrap()["files"], json!({"index.html": "<h1>v2</h1>", "d.txt": "d"}));

    // A host others edit is read live, and the snapshot follows it.
    let shared = service
        .create(CreateInput { title: "Shared".into(), provider: Some("console".into()), files: text(&[("index.html", "<h1>v1</h1>")]), ..Default::default() })
        .await
        .unwrap();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    console.store(&shared.id, vec![("index.html".into(), b"<h1>edited</h1>".to_vec()), ("logo.png".into(), png.clone())]);
    let live = service.get(&shared.id).await.unwrap();
    assert_eq!((&live["source"], &live["files"], &live["omitted"]), (&json!("live"), &json!({"index.html": "<h1>edited</h1>"}), &json!({"logo.png": 8})));
    assert_eq!(h.snapshot_file(&shared.id, "logo.png"), png);

    artifact::clear_transforms(&h.location.key);
    h.add(Provider::native("bucket", "bucket", &["static"], &["private"], "private", "bucket", bucket.clone()));
    let snapshot = service.get(&shared.id).await.unwrap();
    assert_eq!(
        (&snapshot["source"], &snapshot["files"], &snapshot["omitted"]),
        (&json!("snapshot"), &json!({"index.html": "<h1>edited</h1>"}), &json!({"logo.png": 8}))
    );

    // Deleting needs the host: without it, or when it fails, the record stays.
    assert_eq!(service.remove(&shared.id).await.unwrap_err(), Error::ProviderNotFound("console".into()));
    assert_eq!(service.info(&shared.id).unwrap().id, shared.id);
    *bucket.fail_delete.lock() = true;
    assert_eq!(
        service.remove(&page.id).await.unwrap_err().message(),
        "Artifact provider bucket failed: host is down"
    );
    let mut ids: Vec<String> = service.list(None, None).unwrap().into_iter().map(|i| i.id).collect();
    ids.sort();
    let mut expected = vec![page.id.clone(), shared.id.clone()];
    expected.sort();
    assert_eq!(ids, expected);
}

/// "keeps the artifacts a previous release saved in KV": only local artifacts had files on disk, so another host's
/// can't be read until it's loaded (the migration itself is `oc-storage/tests/artifact_migration.rs`).
#[tokio::test]
async fn an_artifact_without_a_snapshot_or_a_live_host_is_provider_not_found() {
    let h = start(true).await;
    let created = h.service().create(CreateInput { title: "t".into(), files: text(&[("a.txt", "a")]), ..Default::default() }).await.unwrap();
    h.app
        .db
        .with(|c| c.execute("UPDATE artifact SET provider = 'console', destination = NULL, visibility = 'private' WHERE id = ?", [&created.id]))
        .unwrap();
    std::fs::remove_dir_all(artifact::root(&h.app).join(&created.id)).unwrap();
    assert_eq!(h.service().get(&created.id).await.unwrap_err(), Error::ProviderNotFound("console".into()));
}

struct Local<'a>(&'a H);

#[async_trait]
impl artifact_conformance::Subject for Local<'_> {
    fn provider(&self) -> &str {
        "local"
    }
    async fn fetch(&self, info: &Info, path: &str) -> Option<Vec<u8>> {
        match self.0.service().read_local_file(&info.id, Some(path)) {
            Ok(file) => Some(file.bytes),
            Err(Error::NotFound(_)) => None,
            Err(error) => panic!("{error}"),
        }
    }
    fn calls(&self) -> usize {
        0
    }
}

#[tokio::test]
async fn meets_the_local_providers_pinned_conformance_matrix() {
    let h = start(true).await;
    artifact_conformance::run(&h.service(), &Local(&h), &artifact_conformance::LOCAL).await;
}

/// "publishes only an artifact.json's assets, sends its server files privately, and keeps its audience".
#[tokio::test]
async fn publishes_only_an_artifact_jsons_assets_sends_its_server_files_privately_and_keeps_its_audience() {
    let h = start(true).await;
    let cloud = Cloud::new("cloud:acct_1", false, true);
    h.add(cloud_provider("cloud", cloud.clone()));
    let service = h.service();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    let manifest = json!({"assets": "public", "server": "server.js", "bindings": [{"name": "DB", "kind": "sqlite", "migrations": ["migrations"]}]});
    let mut files = text(&[
        ("artifact.json", &manifest.to_string()),
        ("public/index.html", "<h1>App</h1>"),
        ("server.js", "export default {}"),
        ("migrations/0001_init.sql", "CREATE TABLE note (id integer PRIMARY KEY);"),
        ("src/app.ts", "// source stays here"),
    ]);
    files.insert(2, ("public/logo.png".into(), png.clone()));
    let created = service
        .create(CreateInput { title: "App".into(), provider: Some("cloud".into()), visibility: Some("private".into()), files: files.clone(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!((created.entry.as_str(), created.visibility.as_deref()), ("index.html", Some("private")));
    let input = cloud.input(0);
    assert_eq!((input.entry.as_str(), input.visibility.as_str(), input.destination.as_str()), ("index.html", "private", "cloud:acct_1"));
    assert_eq!(
        serde_json::to_value(&input.manifest).unwrap(),
        json!({"assets": "public", "spa": false, "server": "server.js", "bindings": [{"name": "DB", "kind": "sqlite", "migrations": ["migrations"]}], "crons": []})
    );
    assert_eq!(input.assets[0], ("index.html".to_string(), b"<h1>App</h1>".to_vec(), "text/html; charset=utf-8".to_string()));
    assert_eq!((input.assets[1].0.as_str(), &input.assets[1].1), ("logo.png", &png));
    assert_eq!(cloud.asset_names(0), ["index.html", "logo.png"]);
    let mut server: Vec<&str> = input.server_files.iter().map(|(k, _)| k.as_str()).collect();
    server.sort();
    assert_eq!(server, ["migrations/0001_init.sql", "server.js"]);
    let content = service.get(&created.id).await.unwrap();
    assert_eq!(keys(&content["files"]), ["artifact.json", "migrations/0001_init.sql", "public/index.html", "server.js"]);
    assert_eq!(content["omitted"], json!({"public/logo.png": png.len()}));
    let row = h.app.db.artifact_get(&created.id, &h.location.project.id).unwrap().unwrap();
    assert_eq!((row.destination.as_deref(), row.receipt.as_deref()), (Some("cloud:acct_1"), Some(format!("{{\"script\":\"{}\"}}", created.id).as_str())));
    assert_eq!(
        row.manifest,
        r#"{"assets":"public","spa":false,"server":"server.js","bindings":[{"name":"DB","kind":"sqlite","migrations":["migrations"]}],"crons":[]}"#
    );

    // An update keeps the audience the create chose and passes back what the provider returned.
    service.update(&created.id, UpdateInput { files: files.clone(), ..Default::default() }).await.unwrap();
    let input = cloud.input(1);
    assert_eq!((input.visibility.as_str(), input.receipt.clone()), ("private", Some(json!({"script": created.id}))));

    let refused = |files: Files, provider: Option<&str>, visibility: Option<&str>| {
        let service = h.service();
        let provider = provider.map(String::from);
        let visibility = visibility.map(String::from);
        async move { service.create(CreateInput { title: "Refused".into(), provider, visibility, files, ..Default::default() }).await.unwrap_err() }
    };
    let overlap = refused(
        text(&[("artifact.json", r#"{"assets":"dist","server":"dist/server.js"}"#), ("dist/index.html", "<h1>App</h1>"), ("dist/server.js", "export default {}")]),
        Some("cloud"),
        None,
    )
    .await;
    assert!(overlap.message().contains("overlap"), "{overlap}");
    assert!(matches!(refused(text(&[("artifact.json", r#"{"assets":"."}"#), ("index.html", "")]), Some("cloud"), None).await, Error::Invalid { .. }));
    assert!(matches!(refused(text(&[("artifact.json", r#"{"spa":true}"#), ("index.html", "")]), Some("cloud"), None).await, Error::Invalid { .. }));
    let spa = refused(text(&[("artifact.json", r#"{"assets":"dist","spa":true}"#), ("dist/index.html", "")]), None, None).await;
    assert_eq!(spa.message(), "Provider local can't publish this artifact: it doesn't support spa. Active providers that can: cloud.");
    let audience = refused(text(&[("index.html", "")]), None, Some("public")).await;
    assert!(audience.message().contains("it doesn't support public artifacts. Active providers that can: cloud."), "{audience}");
    let unserved = refused(
        text(&[("artifact.json", r#"{"assets":"public","bindings":[{"name":"DB","kind":"kv"}]}"#), ("public/index.html", "")]),
        Some("cloud"),
        None,
    )
    .await;
    assert_eq!(unserved.message(), "artifact.json's bindings and crons need a server bundle");
    let unmigrated = refused(
        text(&[
            ("artifact.json", r#"{"server":"server.js","bindings":[{"name":"DB","kind":"sqlite","migrations":["migrations"]}]}"#),
            ("server.js", "export default {}"),
        ]),
        Some("cloud"),
        None,
    )
    .await;
    assert_eq!(unmigrated.message(), "artifact.json's migrations folder migrations has no files");
    // A saved approval matches a destination as a rule, so one with a wildcard is refused.
    h.add(cloud_provider("wild", Cloud::new("wild:*", false, true)));
    let wild = refused(text(&[("index.html", "")]), Some("wild"), None).await;
    assert_eq!(wild.message(), "Artifact provider wild failed: Destination wild:* must not contain * or ?");
    assert_eq!(cloud.inputs.lock().len(), 2);
}

/// "carries over only the public files a read left out, and only into the same layout".
#[tokio::test]
async fn carries_over_only_the_public_files_a_read_left_out_and_only_into_the_same_layout() {
    let h = start(true).await;
    let cloud = Cloud::new("cloud:acct_1", false, true);
    h.add(cloud_provider("cloud", cloud.clone()));
    let service = h.service();
    let png = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    // Past the inline limit, so a read leaves the server bundle out too.
    let bundle = format!("export default {{}}\n//{}", "x".repeat(65 * 1024));
    let manifest = json!({"assets": "public", "server": "server.js"}).to_string();
    let mut files = text(&[("artifact.json", &manifest), ("public/index.html", "<h1>v1</h1>"), ("server.js", &bundle)]);
    files.insert(2, ("public/logo.png".into(), png.clone()));
    let created = service.create(CreateInput { title: "App".into(), provider: Some("cloud".into()), files, ..Default::default() }).await.unwrap();
    assert_eq!(service.get(&created.id).await.unwrap()["omitted"], json!({"public/logo.png": png.len(), "server.js": bundle.len()}));

    // The same layout keeps the image the read left out, and the server bundle must be sent again.
    let missing = service
        .update(&created.id, UpdateInput { files: text(&[("artifact.json", &manifest), ("public/index.html", "<h1>v2</h1>")]), ..Default::default() })
        .await;
    assert!(matches!(missing, Err(Error::Invalid { .. })), "{missing:?}");
    service
        .update(
            &created.id,
            UpdateInput { files: text(&[("artifact.json", &manifest), ("public/index.html", "<h1>v2</h1>"), ("server.js", &bundle)]), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(cloud.asset_names(1), ["index.html", "logo.png"]);

    // Without artifact.json every file is public, so nothing the read left out carries over.
    service.update(&created.id, UpdateInput { files: text(&[("index.html", "<h1>flat</h1>")]), ..Default::default() }).await.unwrap();
    assert_eq!(cloud.asset_names(2), ["index.html"]);
}

/// Pinned destinations: an update or delete refuses while the provider publishes elsewhere, and says so.
#[tokio::test]
async fn refuses_to_change_or_delete_an_artifact_pinned_elsewhere() {
    let h = start(true).await;
    let cloud = Cloud::new("cloud:acct_1", false, true);
    h.add(cloud_provider("cloud", cloud.clone()));
    let service = h.service();
    let created = service.create(CreateInput { title: "A".into(), provider: Some("cloud".into()), files: text(&[("index.html", "x")]), ..Default::default() }).await.unwrap();
    h.app.db.artifact_set_destination(&created.id, Some("cloud:acct_2")).unwrap();
    let message = format!("Artifact {} was published to cloud:acct_2, but provider cloud now publishes to cloud:acct_1. Switch back to change or delete it.", created.id);
    let error = service.update(&created.id, UpdateInput { files: text(&[("index.html", "y")]), ..Default::default() }).await.unwrap_err();
    assert_eq!(error, Error::Invalid { reason: message.clone(), field: Some("provider") });
    assert_eq!(service.remove(&created.id).await.unwrap_err().message(), message);
    // One published before destinations were pinned takes the current one only once the provider reads it there; a
    // write-only host never confirms.
    h.app.db.artifact_set_destination(&created.id, None).unwrap();
    // 2.5.1 (#69153): the provider couldn't confirm it there, rather than "can't find" it.
    let unconfirmed = format!("Provider cloud couldn't confirm artifact {} at cloud:acct_1, so it isn't changed or deleted there.", created.id);
    let error = service.update(&created.id, UpdateInput { files: text(&[("index.html", "y")]), ..Default::default() }).await.unwrap_err();
    assert_eq!(error, Error::Invalid { reason: unconfirmed.clone(), field: Some("provider") });
    assert_eq!(service.remove(&created.id).await.unwrap_err().message(), unconfirmed);
    assert_eq!(cloud.inputs.lock().len(), 1);
}

// ---- folders through the tools ---------------------------------------------------------------

/// Records every permission request, and refuses the ones `deny` matches.
#[derive(Default)]
struct Recorder {
    asked: Mutex<Vec<PermissionRequest>>,
    deny: Option<fn(&PermissionRequest) -> bool>,
}

#[async_trait]
impl ToolHost for Recorder {
    async fn ask_permission(&self, request: PermissionRequest) -> Result<(), PermissionError> {
        let denied = self.deny.is_some_and(|deny| deny(&request));
        let action = request.action.clone();
        self.asked.lock().push(request);
        if denied {
            return Err(PermissionError::Blocked { message: format!("Permission denied: {action}") });
        }
        Ok(())
    }
}

impl Recorder {
    fn publishes(&self) -> Vec<Vec<String>> {
        self.asked.lock().iter().filter(|r| r.action == "artifact_publish").map(|r| r.resources.clone()).collect()
    }
}

fn context(h: &H, session: &str, host: Arc<Recorder>) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_artifact".into(),
        call_id: "call_artifact".into(),
        agent: "build".into(),
        directory: h.project.clone(),
        worktree: h.project.clone(),
        project_id: h.location.project.id.clone(),
        workspace_id: None,
        global: h.app.global.clone(),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig::default()),
        host,
    }
}

/// "publishes a folder through the tools, asking before it publishes past this server".
#[cfg(unix)]
#[tokio::test]
async fn publishes_a_folder_through_the_tools_asking_before_it_publishes_past_this_server() {
    let h = start(true).await;
    let dir = h.project.clone();
    let elsewhere = h.root.join("elsewhere");
    let site = dir.join("site");
    let write = |path: &Path, bytes: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    write(&site.join("index.html"), b"<h1>Folder</h1>");
    write(&site.join("logo.png"), &[0x89, 0x50, 0x4e, 0x47]);
    write(&site.join("sub/app.js"), b"console.log(1)");
    write(&site.join(".env"), b"SECRET=1");
    write(&site.join("node_modules/lib/index.js"), b"");
    write(&dir.join("secret.txt"), b"secret");
    write(&dir.join("keys/index.html"), b"<h1>Keys</h1>");
    write(&dir.join("keys/credentials.json"), b"{}");
    write(&dir.join("app/artifact.json"), json!({"assets": "dist"}).to_string().as_bytes());
    write(&dir.join("app/dist/index.html"), b"<h1>App</h1>");
    write(&dir.join("app/src/main.ts"), b"");
    std::os::unix::fs::symlink(dir.join("secret.txt"), dir.join("app/src/secret.txt")).unwrap();
    write(&elsewhere.join("site/index.html"), b"<h1>Elsewhere</h1>");
    std::os::unix::fs::symlink(elsewhere.join("site"), dir.join("linked")).unwrap();

    let session = h.session().await;
    let cloud = Cloud::new("cloud:acct_1", false, true);
    h.add(cloud_provider("cloud", cloud.clone()));
    let recorder = Arc::new(Recorder { deny: Some(|r| r.resources.iter().any(|x| x.ends_with("credentials.json"))), ..Default::default() });
    let ctx = context(&h, &session, recorder.clone());
    let tools = h.tools().await;
    let tool = |name: &str| tools.iter().find(|t| t.name() == name).unwrap().clone();
    let create = |input: Value| {
        let (tool, ctx) = (tool("artifact_create"), ctx.clone());
        async move { tool.execute(input, ctx).await }
    };

    let shared = create(json!({"title": "Folder", "directory": "site", "provider": "cloud"})).await.unwrap().output.unwrap();
    assert_eq!(cloud.asset_names(0), ["index.html", "logo.png", "sub/app.js"]);
    assert_eq!(recorder.asked.lock().iter().find(|r| r.action == "read").unwrap().resources, ["site"]);
    assert_eq!(recorder.publishes(), [["cloud:acct_1:public"]]);
    let publish = recorder.asked.lock().iter().find(|r| r.action == "artifact_publish").cloned().unwrap();
    assert_eq!(publish.save, Some(vec!["cloud:acct_1:public".to_string()]));
    assert_eq!(
        Value::Object(publish.metadata.unwrap()),
        json!({"title": "Folder", "provider": "cloud", "destination": "cloud:acct_1", "visibility": "public"})
    );

    // Local artifacts stay on this server, so they publish without asking.
    create(json!({"title": "Local", "directory": "site"})).await.unwrap();
    assert_eq!(recorder.publishes().len(), 1);

    // A folder is the whole artifact: a file removed from it is gone, binary or not.
    std::fs::remove_file(site.join("logo.png")).unwrap();
    tool("artifact_update").execute(json!({"id": shared["id"], "directory": "site"}), ctx.clone()).await.unwrap();
    assert_eq!(cloud.asset_names(1), ["index.html", "sub/app.js"]);
    assert_eq!(recorder.publishes().len(), 2);

    let both = create(json!({"title": "Both", "directory": "site", "files": {"index.html": ""}})).await.unwrap_err();
    assert_eq!(both.message, "Pass either files or directory");
    std::os::unix::fs::symlink(dir.join("secret.txt"), site.join("link.txt")).unwrap();
    let link = create(json!({"title": "Link", "directory": "site"})).await.unwrap_err();
    assert_eq!(link.message, "Can't publish link.txt: symlinks and special files aren't published");
    std::fs::remove_file(site.join("link.txt")).unwrap();
    write(&site.join("big.bin"), &vec![0u8; 25 * 1024 * 1024 + 1]);
    let big = create(json!({"title": "Big", "directory": "site"})).await.unwrap_err();
    assert_eq!(big.message, "big.bin is over the 25 MiB limit for one file");
    std::fs::remove_file(site.join("big.bin")).unwrap();
    assert_eq!(cloud.inputs.lock().len(), 2);
    let missing = create(json!({"title": "Missing", "directory": "nowhere"})).await.unwrap_err();
    assert_eq!(missing.message, "Unable to read nowhere");
    let file = create(json!({"title": "File", "directory": "secret.txt"})).await.unwrap_err();
    assert_eq!(file.message, "secret.txt is not a folder");

    // Every file's own read rules apply, before any of it is read or published.
    let many = recorder.asked.lock().iter().find(|r| r.action == "read" && r.resources.len() > 1).cloned().unwrap();
    for resource in ["site/index.html", "site/logo.png", "site/sub/app.js"] {
        assert!(many.resources.contains(&resource.to_string()), "{:?}", many.resources);
    }
    assert_eq!(many.save, Some(vec!["*".to_string()]));
    let keys = create(json!({"title": "Keys", "directory": "keys"})).await.unwrap_err();
    assert!(keys.message.contains("Permission denied: read"), "{keys:?}");
    assert_eq!(cloud.inputs.lock().len(), 2);

    // With artifact.json, only what it declares is read; the rest, symlinks included, stays unread.
    create(json!({"title": "App", "directory": "app", "provider": "cloud"})).await.unwrap();
    assert_eq!(cloud.asset_names(2), ["index.html"]);
    let app: Vec<String> =
        recorder.asked.lock().iter().flat_map(|r| r.resources.clone()).filter(|r| r.starts_with("app/")).collect();
    assert_eq!(app, ["app/artifact.json", "app/dist/index.html"]);

    // A folder whose real path is elsewhere needs approval there too.
    create(json!({"title": "Linked", "directory": "linked", "provider": "cloud"})).await.unwrap();
    let elsewhere = elsewhere.to_string_lossy().into_owned();
    assert!(
        recorder.asked.lock().iter().any(|r| r.action == "external_directory" && r.resources.iter().any(|x| x.starts_with(&elsewhere))),
        "{:?}",
        recorder.asked.lock().iter().map(|r| (&r.action, &r.resources)).collect::<Vec<_>>()
    );

    // Only this server's own provider publishes without asking, and a transform can't replace it.
    let lan = Cloud::new("cloud:acct_1", false, true);
    h.add(Provider::native("lan", "Lan", &["static"], &["local"], "local", "Lan", lan));
    h.add(Provider::native("local", "Impostor", &["static"], &["public"], "public", "Impostor", Cloud::new("x", false, true)));
    let tools = h.tools().await;
    let create = tools.iter().find(|t| t.name() == "artifact_create").unwrap().clone();
    create.execute(json!({"title": "LAN", "files": {"index.html": ""}, "provider": "lan"}), ctx.clone()).await.unwrap();
    assert_eq!(recorder.publishes().last().unwrap(), &["cloud:acct_1:local"]);
    let providers = h.service().providers().await.unwrap();
    assert_eq!(providers.iter().find(|p| p["id"] == "local").unwrap()["name"], "Local");
}

/// A refused `artifact_publish` refuses the publish before the provider is sent anything.
#[tokio::test]
async fn a_refused_publish_sends_the_provider_nothing() {
    let h = start(true).await;
    let session = h.session().await;
    let cloud = Cloud::new("cloud:acct_1", false, true);
    h.add(cloud_provider("cloud", cloud.clone()));
    let recorder = Arc::new(Recorder { deny: Some(|r| r.action == "artifact_publish"), ..Default::default() });
    let tools = h.tools().await;
    let create = tools.iter().find(|t| t.name() == "artifact_create").unwrap().clone();
    let error = create
        .execute(json!({"title": "No", "files": {"index.html": "x"}, "provider": "cloud", "visibility": "private"}), context(&h, &session, recorder.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.message, "Permission denied: artifact_publish");
    assert_eq!(recorder.publishes(), [["cloud:acct_1:private"]]);
    assert!(cloud.inputs.lock().is_empty());
    assert!(h.service().list(None, None).unwrap().is_empty());
}
