//! opencode 2.5.1 API behaviour in a release build that the foundation batch brings: the flag route's three flags,
//! and the `experimental.secret.*` and `experimental.mcp.app.*` routes while their flags are off (their requests
//! decoded first), and the secret store behind the routes once `env_secrets` is on (S11). Bodies were checked against
//! the 2.5.1 binary.

mod common;

use common::*;
use serde_json::{Value, json};

fn res(r: &Res) -> (u16, Value) {
    (r.status.as_u16(), r.json())
}

fn sub(h: &Harness, name: &str, experimental: Value) -> String {
    let dir = h.cwd.parent().unwrap().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("opencode.json"), json!({ "experimental": experimental }).to_string()).unwrap();
    dir.display().to_string()
}

fn forbidden(message: &str) -> (u16, Value) {
    (403, json!({ "_tag": "ForbiddenError", "message": message }))
}

fn invalid(kind: &str, message: &str) -> (u16, Value) {
    (400, json!({ "_tag": "InvalidRequestError", "kind": kind, "message": message }))
}

const SECRETS_OFF: &str = "Environment secrets are disabled; enable experimental.env_secrets.";

/// `server/test/flag.test.ts` (2.5.1): the route reports `full_codemode`, `mcp_apps` and `env_secrets`, off in a
/// release build and following the location's config.
#[tokio::test]
async fn the_flag_route_reports_the_2_5_1_ui_flags() {
    let h = harness();
    let r = h.get("/api/experimental/flag").await;
    assert_eq!(
        res(&r),
        (200, json!({ "location": { "directory": h.dir() }, "data": { "full_codemode": false, "mcp_apps": false, "env_secrets": false } }))
    );
    let on = sub(&h, "on", json!({ "mcp_apps": true, "env_secrets": true }));
    let r = h.req_in(Some(&on), "GET", "/api/experimental/flag", None).await;
    assert_eq!(r.json()["data"], json!({ "full_codemode": false, "mcp_apps": true, "env_secrets": true }));
    assert_eq!(
        r.json()["data"].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["full_codemode", "mcp_apps", "env_secrets"]
    );
}

/// `server/test/env-secret.test.ts` "gates env secrets behind experimental.env_secrets": disabled by default in a
/// release build, a 403 for each route once the request decodes; the name's lengths come before its pattern, the
/// value must hold no NUL, the scope is checked, and a missing key is reported.
#[tokio::test]
async fn secret_routes_are_forbidden_while_env_secrets_is_off() {
    let h = harness();
    assert_eq!(res(&h.get("/api/experimental/secret").await), forbidden(SECRETS_OFF));
    assert_eq!(res(&h.get("/api/experimental/secret?projectID=prj_x&scope=project").await), forbidden(SECRETS_OFF));
    let set = |body: Value| h.req("PUT", "/api/experimental/secret", Some(body));
    assert_eq!(res(&set(json!({ "name": "ELEVENLABS_API_KEY", "value": "sk", "scope": "global" })).await), forbidden(SECRETS_OFF));
    assert_eq!(res(&set(json!({ "name": "_T0", "value": "a\nb", "scope": "global", "extra": 1 })).await), forbidden(SECRETS_OFF));
    assert_eq!(res(&h.req("DELETE", "/api/experimental/secret?name=TOKEN&scope=global", None).await), forbidden(SECRETS_OFF));

    let pattern = "Expected a string matching the RegExp ^[A-Z_][A-Z0-9_]*$";
    for (name, message) in [
        ("bad-name", pattern.to_string()),
        ("token", pattern.to_string()),
        ("1TOKEN", pattern.to_string()),
        ("", "Expected a value with a length of at least 1".to_string()),
        (&"a".repeat(129), "Expected a value with a length of at most 128".to_string()),
    ] {
        let body = json!({ "name": name, "value": "abc", "scope": "global" });
        assert_eq!(res(&set(body).await), invalid("Payload", &format!("{message}\n  at [\"name\"]")), "{name}");
        let query = format!("/api/experimental/secret?name={name}&scope=global");
        assert_eq!(res(&h.req("DELETE", &query, None).await), invalid("Query", &format!("{message}\n  at [\"name\"]")), "{name}");
    }
    assert_eq!(
        res(&set(json!({ "name": "TOKEN", "value": "a\u{0}b", "scope": "global" })).await),
        invalid("Payload", "Expected a string matching the RegExp ^[^\\0]+$\n  at [\"value\"]")
    );
    assert_eq!(
        res(&set(json!({ "name": "TOKEN", "value": "", "scope": "global" })).await),
        invalid("Payload", "Expected a value with a length of at least 1\n  at [\"value\"]")
    );
    assert_eq!(res(&set(json!({ "name": "TOKEN", "value": "abc" })).await), invalid("Payload", "Missing key\n  at [\"scope\"]"));
    assert_eq!(
        res(&h.get("/api/experimental/secret?scope=nope").await),
        invalid("Query", "Expected EnvSecret.Scope\n  at [\"scope\"]")
    );
    assert_eq!(res(&h.req("DELETE", "/api/experimental/secret", None).await), invalid("Query", "Missing key\n  at [\"name\"]"));
    assert_eq!(
        res(&h.req("DELETE", "/api/experimental/secret?name=TOKEN", None).await),
        invalid("Query", "Missing key\n  at [\"scope\"]")
    );

    // Where the request's location turns the flag on, the routes pass the gate.
    let on = sub(&h, "secrets", json!({ "env_secrets": true }));
    let r = h.req_in(Some(&on), "GET", "/api/experimental/secret", None).await;
    assert_eq!(res(&r), (200, json!({ "data": [] })));
}

