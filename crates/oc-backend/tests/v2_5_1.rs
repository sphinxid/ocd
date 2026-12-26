//! opencode 2.5.1 API behaviour in a release build that the foundation batch brings (the flag route's flags are
//! 2.6.4's now, in `v2_6_4.rs`): the `experimental.mcp.app.*` routes while their flag is off (their requests decoded
//! first). 2.5.1's `experimental.secret.*` routes went with 2.6.7's removal of `env_secrets`. Bodies were checked
//! against the 2.5.1 binary.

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

/// 2.6.7 removed the `env_secrets` experiment (#74135): the `experimental.secret.*` routes are gone, so each answers
/// the empty 404 of an unknown route, whether or not a config still turns the old flag on, and a config patch that
/// names `experimental.env_secrets` (no longer part of `Config.Patch`) writes nothing.
#[tokio::test]
async fn the_secret_routes_are_gone() {
    let h = harness();
    let on = sub(&h, "secrets", json!({ "env_secrets": true }));
    for dir in [h.dir(), on.clone()] {
        for (method, path, body) in [
            ("GET", "/api/experimental/secret", None),
            ("GET", "/api/experimental/secret?projectID=prj_x&scope=project", None),
            ("PUT", "/api/experimental/secret", Some(json!({ "name": "TOKEN", "value": "v", "scope": "global" }))),
            ("DELETE", "/api/experimental/secret?name=TOKEN&scope=global", None),
        ] {
            let r = h.req_in(Some(&dir), method, path, body).await;
            assert_eq!(r.status.as_u16(), 404, "{method} {path}");
            assert!(r.body.is_empty(), "{method} {path}");
        }
    }
    let r = h.req("PATCH", "/api/experimental/config", Some(json!({ "experimental": { "env_secrets": true } }))).await;
    assert_eq!(r.status.as_u16(), 204, "{:?}", String::from_utf8_lossy(&r.body));
    let written = std::fs::read_to_string(h.cwd.parent().unwrap().join("config").join("opencode.jsonc")).unwrap_or_default();
    assert!(!written.contains("env_secrets"), "{written}");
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
