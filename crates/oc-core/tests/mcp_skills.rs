//! `opencode.mcp.skill` (`packages/core/test/mcp/skills.test.ts`; on in every build since 2.6.4 dropped the
//! `mcp_skills` flag): skills a stand-in MCP server on 127.0.0.1 lists or confirms, named `<server>:<skill>`, loaded
//! on demand and checked against what was listed.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use indexmap::IndexMap;
use oc_core::mcp_skills::{self, LoadReason, McpSkills, ReadError};
use oc_mcp::skills::build_entry;
use oc_mcp::{ClientInfo, ManagerOptions, McpManager, ServerConfig};
use parking_lot::Mutex;
use serde_json::{Value, json};

const SKILL: &str = "---\nname: deploy\ndescription: Deploy the app\n---\n# Deploy\n\nRun scripts/run.sh.\n";
const SKILL_FILES: [(&str, &str); 2] = [("SKILL.md", SKILL), ("scripts/run.sh", "echo run")];
const DISPUTES: &str = "---\nname: disputes\ndescription: Handle disputes\n---\n# Disputes\n";

#[derive(Default)]
struct State {
    methods: Vec<String>,
    tampered: bool,
    /// Skill folders (`path`, `base`) listed instead of `deploy`.
    folders: Option<Vec<(String, String)>>,
}

/// A 2026-07-28 MCP server offering MCP Skills, as `@modelcontextprotocol/server`'s `SkillsExtension` answers.
struct Server {
    url: String,
    state: Arc<Mutex<State>>,
}

fn listed(state: &State) -> Vec<serde_json::Map<String, Value>> {
    match &state.folders {
        None => vec![build_entry("skill://", "deploy", &SKILL_FILES)],
        Some(folders) => folders
            .iter()
            .map(|(path, base)| {
                let name = path.rsplit('/').next().unwrap_or(path);
                build_entry(base, path, &[("SKILL.md", &format!("---\nname: {name}\ndescription: {path}\n---\n"))])
            })
            .collect(),
    }
}

fn answer(state: &Mutex<State>, message: &Value) -> Value {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    state.lock().methods.push(method.to_string());
    let ok = |mut result: Value| {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": {"name": "skills", "version": "1.0.0"}});
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    };
    let error = |code: i64, text: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
    match method {
        "server/discover" => ok(json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}, "resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}},
            "ttlMs": 0,
            "cacheScope": "private",
        })),
        "tools/list" => ok(json!({"tools": [{"name": "echo", "inputSchema": {"type": "object", "properties": {}}}]})),
        "skills/list" => ok(json!({"skills": listed(&state.lock()), "ttlMs": 0, "cacheScope": "private"})),
        "skills/get" => {
            let uri = params["uri"].as_str().unwrap_or_default();
            let mut all = listed(&state.lock());
            all.push(build_entry("skill://", "billing/disputes", &[("SKILL.md", DISPUTES)]));
            match all.into_iter().find(|entry| entry["uri"] == uri) {
                Some(entry) => ok(json!({"skill": entry, "ttlMs": 0, "cacheScope": "private"})),
                None => error(-32002, format!("Skill not found: {uri}")),
            }
        }
        "resources/read" => {
            let uri = params["uri"].as_str().unwrap_or_default();
            let text = if uri == "skill://billing/disputes/SKILL.md" {
                Some(DISPUTES.to_string())
            } else {
                uri.strip_prefix("skill://deploy/").and_then(|f| SKILL_FILES.iter().find(|(n, _)| *n == f)).map(|(_, t)| t.to_string())
            };
            match text {
                Some(mut text) => {
                    if state.lock().tampered {
                        text.pop();
                        text.push('!');
                    }
                    ok(json!({"contents": [{"uri": uri, "text": text}], "ttlMs": 0, "cacheScope": "private"}))
                }
                None => error(-32002, format!("Resource not found: {uri}")),
            }
        }
        "ping" => ok(json!({})),
        _ => error(-32601, "Method not found".into()),
    }
}

