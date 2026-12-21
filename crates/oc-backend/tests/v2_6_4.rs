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

/// 2.6.4 `server/test/scratch.test.ts` "projectless sessions have independent roots and can move to a listed project"
/// (S20): each scratch location is a new `<data>/scratch/<uuid>` folder with its own hidden `scratch-<uuid>` project;
/// a session made there can move to a real folder, whose project is listed.
#[tokio::test]
async fn projectless_sessions_have_independent_roots_and_can_move_to_a_listed_project() {
    let h = harness();
    let on = sub(&h, "on", json!({ "no_project": true }));
    let target = h.cwd.parent().unwrap().join("target");
    std::fs::create_dir_all(&target).unwrap();
    let create = || async {
        let r = h.req_in(Some(&on), "POST", "/api/experimental/location/scratch", None).await;
        assert_eq!(r.status.as_u16(), 200, "{:?}", String::from_utf8_lossy(&r.body));
        let location = r.json();
        let directory = std::path::PathBuf::from(location["directory"].as_str().unwrap());
        assert_eq!(directory.parent().unwrap(), h.cwd.parent().unwrap().join("data").join("scratch"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let session = h.post("/api/session", json!({ "location": location })).await.json()["data"].clone();
        assert_eq!(session["location"], location);
        assert!(session["projectID"].as_str().unwrap().starts_with("scratch-"), "{session}");
        session
    };
    let first = create().await;
    let second = create().await;
    assert_ne!(first["location"]["directory"], second["location"]["directory"]);
    assert_ne!(first["projectID"], second["projectID"]);
    let ids = |r: Res| r.json().as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let listed = ids(h.get("/api/project?archived=true").await);
    assert!(!listed.iter().any(|id| id.starts_with("scratch-")), "{listed:?}");
    // Not a user-managed project: updating one is not found, as an unknown project is.
    let pid = first["projectID"].as_str().unwrap();
    let r = h.req("PATCH", &format!("/api/project/{pid}"), Some(json!({ "name": "x" }))).await;
    assert_eq!(r.status.as_u16(), 404);

    let id = first["id"].as_str().unwrap();
    let r = h.post(&format!("/api/session/{id}/move"), json!({ "directory": target.display().to_string() })).await;
    assert_eq!(r.status.as_u16(), 204, "{:?}", String::from_utf8_lossy(&r.body));
    let mut moved = Value::Null;
    for _ in 0..250 {
        moved = h.get(&format!("/api/session/{id}")).await.json()["data"].clone();
        if moved["location"]["directory"] == json!(target.display().to_string()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(moved["location"]["directory"], json!(target.display().to_string()));
    assert!(!moved["projectID"].as_str().unwrap().starts_with("scratch-"), "{moved}");
    let sid = second["id"].as_str().unwrap();
    assert_eq!(h.get(&format!("/api/session/{sid}")).await.json()["data"]["location"], second["location"]);
    let projects = h.get("/api/project").await.json();
    assert!(projects.as_array().unwrap().iter().any(|p| p["canonical"] == json!(target.display().to_string())), "{projects}");
}

/// A scratch folder keeps resolving to its own project with `no_project` off, so sessions made while it was on still
/// work (2.6.4 `Project.resolve`); one that isn't a UUID v4 folder right under `<data>/scratch` is an ordinary folder.
#[tokio::test]
async fn scratch_folders_resolve_to_their_own_project_whatever_the_flag() {
    let h = harness();
    let data = h.cwd.parent().unwrap().join("data");
    let directory = oc_core::project::scratch(&data).unwrap();
    let name = directory.file_name().unwrap().to_str().unwrap().to_string();
    let resolved = oc_core::project::resolve(&directory).await;
    assert_eq!(resolved.id, format!("scratch-{name}"));
    let session = h.post("/api/session", json!({ "location": { "directory": directory.display().to_string() } })).await.json();
    assert_eq!(session["data"]["projectID"], json!(format!("scratch-{name}")));
    let row: (String, Option<String>) = h
        .app
        .db
        .with(|c| c.query_row("SELECT worktree, vcs FROM project WHERE id = ?", [format!("scratch-{name}")], |r| Ok((r.get(0)?, r.get(1)?))))
        .unwrap();
    assert_eq!(row, (directory.display().to_string(), None));
    for other in [data.join("scratch").join("not-a-uuid"), data.join("scratch").join("1b4e28ba-2fa1-11d2-883f-0016d3cca427")] {
        std::fs::create_dir_all(&other).unwrap();
        assert!(!oc_core::project::resolve(&other).await.id.starts_with("scratch-"));
    }
    let nested = directory.join("inner");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(!oc_core::project::resolve(&nested).await.id.starts_with("scratch-"));
}