/// `McpTool.appResource`/`appCall` (2.5.1): with `mcp_apps` off, a 403 before the session or server is looked up,
/// once the body decodes.
#[tokio::test]
async fn mcp_app_routes_are_forbidden_while_mcp_apps_is_off() {
    let h = harness();
    let sid = h.req("POST", "/api/session", Some(json!({ "location": { "directory": h.dir() } }))).await.json()["data"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let off = forbidden("MCP Apps are not enabled");
    let post = |path: &str, body: Value| {
        let url = format!("/api/experimental/mcp/demo/app/{path}");
        let h = &h;
        async move { h.req("POST", &url, Some(body)).await }
    };
    assert_eq!(res(&post("resource", json!({ "sessionID": sid, "uri": "ui://demo/view" })).await), off);
    assert_eq!(res(&post("resource", json!({ "sessionID": "ses_000000000000aaaaaaaaaaaaaa", "uri": "file:///x" })).await), off);
    assert_eq!(res(&post("call", json!({ "sessionID": sid, "name": "tool", "arguments": { "a": 1 } })).await), off);
    assert_eq!(res(&post("call", json!({ "sessionID": sid, "name": "tool" })).await), off);
    assert_eq!(
        res(&post("resource", json!({ "sessionID": "nope", "uri": "ui://x" })).await),
        invalid("Payload", "Expected a string starting with \"ses\"\n  at [\"sessionID\"]")
    );
    assert_eq!(res(&post("resource", json!({ "sessionID": sid })).await), invalid("Payload", "Missing key\n  at [\"uri\"]"));
    assert_eq!(
        res(&post("call", json!({ "sessionID": sid, "name": "tool", "arguments": [1] })).await),
        invalid("Payload", "Expected object | null\n  at [\"arguments\"]")
    );
}

/// `server/test/env-secret.test.ts` "gates env secrets behind experimental.env_secrets and supports write-only CRUD
/// once enabled": off in a release build until `PATCH /api/experimental/config` turns it on; then a global and a
/// project secret of one name, the project's rotated under the same ID, listed without any value, the project's
/// removed, a project secret without its project refused (`env_secret_invalid`), and locked again once turned off.
#[tokio::test]
async fn secret_routes_store_write_only_secrets_once_env_secrets_is_on() {
    let h = harness();
    let project_id = h.get("/api/location").await.json()["project"]["id"].as_str().unwrap().to_string();
    let (global, project, rotated) = ("sk_global_top_secret_1234", "sk_project_top_secret_5678", "sk_project_rotated_9999");
    let set = |body: Value| h.req("PUT", "/api/experimental/secret", Some(body));
    let list_path = format!("/api/experimental/secret?projectID={project_id}");
    let list = || h.get(&list_path);
    assert_eq!(res(&list().await), forbidden(SECRETS_OFF));
    assert_eq!(res(&set(json!({ "name": "ELEVENLABS_API_KEY", "value": global, "scope": "global" })).await), forbidden(SECRETS_OFF));

    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "experimental": { "env_secrets": true } }))).await;
    assert_eq!(r.status.as_u16(), 204, "{:?}", String::from_utf8_lossy(&r.body));

    let r = set(json!({ "name": "ELEVENLABS_API_KEY", "value": global, "scope": "global" })).await;
    let created_global = r.json()["data"].clone();
    assert_eq!((created_global["name"].as_str(), created_global["scope"].as_str()), (Some("ELEVENLABS_API_KEY"), Some("global")));
    assert!(!String::from_utf8_lossy(&r.body).contains(global));
    let r = set(json!({ "name": "ELEVENLABS_API_KEY", "value": project, "scope": "project", "projectID": project_id })).await;
    let created_project = r.json()["data"].clone();
    assert_eq!(created_project["scope"], "project");
    assert_eq!(created_project["projectID"], project_id.as_str());
    assert!(!String::from_utf8_lossy(&r.body).contains(project));
    let r = set(json!({ "name": "ELEVENLABS_API_KEY", "value": rotated, "scope": "project", "projectID": project_id })).await;
    assert_eq!(r.json()["data"]["id"], created_project["id"]);
    assert!(!String::from_utf8_lossy(&r.body).contains(rotated));
    assert_eq!(
        r.json()["data"].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["id", "name", "scope", "projectID", "timeCreated", "timeUpdated"]
    );

    let r = list().await;
    assert_eq!(r.json()["data"].as_array().unwrap().len(), 2);
    let text = String::from_utf8_lossy(&r.body).into_owned();
    assert!(![global, project, rotated].iter().any(|v| text.contains(v)), "{text}");

    let r = h.req("DELETE", &format!("/api/experimental/secret?name=ELEVENLABS_API_KEY&scope=project&projectID={project_id}"), None).await;
    assert_eq!(r.status.as_u16(), 204);
    let after = list().await.json()["data"].clone();
    assert_eq!(after.as_array().unwrap().len(), 1);
    assert_eq!(after[0]["scope"], "global");

    assert_eq!(
        res(&set(json!({ "name": "MISSING_PROJECT_KEY", "value": "some_value", "scope": "project" })).await),
        (
            400,
            json!({ "_tag": "InvalidRequestError", "message": "projectID is required for project-scoped secrets", "kind": "env_secret_invalid", "field": "projectID" })
        )
    );
    assert_eq!(
        res(&set(json!({ "name": "PATH", "value": "/evil/bin", "scope": "global" })).await),
        (
            400,
            json!({ "_tag": "InvalidRequestError", "message": "Environment variable name is reserved: PATH", "kind": "env_secret_invalid", "field": "name" })
        )
    );

    // Turning the experiment back off locks the routes again at once.
    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "experimental": { "env_secrets": false } }))).await;
    assert_eq!(r.status.as_u16(), 204);
    assert_eq!(res(&list().await), forbidden(SECRETS_OFF));
}