impl Server {
    async fn serve(folders: Option<Vec<(&str, &str)>>) -> Server {
        let state = Arc::new(Mutex::new(State {
            folders: folders.map(|f| f.into_iter().map(|(p, b)| (p.to_string(), b.to_string())).collect()),
            ..Default::default()
        }));
        let shared = state.clone();
        let handler = move |body: String| {
            let state = shared.clone();
            async move {
                let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                if message.get("id").is_none() {
                    return axum::response::Response::builder().status(202).body(axum::body::Body::empty()).unwrap();
                }
                let reply = answer(&state, &message);
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(reply.to_string()))
                    .unwrap()
            }
        };
        let app = axum::Router::new().route("/mcp", axum::routing::post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server { url, state }
    }

    fn reads(&self) -> usize {
        self.state.lock().methods.iter().filter(|m| *m == "resources/read").count()
    }
}

struct Place {
    manager: Arc<McpManager>,
    skills: Arc<McpSkills>,
    reloads: Arc<AtomicUsize>,
}

impl Place {
    async fn open(server: &Server) -> Place {
        let manager = Arc::new(McpManager::new(ManagerOptions {
            directory: std::env::temp_dir(),
            client_info: ClientInfo { name: "opencode".into(), version: "test".into() },
            skills: true,
            ..Default::default()
        }));
        let reloads = Arc::new(AtomicUsize::new(0));
        let counted = reloads.clone();
        let skills = McpSkills::new(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }));
        let (changed, mut changes) = tokio::sync::mpsc::unbounded_channel::<String>();
        manager.on_event(Arc::new(move |event: &oc_mcp::McpEvent| {
            if let oc_mcp::McpEvent::SkillsChanged { server } = event {
                let _ = changed.send(server.clone());
            }
        }));
        skills.attach(&manager);
        let handler = skills.clone();
        tokio::spawn(async move {
            while let Some(server) = changes.recv().await {
                handler.changed(&server).await;
            }
        });
        let config: ServerConfig = serde_json::from_value(json!({"type": "remote", "url": server.url, "oauth": false})).unwrap();
        manager.set_servers(IndexMap::from([("team".to_string(), config)])).await;
        tokio::time::timeout(Duration::from_secs(30), manager.wait_ready("team")).await.expect("settled").unwrap();
        Place { manager, skills, reloads }
    }

    fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.skills.skills(&|_| false).into_iter().map(|s| s.id).collect();
        ids.sort();
        ids
    }

    async fn until_ids(&self, ready: impl Fn(&[String]) -> bool) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let ids = self.ids();
            if ready(&ids) {
                return ids;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for the skills, last {ids:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn hashed(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hash| hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
}

/// A skill is `<server>:<name>`; same-named skills of one server get the trailing path segments that tell them apart,
/// and paths that never differ get a hash of their URI.
#[tokio::test]
async fn names_skills() {
    type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, [&'a str; 2]);
    let cases: [Case; 3] = [
        ("keeps unique names", vec![("deploy", "skill://"), ("acme/billing/refunds", "skill://")], ["team:deploy", "team:refunds"]),
        (
            "tells same names apart by their parent folders",
            vec![("acme/billing/refunds", "skill://"), ("acme/support/refunds", "skill://")],
            ["team:billing.refunds", "team:support.refunds"],
        ),
        (
            "goes up as many folders as it takes",
            vec![("x/billing/eu/refunds", "skill://"), ("x/support/eu/refunds", "skill://")],
            ["team:billing.eu.refunds", "team:support.eu.refunds"],
        ),
    ];
    for (name, folders, expected) in cases {
        let server = Server::serve(Some(folders)).await;
        let place = Place::open(&server).await;
        assert_eq!(place.until_ids(|ids| ids.len() == 2).await, expected, "{name}");
        place.manager.shutdown().await;
    }
    // "hashes paths that never differ"
    let server = Server::serve(Some(vec![("acme/refunds", "skill://"), ("acme/refunds", "other://")])).await;
    let place = Place::open(&server).await;
    let ids = place.until_ids(|ids| ids.len() == 2).await;
    assert!(ids.iter().all(|id| hashed(id, "team:acme.refunds.")), "{ids:?}");
    assert_ne!(ids[0], ids[1]);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn resolve_a_skill_the_server_confirms_load_it_once_and_refuse_files_that_changed() {
    let server = Server::serve(None).await;
    let place = Place::open(&server).await;
    place.until_ids(|ids| ids.contains(&"team:deploy".to_string())).await;

    let resolved = place.skills.resolve("team:skill://billing/disputes/SKILL.md", &|_| false).await.unwrap();
    assert_eq!(resolved.as_deref(), Some("team:billing.disputes"));
    assert_eq!(place.skills.content("team:billing.disputes").await.unwrap(), "# Disputes\n");
    // Known from now on, without asking the server again.
    let asked = server.state.lock().methods.iter().filter(|m| *m == "skills/get").count();
    let again = place.skills.resolve("team:skill://billing/disputes/SKILL.md", &|_| false).await.unwrap();
    assert_eq!(again.as_deref(), Some("team:billing.disputes"));
    assert_eq!(server.state.lock().methods.iter().filter(|m| *m == "skills/get").count(), asked);
    let missing = place.skills.resolve("team:skill://billing/missing/SKILL.md", &|_| false).await.unwrap_err();
    assert!(matches!(missing.reason, LoadReason::NotConfirmed { .. }), "{missing:?}");
    assert!(missing.to_string().starts_with("MCP server \"team\" did not confirm skill://billing/missing/SKILL.md: "), "{missing}");
    // Not an address: left to the other skills.
    assert_eq!(place.skills.resolve("deploy", &|_| false).await.unwrap(), None);

    let listed = place.skills.skill("team:deploy").unwrap();
    let origin = listed.origin.clone().unwrap();
    assert_eq!(origin.server, "team");
    assert!(origin.version.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64));
    assert_eq!(listed.path.to_string_lossy(), "skill://team:deploy/SKILL.md");
    assert_eq!(listed.files, vec![("scripts/run.sh".to_string(), String::new())]);
    assert_eq!(listed.content, "", "nothing is read until the skill is used");
    let (resources, save) = mcp_skills::approval("team:deploy", Some(&origin));
    assert_eq!(resources, vec!["team:deploy".to_string(), format!("team:deploy@{}", origin.version)]);
    assert_eq!(save, vec![format!("team:deploy@{}", origin.version)]);
    assert_eq!(
        mcp_skills::instructions(Some(&origin), "Body".into()),
        "This skill comes from MCP server \"team\", not from this machine.\n\nBody"
    );

    // Verified files are kept by digest, so loading again reads nothing; the first load lists the content from then on.
    let reloads = place.reloads.load(Ordering::SeqCst);
    assert_eq!(place.skills.content("team:deploy").await.unwrap(), "# Deploy\n\nRun scripts/run.sh.\n");
    assert_eq!(place.reloads.load(Ordering::SeqCst), reloads + 1);
    let before = server.reads();
    assert_eq!(place.skills.content("team:deploy").await.unwrap(), "# Deploy\n\nRun scripts/run.sh.\n");
    assert_eq!(server.reads(), before);
    assert_eq!(place.skills.skill("team:deploy").unwrap().content, "# Deploy\n\nRun scripts/run.sh.\n");
    assert_eq!(place.skills.read_file("team:deploy", "SKILL.md").await.unwrap(), b"# Deploy\n\nRun scripts/run.sh.\n");
    assert_eq!(place.skills.read_file("team:deploy", "missing.md").await.unwrap_err(), ReadError::FileNotFound);
    assert_eq!(place.skills.read_file("team:nope", "SKILL.md").await.unwrap_err(), ReadError::NotFound);

    server.state.lock().tampered = true;
    match place.skills.read_file("team:deploy", "scripts/run.sh").await {
        Err(ReadError::Load(error)) => {
            assert!(matches!(&error.reason, LoadReason::Mismatch { file, check, .. } if file == "scripts/run.sh" && check == "digest"), "{error:?}");
            assert!(error.to_string().starts_with("Failed to load scripts/run.sh of skill team:deploy: "), "{error}");
        }
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
    place.manager.shutdown().await;
}

#[tokio::test]
async fn another_skill_keeps_its_id_and_a_server_name_with_a_slash_is_encoded() {
    let server = Server::serve(None).await;
    let place = Place::open(&server).await;
    place.until_ids(|ids| !ids.is_empty()).await;
    // A skill from another source already named `team:deploy` keeps it.
    assert!(place.skills.skills(&|id| id == "team:deploy").is_empty());
    place.manager.shutdown().await;
    assert_eq!(mcp_skills::label("uber/gateway"), "uber%2Fgateway");
    assert_eq!(mcp_skills::label("a\\b"), "a%5Cb");
}
