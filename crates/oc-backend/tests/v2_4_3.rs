//! opencode 2.4.3 API behaviour in a release build: the flag route, skill files, archived sessions that input
//! leaves archived (2.4.5), and the routes later batches fill in. Bodies were checked against the 2.4.3 binary.

mod common;

use common::*;
use serde_json::{Value, json};

fn res(r: &Res) -> (u16, Value) {
    (r.status.as_u16(), r.json())
}

/// `server/test/flag.test.ts`: `GET /api/experimental/flag` reports the `ConfigFlag.ui` flags (`full_codemode`, since
/// 2.5.1 `mcp_apps` and `env_secrets`, and since 2.6.4 `sidebar_multi_select` and `no_project`) as the location resolves them; off by default in a release build, on where the
/// location's config turns it on.
#[tokio::test]
async fn the_flag_route_reports_the_ui_flags() {
    let h = harness();
    let r = h.get("/api/experimental/flag").await;
    assert_eq!(res(&r), (200, json!({ "location": { "directory": h.dir() }, "data": { "full_codemode": false, "mcp_apps": false, "env_secrets": false, "sidebar_multi_select": false, "no_project": false } })));
    let on = h.cwd.parent().unwrap().join("on");
    std::fs::create_dir_all(&on).unwrap();
    std::fs::write(on.join("opencode.json"), json!({ "experimental": { "full_codemode": true } }).to_string()).unwrap();
    let on = on.display().to_string();
    let r = h.req_in(Some(&on), "GET", "/api/experimental/flag", None).await;
    assert_eq!(res(&r), (200, json!({ "location": { "directory": on }, "data": { "full_codemode": true, "mcp_apps": false, "env_secrets": false, "sidebar_multi_select": false, "no_project": false } })));
}

/// `skill.file` (#66201): `SKILL.md` is the body the skill list shows (no frontmatter); an unsafe path is not found
/// before the skill is looked up; a file the skill doesn't have and an unknown skill are 404s.
#[tokio::test]
async fn skill_files() {
    let h = harness();
    let skills = h.get("/api/skill").await.json();
    let opencode = skills["data"].as_array().unwrap().iter().find(|s| s["id"] == "opencode").unwrap();
    let r = h.get("/api/experimental/skill/opencode/file/SKILL.md").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers.get("content-type").unwrap(), "application/octet-stream");
    assert_eq!(String::from_utf8_lossy(&r.body), opencode["content"].as_str().unwrap());
    assert_eq!(h.get("/api/experimental/skill/opencode/file/a/../SKILL.md").await.body, r.body);
    let not_found = |path: &str| (404, json!({ "_tag": "FileNotFoundError", "path": path, "message": format!("File not found: {path}") }));
    assert_eq!(res(&h.get("/api/experimental/skill/opencode/file/x.md").await), not_found("x.md"));
    assert_eq!(res(&h.get("/api/experimental/skill/opencode/file/").await), not_found(""));
    assert_eq!(res(&h.get("/api/experimental/skill/opencode/file/report.md/").await), not_found("report.md/"));
    assert_eq!(res(&h.get("/api/experimental/skill/nope/file/..%2Fx").await), not_found("..%2Fx"));
    assert_eq!(
        res(&h.get("/api/experimental/skill/nope/file/SKILL.md").await),
        (404, json!({ "_tag": "SkillNotFoundError", "skill": "nope", "message": "Skill not found: nope" }))
    );
    let bad = h.get("/api/experimental/skill/opencode/file/%E0%A4%A").await;
    assert_eq!((bad.status.as_u16(), bad.body.len()), (404, 0));
}

async fn archived(h: &Harness, id: &str) -> bool {
    h.get(&format!("/api/session/{id}")).await.json()["data"]["time"]["archived"].is_number()
}

async fn archive(h: &Harness, id: &str) {
    assert_eq!(h.req("PATCH", &format!("/api/session/{id}"), Some(json!({ "archived": true }))).await.status, 204);
    assert!(archived(h, id).await);
}

/// `session-unarchive.test.ts`: 2.4.5 reverted #66348 (#67365), so no input brings an archived session back: a
/// prompt, command, skill or synthetic message leaves it archived.
#[tokio::test]
async fn input_leaves_an_archived_session_archived() {
    let h = harness();
    let id = h.session().await;
    archive(&h, &id).await;
    let r = h.post(&format!("/api/session/{id}/synthetic"), json!({ "text": "background notice", "resume": false })).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(archived(&h, &id).await);
    let r = h.post(&format!("/api/session/{id}/prompt"), json!({ "text": "hello", "resume": false })).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(archived(&h, &id).await);
    let r = h.post(&format!("/api/session/{id}/command"), json!({ "name": "init", "text": "" })).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    assert!(archived(&h, &id).await);
    let r = h.post(&format!("/api/experimental/session/{id}/skill"), json!({ "id": "opencode", "resume": false })).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    assert!(archived(&h, &id).await);
}

/// "a shell command leaves an archived session archived".
#[tokio::test]
async fn a_shell_command_leaves_an_archived_session_archived() {
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let app = oc_core::app::App::new(global(&root_path), oc_storage::Database::memory().unwrap(), "1.2.3");
    let runner = oc_core::runner::Engine::new(app.clone(), &oc_core::services::default_services(&app));
    let engine = oc_backend::Engine::with_runner(runner);
    let opts = oc_server::ServerOptions { cwd: Some(cwd.display().to_string()), version: "1.2.3".into(), ready: true, ..Default::default() };
    let (router, _) = oc_server::router(engine.clone() as std::sync::Arc<dyn oc_server::Backend>, &opts).unwrap();
    let h = Harness { app, engine, router, root, cwd };
    let id = h.session().await;
    archive(&h, &id).await;
    let r = h.post(&format!("/api/session/{id}/shell"), json!({ "command": "echo hi" })).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    assert!(archived(&h, &id).await);
}

/// The browser plugin's stream tunnel route: without `browser_stream_tunnel` no ticket exists, so an upgrade that
/// carries one is refused (the server checks no credentials for it), and a plain request is a 400.
#[tokio::test]
async fn the_browser_tunnel_refuses_without_tickets() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    let h = harness();
    let opts = oc_server::ServerOptions { version: "1.2.3".into(), ready: true, password: Some("pw".into()), ..Default::default() };
    let (router, _handle) = oc_server::router(h.engine.clone() as std::sync::Arc<dyn oc_server::Backend>, &opts).unwrap();
    let send = |auth: bool, upgrade: bool| {
        let mut b = Request::builder().method("GET").uri("/api/experimental/browser/tunnel");
        if auth {
            b = b.header("authorization", "Basic b3BlbmNvZGU6cHc=");
        }
        if upgrade {
            b = b
                .header("upgrade", "websocket")
                .header("connection", "Upgrade")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .header("x-opencode-browser-ticket", "t");
        }
        let router = router.clone();
        let request = b.body(Body::empty()).unwrap();
        async move {
            let res = router.oneshot(request).await.unwrap();
            let status = res.status().as_u16();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).to_string())
        }
    };
    assert_eq!(send(false, false).await, (401, r#"{"_tag":"UnauthorizedError","message":"Authentication required"}"#.to_string()));
    assert_eq!(send(false, true).await, (403, String::new()));
    assert_eq!(send(true, false).await, (400, String::new()));
}
