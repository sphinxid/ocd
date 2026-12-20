//! opencode 2.6.4 API behaviour in a release build that the foundation batch brings: the flag route's five flags,
//! `experimental.session.asset` while `session_asset` is off and `experimental.location.scratch` while `no_project`
//! is off (their requests decoded first). Bodies were checked against the 2.6.4 binary.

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

fn invalid(kind: &str, message: &str) -> (u16, Value) {
    (400, json!({ "_tag": "InvalidRequestError", "kind": kind, "message": message }))
}

/// `server/test/flag.test.ts` (2.6.4): the route reports `full_codemode`, `mcp_apps`, `env_secrets`,
/// `sidebar_multi_select` and `no_project`, off in a release build and following the location's config; the removed
/// `litellm` is no flag any more.
#[tokio::test]
async fn the_flag_route_reports_the_2_6_4_ui_flags() {
    let h = harness();
    let r = h.get("/api/experimental/flag").await;
    let off = json!({ "full_codemode": false, "mcp_apps": false, "env_secrets": false, "sidebar_multi_select": false, "no_project": false });
    assert_eq!(res(&r), (200, json!({ "location": { "directory": h.dir() }, "data": off })));
    let on = sub(&h, "on", json!({ "sidebar_multi_select": true, "no_project": true, "litellm": true }));
    let r = h.req_in(Some(&on), "GET", "/api/experimental/flag", None).await;
    assert_eq!(
        r.json()["data"],
        json!({ "full_codemode": false, "mcp_apps": false, "env_secrets": false, "sidebar_multi_select": true, "no_project": true })
    );
    assert_eq!(
        r.json()["data"].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["full_codemode", "mcp_apps", "env_secrets", "sidebar_multi_select", "no_project"]
    );
}

/// `experimental.session.asset` with `session_asset` off (`server/src/handlers/session.ts`): a 503 once the path and
/// query decode, whether or not the session exists. A single bad type fails both members of the "one or several" union.
#[tokio::test]
async fn session_assets_are_unavailable_while_session_asset_is_off() {
    let h = harness();
    let off = (
        503,
        json!({ "_tag": "ServiceUnavailableError", "message": "Session assets are off. Turn on the session_asset flag.", "service": "session_asset" }),
    );
    let base = "/api/experimental/session/ses_000000000000aaaaaaaaaaaaaa/asset";
    assert_eq!(res(&h.get(base).await), off);
    assert_eq!(res(&h.get(&format!("{base}?type=image&type=video&order=desc&counts=true&distinct=true&limit=5")).await), off);
    assert_eq!(
        res(&h.get("/api/experimental/session/nope/asset").await),
        invalid("Params", "Expected a string starting with \"ses\"\n  at [\"sessionID\"]")
    );
    assert_eq!(
        res(&h.get(&format!("{base}?type=spreadsheet")).await),
        invalid("Query", "Expected SessionAsset.Type\n  at [\"type\"]\nExpected SessionAsset.Type\n  at [\"type\"][0]")
    );
    assert_eq!(
        res(&h.get(&format!("{base}?type=image&type=spreadsheet")).await),
        invalid("Query", "Expected SessionAsset.Type\n  at [\"type\"][1]")
    );
    // The route has no location of its own: the flag comes from the server's base configuration, so a directory
    // turning it on changes nothing.
    let on = sub(&h, "on", json!({ "session_asset": true }));
    assert_eq!(res(&h.req_in(Some(&on), "GET", base, None).await), off);
}

/// `experimental.location.scratch` with `no_project` off: the request's location is resolved, then a 403.
#[tokio::test]
async fn scratch_locations_are_forbidden_while_no_project_is_off() {
    let h = harness();
    let forbidden = (403, json!({ "_tag": "ForbiddenError", "message": "No project is disabled" }));
    assert_eq!(res(&h.req("POST", "/api/experimental/location/scratch", None).await), forbidden);
    assert_eq!(res(&h.req("POST", "/api/experimental/location/scratch", Some(json!({ "x": 1 }))).await), forbidden);
    let on = sub(&h, "on", json!({ "no_project": true }));
    let r = h.req_in(Some(&on), "POST", "/api/experimental/location/scratch", None).await;
    assert_ne!(r.status.as_u16(), 403);
}
