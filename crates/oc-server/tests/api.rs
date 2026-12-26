//! Routing, envelopes, status codes, error shapes, auth, CORS, readiness, raw endpoints.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use sha2::Digest;
use common::*;
use serde_json::json;

// ---- routing & envelopes -------------------------------------------------------------------

#[tokio::test]
async fn location_envelope_from_query_header_and_cwd() {
    let h = harness(Some(PASSWORD));
    let other = tempfile::tempdir().unwrap();
    let other_dir = other.path().to_str().unwrap();

    let r = h.get(&format!("/api/agent?location%5Bdirectory%5D={}", enc(other_dir))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("application/json"));
    let v = r.json();
    assert_eq!(v["location"], json!({ "directory": other_dir }));
    assert_eq!(v["data"][0]["id"], "build");
    // key order: location first
    assert!(String::from_utf8_lossy(&r.body).starts_with("{\"location\":"));

    let req = Request::get("/api/agent")
        .header("authorization", basic(PASSWORD))
        .header("x-opencode-directory", enc(other_dir))
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(req).await.json()["location"]["directory"], other_dir);

    let r = h.get("/api/agent").await;
    assert_eq!(r.json()["location"]["directory"], h.dir());
}

#[tokio::test]
async fn missing_location_is_404() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/agent?location[directory]=/definitely/not/here").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        r.json(),
        json!({"_tag":"LocationNotFoundError","location":{"directory":"/definitely/not/here"},"message":"Location not found: /definitely/not/here"})
    );
}

#[tokio::test]
async fn typed_not_found_errors() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/agent/plan").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json(), json!({"_tag":"AgentNotFoundError","agentID":"plan","message":"Agent not found: plan"}));
    let r = h.get("/api/session/ses_nope").await;
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        r#"{"_tag":"SessionNotFoundError","sessionID":"ses_nope","message":"Session not found: ses_nope"}"#
    );
}

#[tokio::test]
async fn data_and_bare_envelopes() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/session/ses_a").await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["data"]["id"], "ses_a");
    assert!(v.get("location").is_none());
    // integral numbers stay integral
    assert!(String::from_utf8_lossy(&r.body).contains("\"created\":1760000000000,"));

    let r = h.get("/api/project").await;
    assert!(r.json().is_array());
    let r = h.get("/api/credential").await;
    assert_eq!(r.json()["data"][0]["value"]["type"], "key");
    let r = h.req("POST", "/api/session/ses_a/interrupt?resume=true", None).await;
    assert_eq!(r.json(), json!({"interrupted": true}));
}

#[tokio::test]
async fn no_content_is_empty_204() {
    let h = harness(Some(PASSWORD));
    let r = h.req("DELETE", "/api/session/ses_a", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(r.body.is_empty());
    assert!(r.header("content-type").is_none());
    let r = h.req("POST", "/api/vcs/init?provider=git", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(h.mock.last_call().2.contains("provider: Some(\"git\")"));
}

#[tokio::test]
async fn unknown_routes_and_methods_are_empty_404() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/nope").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(r.body.is_empty());
    let r = h.req("PUT", "/api/info", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(r.body.is_empty());
    // unauthenticated unknown route → 401 (auth runs before routing)
    let r = h.send(Request::get("/api/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// `defect-response.ts` (2.3.1): a defect answers `500 UnknownError` with a ref to the server log instead of an empty
/// body; a storage failure names its reason.
fn assert_defect(r: &Res, message: &str) {
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.headers.get("content-type").unwrap(), "application/json");
    let v = r.json();
    assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["_tag", "message", "ref"]);
    assert_eq!((v["_tag"].as_str(), v["message"].as_str()), (Some("UnknownError"), Some(message)));
    let reference = v["ref"].as_str().unwrap();
    assert!(reference.len() == 12 && reference.starts_with("err_") && reference[4..].chars().all(|c| c.is_ascii_hexdigit()), "{reference}");
}

#[tokio::test]
async fn defects_answer_a_readable_500_with_a_ref() {
    let h = harness(Some(PASSWORD));
    // An unimplemented backend method is a defect.
    let r = h.get(&format!("/api/model?location[directory]={}", enc(&h.dir()))).await;
    assert_defect(&r, oc_server::error::DEFECT_MESSAGE);
    assert_eq!(oc_server::error::DEFECT_MESSAGE, "Server failed to handle the request. Check server logs for details.");
    // A handler that panics answers the same way rather than dropping the connection.
    let r = h.req("POST", "/api/rpc/a/panic", Some(json!({}))).await;
    assert_defect(&r, oc_server::error::DEFECT_MESSAGE);
    // Each defect gets its own ref.
    let a = h.get(&format!("/api/model?location[directory]={}", enc(&h.dir()))).await.json();
    let b = h.get(&format!("/api/model?location[directory]={}", enc(&h.dir()))).await.json();
    assert_ne!(a["ref"], b["ref"]);
    // Unknown routes keep their empty 404.
    let r = h.get("/api/does-not-exist").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(r.body.is_empty());
}

#[tokio::test]
async fn storage_failures_answer_their_reason() {
    use axum::response::IntoResponse;
    let res = oc_server::ApiError::storage("Storage is full", "database or disk is full").into_response();
    let r = Res {
        status: res.status(),
        headers: res.headers().clone(),
        body: axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap(),
    };
    assert_defect(&r, "Storage is full");
}

// ---- request decoding ------------------------------------------------------------------------

#[tokio::test]
async fn path_param_pattern_is_params_error() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/session/bogus").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let v = r.json();
    assert_eq!(v["_tag"], "InvalidRequestError");
    assert_eq!(v["kind"], "Params");
}

#[tokio::test]
async fn session_scope_invalid_id() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/session/bogus/prompt", Some(json!({"text": "hi"}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json(), json!({"_tag":"InvalidRequestError","message":"Invalid session ID","field":"sessionID"}));
}

#[tokio::test]
async fn body_decoding() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/session/ses_a/prompt", Some(json!({"text": "hello", "extra": 1}))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["data"]["payload"]["text"], "hello");

    let r = h.req("POST", "/api/session/ses_a/prompt", Some(json!({"nope": 1}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["kind"], "Payload");

    let r = h.req("POST", "/api/session/ses_a/prompt", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["kind"], "Payload");

    let req = Request::post("/api/session/ses_a/prompt")
        .header("authorization", basic(PASSWORD))
        .header("content-type", "text/plain")
        .body(Body::from("hi"))
        .unwrap();
    let r = h.send(req).await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(String::from_utf8_lossy(&r.body), "Unsupported content-type: text/plain");

    // a missing content-type defaults to application/json
    let req = Request::post("/api/session/ses_a/prompt")
        .header("authorization", basic(PASSWORD))
        .body(Body::from(r#"{"text":"x"}"#))
        .unwrap();
    assert_eq!(h.send(req).await.status, StatusCode::OK);

    let r = h.req("POST", "/api/session/ses_missing/prompt", Some(json!({"text": "x"}))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn query_booleans_and_numbers() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/session/ses_a/interrupt?resume=yes", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["kind"], "Query");
    let r = h.req("POST", "/api/session/ses_a/interrupt?resume=false", None).await;
    assert_eq!(r.json(), json!({"interrupted": false}));
    let r = h.get("/api/session?limit=0").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = h.get("/api/session?limit=abc").await;
    assert_eq!(r.json()["kind"], "Query");
    let r = h.get("/api/session/ses_a/message?limit=201").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn octet_stream_body() {
    let h = harness(Some(PASSWORD));
    let req = Request::post(format!("/api/experimental/fs/write?path=a.txt&location[directory]={}", enc(&h.dir())))
        .header("authorization", basic(PASSWORD))
        .header("content-type", "application/octet-stream")
        .body(Body::from("raw bytes"))
        .unwrap();
    let r = h.send(req).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["data"]["path"], format!("{}/a.txt", h.dir()));
    assert!(h.mock.last_call().2.contains("raw bytes") || h.mock.last_call().2.contains("b\"raw bytes\""));
    // required query param
    let req = Request::post("/api/experimental/fs/write")
        .header("authorization", basic(PASSWORD))
        .header("content-type", "application/octet-stream")
        .body(Body::from("x"))
        .unwrap();
    let r = h.send(req).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["kind"], "Query");
}

#[tokio::test]
async fn form_global_session_uses_request_location() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/session/global/form").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json(), json!({"data": []}));
    let r = h.get("/api/session/global/form?location[directory]=/nope/x").await;
    assert_eq!(r.json()["_tag"], "LocationNotFoundError");
    let r = h.get("/api/session/xyz/form").await;
    assert_eq!(r.json()["message"], "Invalid session ID");
}

// ---- pagination cursors ----------------------------------------------------------------------

#[tokio::test]
async fn session_list_cursors() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/session?order=desc&directory=/tmp&limit=2").await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    let next = v["cursor"]["next"].as_str().unwrap().to_string();
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&next).unwrap();
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        r#"{"order":"desc","directory":"/tmp","anchor":{"id":"ses_a","time":1,"direction":"next"}}"#
    );
    // paging with the cursor passes the embedded query + anchor to the backend
    let r = h.get(&format!("/api/session?cursor={next}&limit=1&order=asc")).await;
    assert_eq!(r.status, StatusCode::OK);
    let call = h.mock.last_call().2;
    assert!(call.contains("limit: 1"), "{call}");
    assert!(call.contains("Desc") && call.contains("anchor: Some"), "{call}");

    let r = h.get("/api/session?search=none").await;
    assert_eq!(r.json(), json!({"data": [], "cursor": {"previous": null, "next": null}}));

    let r = h.get("/api/session?cursor=garbage").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json(), json!({"_tag":"InvalidCursorError","message":"Invalid cursor"}));

    let r = h.get("/api/session?parentID=null").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(h.mock.last_call().2.contains("Root"));
    let r = h.get("/api/session?parentID=abc").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn message_list_cursors() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/session/ses_a/message").await;
    let v = r.json();
    let prev = v["cursor"]["previous"].as_str().unwrap();
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(prev).unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), r#"{"id":"msg_1","order":"desc","direction":"previous"}"#);
    let r = h.get(&format!("/api/session/ses_a/message?cursor={prev}&order=asc")).await;
    assert_eq!(r.json(), json!({"_tag":"InvalidCursorError","message":"Cursor cannot be combined with order"}));
    let r = h.get(&format!("/api/session/ses_a/message?cursor={prev}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(h.mock.last_call().2.contains("Previous"));
    let r = h.get("/api/session/ses_a/message?cursor=xx").await;
    assert_eq!(r.json()["_tag"], "InvalidCursorError");
}

// ---- auth -------------------------------------------------------------------------------------

#[tokio::test]
async fn unauthorized_shape_and_challenge() {
    let h = harness(Some(PASSWORD));
    let r = h.send(Request::get("/api/project").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.json(), json!({"_tag":"UnauthorizedError","message":"Authentication required"}));
    assert_eq!(r.header("www-authenticate"), Some("Basic realm=\"Secure Area\""));

    let r = h.send(Request::get("/api/project").header("sec-fetch-mode", "cors").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(r.header("www-authenticate").is_none());

    let r = h.send(Request::get("/api/project").header("authorization", basic("wrong")).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let token = base64::engine::general_purpose::STANDARD.encode("opencode:secret");
    let r = h.send(Request::get(format!("/api/project?auth_token={}", enc(&token))).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);

    // openapi.json requires auth too
    let r = h.send(Request::get("/openapi.json").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = h.get("/openapi.json").await;
    assert_eq!(r.json()["openapi"], "3.1.0");
}

#[tokio::test]
async fn unauthenticated_mode() {
    let h = harness(None);
    let r = h.send(Request::get("/api/project").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn pairing_flow() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/pair", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let code = r.json()["code"].as_str().unwrap().to_string();
    assert_eq!(r.json()["expires_in"], 300);
    assert_eq!(code.len(), 22);

    // JSON client (no auth needed for the connect link)
    let r = h.send(Request::get(format!("/auth/connect/{code}")).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.json()["token"].as_str().unwrap().to_string();
    let r = h.send(Request::get("/api/project").header("authorization", basic(&token)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);

    // single use
    let r = h.send(Request::get(format!("/auth/connect/{code}")).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.json(), json!({"_tag":"UnauthorizedError","message":"Pairing link expired or already used"}));

    // 2.6.4 (cookie-free): a browser navigation goes to the web app with the code in the fragment, without using
    // the code up or setting a cookie; the app redeems it as JSON and signs in with Basic.
    let r = h.req("POST", "/api/pair", None).await;
    let code = r.json()["code"].as_str().unwrap().to_string();
    let browse = |path: &str| {
        Request::get(path).header("accept", "text/html,application/xhtml+xml").header("host", "127.0.0.1:4096").body(Body::empty()).unwrap()
    };
    let r = h.send(browse(&format!("/auth/connect/{code}"))).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), Some(format!("/#pair={code}").as_str()));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(r.header("set-cookie").is_none());
    assert!(r.body.is_empty());
    let r = h.send(Request::get(format!("/auth/connect/{code}")).header("accept", "application/json").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.json()["token"].as_str().unwrap().to_string();
    let r = h.send(Request::get("/api/project").header("authorization", basic(&token)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    // legacy session cookies are never accepted, from this origin or another
    for cookie in [format!("opencode_session_4096={token}"), format!("opencode_session={token}")] {
        let r = h.send(Request::get("/api/project").header("host", "127.0.0.1:4096").header("cookie", &cookie).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{cookie}");
    }
    let r = h.send(Request::get(format!("/auth/connect/{code}")).header("accept", "application/json").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // any code redirects (the app reports a bad one), encoded as `encodeURIComponent` does
    let r = h.send(browse("/auth/connect/unknown")).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), Some("/#pair=unknown"));
    let r = h.send(browse("/auth/connect/a%20b%26c%2Fd!~*'()")).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), Some("/#pair=a%20b%26c%2Fd!~*'()"));
    let r = h.send(Request::get("/auth/connect/unknown").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.json(), json!({"_tag":"UnauthorizedError","message":"Pairing link expired or already used"}));
}

// ---- CORS -----------------------------------------------------------------------------------

#[tokio::test]
async fn cors_preflight_and_headers() {
    let h = harness(Some(PASSWORD));
    let r = h
        .send(
            Request::options("/api/session")
                .header("origin", "http://localhost:3000")
                .header("access-control-request-headers", "authorization,content-type")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.header("access-control-allow-origin"), Some("http://localhost:3000"));
    assert_eq!(r.header("access-control-allow-methods"), Some("GET, HEAD, PUT, PATCH, POST, DELETE"));
    assert_eq!(r.header("access-control-allow-headers"), Some("authorization,content-type"));
    assert_eq!(r.header("access-control-max-age"), Some("86400"));
    assert_eq!(r.header("vary"), Some("Origin, Access-Control-Request-Headers"));
    assert!(r.header("access-control-allow-credentials").is_none());

    // on a 401, allowed origin is echoed
    let r = h.send(Request::get("/api/project").header("origin", "https://app.opencode.ai").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.header("access-control-allow-origin"), Some("https://app.opencode.ai"));

    // extra --cors origin
    let r = h.send(Request::get("/api/project").header("origin", "https://extra.example").body(Body::empty()).unwrap()).await;
    assert_eq!(r.header("access-control-allow-origin"), Some("https://extra.example"));

    // disallowed: not blocked, but no allow-origin
    let r = h
        .send(
            Request::get("/api/project")
                .header("origin", "https://evil.example")
                .header("authorization", basic(PASSWORD))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.header("access-control-allow-origin").is_none());
    assert!(r.header("vary").unwrap().contains("Origin"));
}

// ---- readiness --------------------------------------------------------------------------------

#[tokio::test]
async fn readiness_gate() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(Some(PASSWORD), dir.path().to_str().unwrap());
    opts.ready = false;
    let (router, handle) = oc_server::router(Mock::new(), &opts).unwrap();
    let h = Harness { router, handle: handle.clone(), mock: Mock::new(), dir };

    let r = h.send(Request::get("/api/info").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let r = h.get("/api/info").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.header("retry-after"), Some("1"));
    let v = r.json();
    assert_eq!(v["version"], "1.2.3");
    assert_eq!(v["paths"]["tmp"], "/tmp/oc");
    assert!(v.get("capabilities").is_none());
    assert!(v.get("hostname").is_none());

    let r = h.get("/api/project").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json(), json!({"code": "service_starting"}));
    assert_eq!(r.header("retry-after"), Some("1"));
    let r = h.send(Request::get("/api/project").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    handle.set_failed();
    let r = h.get("/api/info").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(r.header("retry-after").is_none());
    let r = h.get("/api/project").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["code"], "service_failed");
    assert_eq!(r.json()["action"], "Run `opencode service restart` after checking the service logs.");

    handle.set_stopping();
    assert_eq!(h.get("/api/project").await.json(), json!({"code": "service_stopping"}));

    handle.set_ready();
    let r = h.get("/api/info").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["capabilities"], json!({"persistentPty": false}));
}

// ---- rpc --------------------------------------------------------------------------------------

#[tokio::test]
async fn rpc_call_mapping() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/rpc/plug/echo", Some(json!({"input": {"a": 1}}))).await;
    assert_eq!(r.json(), json!({"output": {"a": 1}}));
    let r = h.req("POST", "/api/rpc/plug/none", Some(json!({}))).await;
    assert_eq!(r.json(), json!({}));
    let r = h.req("POST", "/api/rpc/plug/bad", Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json(), json!({"_tag":"RpcError","type":"rpc.bad_input","message":"bad input","data":{"x":1}}));
    let r = h.req("POST", "/api/rpc/plug/die", Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.json(), json!({"_tag":"RpcInternalError","type":"rpc.internal","message":"RPC call failed"}));
}

// ---- fs.read ------------------------------------------------------------------------------------

#[tokio::test]
async fn fs_read_validators_and_ranges() {
    let h = harness(Some(PASSWORD));
    let r = h.get("/api/fs/read/hello.txt").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(&r.body[..], b"0123456789");
    let etag = r.header("etag").unwrap().to_string();
    assert_eq!(etag, format!("W/\"a-{:x}\"", 1_760_000_000_000i64));
    assert_eq!(r.header("cache-control"), Some("private, no-cache, no-transform"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.header("content-type"), Some("text/plain"));
    assert_eq!(r.header("last-modified"), Some("Thu, 09 Oct 2025 08:53:20 GMT"));
    assert_eq!(r.header("content-disposition"), Some("attachment; filename=\"hello.txt\"; filename*=UTF-8''hello.txt"));
    assert_eq!(r.header("content-security-policy"), Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("referrer-policy"), Some("no-referrer"));

    let send = |hdr: &'static str, val: String| {
        Request::get("/api/fs/read/hello.txt").header("authorization", basic(PASSWORD)).header(hdr, val).body(Body::empty()).unwrap()
    };
    let r = h.send(send("if-none-match", etag.clone())).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert!(r.body.is_empty());
    assert_eq!(r.header("etag"), Some(etag.as_str()));
    assert_eq!(r.header("content-disposition"), Some("attachment; filename=\"hello.txt\"; filename*=UTF-8''hello.txt"));
    assert_eq!(r.header("content-security-policy"), Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox"));

    let r = h.send(send("range", "bytes=2-4".into())).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&r.body[..], b"234");
    assert_eq!(r.header("content-range"), Some("bytes 2-4/10"));
    assert_eq!(r.header("content-length"), Some("3"));
    assert_eq!(r.header("content-disposition"), Some("attachment; filename=\"hello.txt\"; filename*=UTF-8''hello.txt"));

    let r = h.send(send("range", "bytes=20-".into())).await;
    assert_eq!(r.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(r.header("content-range"), Some("bytes */10"));
    assert_eq!(r.header("cache-control"), Some("private, no-store"));
    // Upstream's empty 416 goes out chunked, without a content-length.
    assert_eq!(r.header("content-length"), None);

    let r = h.get("/api/fs/read/missing%20file.txt").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json(), json!({"_tag":"FileNotFoundError","path":"missing file.txt","message":"File not found: missing file.txt"}));
    let r = h.get("/api/fs/read/bad%zz").await;
    assert_eq!(r.json()["path"], "bad%zz");
}

// ---- PTY tickets -----------------------------------------------------------------------------

#[tokio::test]
async fn pty_connect_token_gate() {
    let h = harness(Some(PASSWORD));
    let r = h.req("POST", "/api/pty/pty_1/connect-token", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({"_tag":"ForbiddenError","message":"Invalid PTY connect token request"}));

    let mk = |origin: Option<&str>, id: &str| {
        let mut b = Request::post(format!("/api/pty/{id}/connect-token"))
            .header("authorization", basic(PASSWORD))
            .header("x-opencode-ticket", "1")
            .header("host", "127.0.0.1:4096");
        if let Some(o) = origin {
            b = b.header("origin", o);
        }
        b.body(Body::empty()).unwrap()
    };
    let r = h.send(mk(None, "pty_1")).await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["location"]["directory"], h.dir());
    assert_eq!(v["data"]["expires_in"], 60);
    assert_eq!(v["data"]["ticket"].as_str().unwrap().len(), 36);

    assert_eq!(h.send(mk(Some("https://evil.example"), "pty_1")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(h.send(mk(Some("http://127.0.0.1:4096"), "pty_1")).await.status, StatusCode::OK);
    let r = h.send(mk(None, "pty_2")).await;
    assert_eq!(r.json()["_tag"], "PtyNotFoundError");

    let r = h
        .send(
            Request::post("/api/experimental/persistent-pty/pty_p/connect-token")
                .header("authorization", basic(PASSWORD))
                .header("x-opencode-ticket", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json()["data"]["ticket"].is_string());
    assert!(r.json().get("location").is_none());
}

// ---- web UI + compression ------------------------------------------------------------------

fn br(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    brotli::BrotliCompress(&mut &data[..], &mut out, &Default::default()).unwrap();
    out
}

fn web_ui_harness(source: oc_server::webui::WebUiSource, dir: tempfile::TempDir) -> Harness {
    let mut opts = options(Some(PASSWORD), dir.path().to_str().unwrap());
    opts.web_ui = Some(source);
    let (router, handle) = oc_server::router(Mock::new(), &opts).unwrap();
    Harness { router, handle, mock: Mock::new(), dir }
}

fn get(path: &str, encoding: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path);
    if let Some(e) = encoding {
        b = b.header("accept-encoding", e);
    }
    b.body(Body::empty()).unwrap()
}

const THEME_HTML: &[u8] = b"<html><script id=\"oc-theme-preload-script\">theme()</script><body>embedded</body></html>";

#[tokio::test]
async fn web_ui_archive_serving() {
    let dir = tempfile::tempdir().unwrap();
    let index = br(THEME_HTML);
    let js = br(b"console.log(1)");
    let big = "console.log('compressed');".repeat(100);
    let big_br = br(big.as_bytes());
    let archive = oc_server::webui::WebUi::encode_archive(&[
        ("index.html", &index),
        ("_assets/app.js", &js),
        ("_assets/big.js", &big_br),
        ("sw.js", &js),
        ("registerSW.js", &js),
        ("assets/anomaly-brush.svg.body", &js),
        ("spell/en_US.dic", &js),
        ("spell/en_US.aff", &js),
        ("plugins/context.psbcpack", &js),
    ]);
    let path = dir.path().join("app.bin");
    std::fs::write(&path, archive).unwrap();
    let h = web_ui_harness(path.into(), dir);

    // SPA fallback (deep routes, dotted names), before auth
    for route in ["/", "/index.html", "/workspace/x", "/workspace/example.js", "/settings?x=1"] {
        let r = h.send(get(route, None)).await;
        assert_eq!(r.status, StatusCode::OK, "{route}");
        assert_eq!(&r.body[..], THEME_HTML, "{route}");
        assert_eq!(r.header("content-type"), Some("text/html"));
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        let theme = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(b"theme()"));
        assert_eq!(
            r.header("content-security-policy"),
            Some(format!("default-src 'self'; script-src 'self' 'wasm-unsafe-eval' 'sha256-{theme}'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https: blob:; font-src 'self' data:; media-src 'self' data: blob:; connect-src * data: blob:; worker-src 'self' blob:; frame-src 'self' blob:; object-src 'self' blob:").as_str())
        );
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        // Node's compression appends Accept-Encoding after CORS's Origin
        assert_eq!(r.header("vary"), Some("Origin, Accept-Encoding"));
        assert!(r.header("www-authenticate").is_none());
    }
    // the HTML is never sent pre-compressed (its CSP hashes the inline script); it is compressed on the fly
    let r = h.send(get("/", Some("br"))).await;
    assert_eq!(r.header("content-encoding"), Some("br"));
    assert_ne!(&r.body[..], &index[..]);

    // brotli assets as stored, to browsers that take them
    let r = h.send(get("/_assets/app.js", Some("gzip, deflate, br"))).await;
    assert_eq!(r.header("content-encoding"), Some("br"));
    assert_eq!(r.header("vary"), Some("accept-encoding, Origin"));
    assert_eq!(r.header("content-type"), Some("text/javascript"));
    // 2.6.4: no more immutable caching; every asset revalidates with a strong ETag of the bytes sent.
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    let digest = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(b))[..16].to_string();
    let br_tag = format!("\"{}-br\"", digest(&js));
    assert_eq!(r.header("etag"), Some(br_tag.as_str()));
    assert!(!r.header("content-security-policy").unwrap().contains("sha256"));
    assert_eq!(&r.body[..], &js[..]);

    let raw_tag = format!("\"{}\"", digest(b"console.log(1)"));
    for encoding in [None, Some("br;q=0"), Some("br; q=0.0")] {
        let r = h.send(get("/_assets/app.js", encoding)).await;
        assert!(r.header("content-encoding").is_none(), "{encoding:?}");
        assert_eq!(r.header("vary"), Some("accept-encoding, Origin"));
        assert_eq!(r.header("etag"), Some(raw_tag.as_str()));
        assert_eq!(&r.body[..], b"console.log(1)");
    }
    let html_tag = format!("\"{}\"", digest(THEME_HTML));
    assert_eq!(h.send(get("/deep", None)).await.header("etag"), Some(html_tag.as_str()));
    assert_eq!(h.send(get("/deep", Some("br"))).await.header("etag"), Some(format!("W/{html_tag}").as_str()));

    // `If-None-Match`: the tag (weak or strong, alone or in a list) or `*` gets an empty 304 with the same headers
    let revalidate = |path: &str, tag: &str, encoding: Option<&str>| {
        let mut b = Request::get(path).header("if-none-match", tag);
        if let Some(e) = encoding {
            b = b.header("accept-encoding", e);
        }
        b.body(Body::empty()).unwrap()
    };
    for tag in [raw_tag.clone(), format!("W/{raw_tag}"), format!("\"x\", {raw_tag}"), "*".to_string()] {
        let r = h.send(revalidate("/_assets/app.js", &tag, None)).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "{tag}");
        assert!(r.body.is_empty());
        assert_eq!(r.header("etag"), Some(raw_tag.as_str()));
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        assert_eq!(r.header("content-type"), Some("text/javascript"));
    }
    let r = h.send(revalidate("/_assets/app.js", &br_tag, Some("br"))).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert!(r.header("content-encoding").is_some_and(|v| v == "br"));
    // the brotli tag doesn't match the plain bytes, nor the reverse
    assert_eq!(h.send(revalidate("/_assets/app.js", &br_tag, None)).await.status, StatusCode::OK);
    assert_eq!(h.send(revalidate("/_assets/app.js", &raw_tag, Some("br"))).await.status, StatusCode::OK);
    assert_eq!(h.send(revalidate("/_assets/app.js", "\"other\"", None)).await.status, StatusCode::OK);
    let r = h.send(revalidate("/workspace/x", &html_tag, None)).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert!(r.header("content-security-policy").unwrap().contains("'sha256-"));

    // Rune Web's own file types
    for (route, content_type) in [
        ("/assets/anomaly-brush.svg.body", "image/svg+xml; charset=utf-8"),
        ("/spell/en_US.dic", "text/plain; charset=utf-8"),
        ("/spell/en_US.aff", "text/plain; charset=utf-8"),
        ("/plugins/context.psbcpack", "application/octet-stream"),
    ] {
        let r = h.send(get(route, None)).await;
        assert_eq!(r.status, StatusCode::OK, "{route}");
        assert_eq!(r.header("content-type"), Some(content_type), "{route}");
        assert_eq!(&r.body[..], b"console.log(1)");
    }
    // gzip-only clients get on-the-fly gzip even for tiny assets (no 1 KiB threshold, like upstream)
    let r = h.send(get("/_assets/app.js", Some("gzip"))).await;
    assert_eq!(r.header("content-encoding"), Some("gzip"));
    // compressing on the fly makes the ETag weak (2.6.4), which still revalidates
    assert_eq!(r.header("etag"), Some(format!("W/{raw_tag}").as_str()));
    let r = h.send(revalidate("/_assets/app.js", &format!("W/{raw_tag}"), Some("gzip"))).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert_eq!(r.header("etag"), Some(raw_tag.as_str()));
    let r = h.send(get("/deep", Some("gzip"))).await;
    assert_eq!(r.header("etag"), Some(format!("W/{html_tag}").as_str()));
    let r = h.send(get("/_assets/big.js", Some("gzip"))).await;
    assert_eq!(r.header("content-encoding"), Some("gzip"));

    for path in ["/sw.js", "/registerSW.js"] {
        assert_eq!(h.send(get(path, None)).await.header("cache-control"), Some("no-cache"));
    }

    // dot segments resolve like `new URL(...)`
    let r = h.send(get("/x/../_assets/app.js", None)).await;
    assert_eq!(&r.body[..], b"console.log(1)");

    // missing static assets (2.6.4: Rune Web's folders and files, and its split chunks): 404 no-store, empty,
    // whatever the method
    let missing = [
        "/_assets/old.js",
        "/_assets/old.css",
        "/_assets/missing",
        "/assets/missing.js",
        "/assets/anomaly-brush2.svg.body",
        "/fonts/missing.woff2",
        "/i18n/zz.json",
        "/icons/missing.png",
        "/math/ratex-math.wasm.deflate",
        "/plugins/other.psbcpack",
        "/spell/en_GB.dic",
        "/sounds/done.wav",
        "/snippets/helper.js",
        "/app.js",
        "/app_bg.wasm",
        "/chunk-loader.js",
        "/split-manifest.json",
        "/settings.a1b2c3d4e5f6.wasm",
        "/shared.0123456789ab.wasm",
        "/settings.webgl.deadbeefcafe.wasm",
        "/highlights.wasm",
        "/mermaid.wasm",
        "/spell.wasm",
        "/terminal.wasm",
        "/boot.js",
        "/warm.js",
        "/manifest.webmanifest",
        "/themes.json",
        "/LICENSE",
        "/THIRD_PARTY_NOTICES.md",
    ];
    for (method, route) in missing.iter().map(|r| ("GET", *r)).chain([("GET", "/icons/x.png"), ("POST", "/_assets/old.css")]) {
        let r = h.send(Request::builder().method(method).uri(route).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{route}");
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(r.header("vary"), Some("Origin"));
        assert!(r.body.is_empty());
    }

    // other methods: 405 empty
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let r = h.send(Request::builder().method(method).uri("/x").body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert!(r.body.is_empty());
        assert!(r.header("content-type").is_none());
    }

    // not static assets: the app shell
    for route in ["/settings.a1b2c3d4e5f.wasm", "/Settings.a1b2c3d4e5f6.wasm", "/app.js.br", "/license"] {
        let r = h.send(get(route, None)).await;
        assert_eq!(r.status, StatusCode::OK, "{route}");
        assert_eq!(&r.body[..], THEME_HTML, "{route}");
    }

    // HEAD: headers only, no Vary: Accept-Encoding (nothing to compress)
    let r = h.send(Request::head("/deep/route").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.is_empty());
    assert_eq!(r.header("content-type"), Some("text/html"));
    assert_eq!(r.header("etag"), Some(html_tag.as_str()));
    assert!(r.header("content-security-policy").unwrap().contains("'sha256-"));
    assert_eq!(r.header("vary"), Some("Origin"));
    // Nothing is compressed on the fly for a HEAD: no content-encoding, and the ETag stays strong.
    for encoding in ["br", "gzip", "gzip, deflate, br"] {
        let r = h.send(Request::head("/deep/route").header("accept-encoding", encoding).body(Body::empty()).unwrap()).await;
        assert_eq!(r.header("content-encoding"), None, "{encoding}");
        assert_eq!(r.header("etag"), Some(html_tag.as_str()), "{encoding}");
        assert_eq!(r.header("vary"), Some("Origin"), "{encoding}");
    }
    let r = h.send(Request::head("/_assets/app.js").header("accept-encoding", "br").body(Body::empty()).unwrap()).await;
    assert_eq!(r.header("content-encoding"), Some("br"));
    assert_eq!(r.header("etag"), Some(br_tag.as_str()));
    assert!(r.body.is_empty());
    let r = h.send(Request::head("/_assets/app.js").body(Body::empty()).unwrap()).await;
    assert_eq!(r.header("etag"), Some(raw_tag.as_str()));

    // API paths still need auth, and unknown API routes never fall back to the SPA
    for route in ["/api", "/api/project", "/api/missing", "/openapi.json", "/x/../api/project"] {
        let r = h.send(get(route, None)).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{route}");
        assert_eq!(r.header("www-authenticate"), Some("Basic realm=\"Secure Area\""));
    }
    let r = h.send(Request::get("/api/missing").header("authorization", basic(PASSWORD)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(!String::from_utf8_lossy(&r.body).contains("embedded"));
    // 2.4.5 (#68360): a target starting with `//`, or one that does not parse, goes to the API, never the web shell.
    let r = h.send(Request::get("//a:b/api/info").header("authorization", basic(PASSWORD)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(!String::from_utf8_lossy(&r.body).contains("embedded"));
}

#[tokio::test]
async fn web_ui_from_a_directory_uses_the_mime_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(dist.join("_assets")).unwrap();
    std::fs::write(dist.join("index.html"), THEME_HTML).unwrap();
    std::fs::write(dist.join("_assets/app.js"), "console.log(1)").unwrap();
    std::fs::write(dist.join("_assets/app.js.map"), "{}").unwrap();
    std::fs::write(dist.join("font.woff2"), [0u8, 1, 2, 255]).unwrap();
    let ui = oc_server::webui::WebUi::load(&dist).unwrap().with_mime(|name| {
        if name.ends_with(".woff2") { "font/woff2".into() } else if name.ends_with(".js") { "text/javascript".into() } else { "text/html".into() }
    });
    assert_eq!(ui.len(), 3);
    let h = web_ui_harness(ui.into(), dir);
    let r = h.send(get("/_assets/app.js", None)).await;
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(b"console.log(1)"));
    assert_eq!(r.header("etag"), Some(format!("\"{}\"", &digest[..16]).as_str()));

    // no stored brotli: plain bytes, no Vary from the web UI itself
    let r = h.send(get("/_assets/app.js", Some("br"))).await;
    assert_eq!(r.header("content-type"), Some("text/javascript"));
    assert_eq!(r.header("content-encoding"), Some("br")); // compressed on the fly
    assert_eq!(r.header("vary"), Some("Origin, Accept-Encoding"));
    let r = h.send(get("/font.woff2", Some("br"))).await;
    assert_eq!(r.header("content-type"), Some("font/woff2"));
    assert!(r.header("content-encoding").is_none());
    assert_eq!(r.header("vary"), Some("Origin"));
    assert_eq!(&r.body[..], &[0u8, 1, 2, 255]);
    // source maps are not served
    let r = h.send(get("/_assets/app.js.map", None)).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.header("cache-control"), Some("no-store"));
}

/// 2.6.4 `web-ui.test.ts` "resolves local disk-backed Rune Web builds dynamically across first build, snippet swaps,
/// and edits": a directory is read per request, so a build that appears, rewrites a file or swaps a snippet shows
/// without a restart, and its ETags follow the bytes.
#[tokio::test]
async fn web_ui_directory_follows_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let web = dir.path().join("web");
    let h = web_ui_harness(oc_server::webui::WebUi::dir(&web).into(), dir);

    // before the first build the directory doesn't exist
    assert_eq!(h.send(get("/", None)).await.status, StatusCode::NOT_FOUND);

    std::fs::create_dir_all(web.join("snippets")).unwrap();
    std::fs::write(web.join("index.html"), "<html><script type=\"module\" src=\"boot.js\"></script></html>").unwrap();
    std::fs::write(web.join("boot.js"), "console.log('v1')").unwrap();
    std::fs::write(web.join("snippets/old.js"), "export const v = 1").unwrap();
    assert_eq!(h.send(get("/", None)).await.status, StatusCode::OK);
    let first = h.send(get("/boot.js", None)).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(&first.body[..], b"console.log('v1')");
    let etag1 = first.header("etag").unwrap().to_string();
    assert!(regex::Regex::new(r#"^"[A-Za-z0-9_-]+"$"#).unwrap().is_match(&etag1), "{etag1}");
    let old = h.send(get("/snippets/old.js", None)).await;
    assert_eq!(&old.body[..], b"export const v = 1");
    let cached = h.send(Request::get("/boot.js").header("if-none-match", &etag1).body(Body::empty()).unwrap()).await;
    assert_eq!(cached.status, StatusCode::NOT_MODIFIED);

    // a rebuild rewrites boot.js, removes old.js and adds new.js under the same server
    std::fs::write(web.join("boot.js"), "console.log('v2')").unwrap();
    std::fs::remove_file(web.join("snippets/old.js")).unwrap();
    std::fs::write(web.join("snippets/new.js"), "export const v = 2").unwrap();
    let updated = h.send(Request::get("/boot.js").header("if-none-match", &etag1).body(Body::empty()).unwrap()).await;
    assert_eq!(updated.status, StatusCode::OK);
    assert_eq!(&updated.body[..], b"console.log('v2')");
    assert_ne!(updated.header("etag").unwrap(), etag1);
    assert_eq!(&h.send(get("/snippets/new.js", None)).await.body[..], b"export const v = 2");
    let removed = h.send(get("/snippets/old.js", None)).await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND);
    assert_eq!(removed.header("cache-control"), Some("no-store"));

    // `.br` sidecars, source maps and paths out of the directory are never served
    std::fs::write(web.join("boot.js.br"), "x").unwrap();
    std::fs::write(web.join("boot.js.map"), "{}").unwrap();
    std::fs::write(h.dir.path().join("secret.txt"), "secret").unwrap();
    for route in ["/boot.js.br", "/boot.js.map", "/%2e%2e/secret.txt", "/..%2fsecret.txt", "/snippets/..%2f..%2fsecret.txt"] {
        let r = h.send(get(route, None)).await;
        assert!(!String::from_utf8_lossy(&r.body).contains("secret") && r.body != b"x"[..], "{route}");
    }
    assert!(h.send(get("/boot.js.br", None)).await.body.starts_with(b"<html>"));
}

#[tokio::test]
async fn empty_web_ui_answers_404_before_auth() {
    // An ocd built without the archive serves like an upstream `--skip-web-ui` build.
    let dir = tempfile::tempdir().unwrap();
    let h = web_ui_harness(oc_server::webui::WebUi::empty().into(), dir);
    for (method, route, no_store) in [
        ("GET", "/", false),
        ("GET", "/index.html", false),
        ("GET", "/deep/route", false),
        ("POST", "/", false),
        ("HEAD", "/", false),
        ("GET", "/_assets/app.js", true),
        ("GET", "/icons/a.png", true),
    ] {
        let r = h.send(Request::builder().method(method).uri(route).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} {route}");
        assert!(r.body.is_empty());
        assert!(r.header("www-authenticate").is_none());
        assert_eq!(r.header("cache-control"), if no_store { Some("no-store") } else { None });
        assert_eq!(r.header("vary"), Some("Origin"));
    }
    assert_eq!(h.send(get("/api/info", None)).await.status, StatusCode::UNAUTHORIZED);
    // the archive the upstream build embeds for `--skip-web-ui` decodes to the same thing
    let skip = oc_server::webui::WebUi::from_archive(oc_server::webui::WebUi::encode_archive(&[]).into()).unwrap();
    assert!(skip.is_empty());
}

#[tokio::test]
async fn web_ui_bodies_are_unsized_on_the_wire() {
    // Upstream's Node server writes web UI responses chunked (HEAD: no length); so does ocd.
    let dir = tempfile::tempdir().unwrap();
    let archive = oc_server::webui::WebUi::encode_archive(&[("index.html", &br(THEME_HTML))]);
    let mut opts = options(Some(PASSWORD), dir.path().to_str().unwrap());
    opts.hostname = "127.0.0.1".into();
    opts.port = Some(0);
    opts.web_ui = Some(oc_server::webui::WebUi::from_archive(archive.into()).unwrap().into());
    let server = oc_server::serve(Mock::new(), opts).await.unwrap();
    let client = reqwest::Client::builder().no_gzip().no_brotli().no_deflate().build().unwrap();
    let r = client.get(format!("{}/deep", server.url())).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers().get("transfer-encoding").map(|v| v.to_str().unwrap()), Some("chunked"));
    assert!(r.headers().get("content-length").is_none());
    assert_eq!(&r.bytes().await.unwrap()[..], THEME_HTML);
    let r = client.head(format!("{}/deep", server.url())).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("content-length").is_none());
    let r = client.get(format!("{}/_assets/gone.js", server.url())).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(r.headers().get("content-length").is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn api_vary_matches_node_compression() {
    let h = harness(Some(PASSWORD));
    // compressible JSON: `Origin, Accept-Encoding`, whatever the size, compressed or not
    let r = h.send(Request::get("/api/session").header("authorization", basic(PASSWORD)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.header("vary"), Some("Origin, Accept-Encoding"));
    // A catalog answer's ETag names what it varies by (2.6.4), before CORS's `Origin`.
    let r = h.send(Request::get("/api/project").header("authorization", basic(PASSWORD)).body(Body::empty()).unwrap()).await;
    assert_eq!(r.header("vary"), Some("Accept-Encoding, Authorization, X-OpenCode-Directory, Origin"));
    let r = h
        .send(Request::get("/openapi.json").header("authorization", basic(PASSWORD)).header("accept-encoding", "br").body(Body::empty()).unwrap())
        .await;
    assert_eq!(r.header("content-encoding"), Some("br"));
    assert_eq!(r.header("vary"), Some("Origin, Accept-Encoding"));
    let r = h.send(get("/api/info", None)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.header("vary"), Some("Origin, Accept-Encoding"));
}

#[tokio::test]
async fn json_responses_are_compressed() {
    let h = harness(Some(PASSWORD));
    let r = h
        .send(
            Request::get("/openapi.json")
                .header("authorization", basic(PASSWORD))
                .header("accept-encoding", "br")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.header("content-encoding"), Some("br"));
    // Compressed in one piece, with its compressed length, as upstream sends it.
    assert_eq!(r.header("content-length"), Some(r.body.len().to_string().as_str()));
    // small bodies are not
    let r = h
        .send(
            Request::get("/api/project")
                .header("authorization", basic(PASSWORD))
                .header("accept-encoding", "br")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(r.header("content-encoding").is_none());
}

// etag.test.ts (2.6.4, #72725): the catalog `GET`s carry a weak ETag of their uncompressed bytes, `no-cache` and
// the merged `Vary`, answer a matching `If-None-Match` with a bodiless 304 (never compressed), `HEAD` too; other
// routes, other methods and failures get none; CORS exposes `etag` and `vary`.
#[tokio::test]
async fn catalog_etags_and_revalidation() {
    let h = harness(Some(PASSWORD));
    let get = |uri: &str, headers: &[(&str, &str)]| {
        let mut b = Request::get(uri).header("authorization", basic(PASSWORD));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::empty()).unwrap()
    };
    let first = h.send(get("/api/project", &[("origin", "http://localhost:3001")])).await;
    assert_eq!(first.status, 200);
    let etag = first.header("etag").unwrap().to_string();
    assert!(etag.starts_with("W/\"") && etag.ends_with('"') && etag.len() == 47, "{etag}");
    let digest = {
        use base64::Engine;
        use sha2::Digest;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&first.body))
    };
    assert_eq!(etag, format!("W/\"{digest}\""));
    assert_eq!(first.header("cache-control"), Some("no-cache"));
    assert_eq!(first.header("access-control-expose-headers"), Some("etag,vary"));
    assert_eq!(first.header("access-control-allow-origin"), Some("http://localhost:3001"));

    let strong = etag[2..].to_string();
    for value in [etag.clone(), strong.clone(), "*".into(), format!("\"other\", {etag}"), format!("w/{strong}")] {
        let hit = h.send(get("/api/project", &[("if-none-match", &value), ("accept-encoding", "gzip")])).await;
        assert_eq!(hit.status, 304, "{value}");
        assert!(hit.body.is_empty());
        assert_eq!(hit.header("etag"), Some(etag.as_str()));
        assert_eq!(hit.header("cache-control"), Some("no-cache"));
        assert_eq!(hit.header("vary"), Some("Accept-Encoding, Authorization, X-OpenCode-Directory, Origin"));
        assert!(hit.header("content-encoding").is_none() && hit.header("content-type").is_none());
    }
    let miss = h.send(get("/api/project", &[("if-none-match", "W/\"different\"")])).await;
    assert_eq!(miss.status, 200);
    assert_eq!(miss.body, first.body);

    // `HEAD` carries the same validators, and revalidates.
    let head = h.send(Request::head("/api/project").header("authorization", basic(PASSWORD)).body(Body::empty()).unwrap()).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.header("etag"), Some(etag.as_str()));
    assert_eq!(head.header("content-length"), Some(first.body.len().to_string().as_str()));
    assert!(head.body.is_empty());
    let head = h
        .send(Request::head("/api/project").header("authorization", basic(PASSWORD)).header("if-none-match", &etag).body(Body::empty()).unwrap())
        .await;
    assert_eq!(head.status, 304);

    // The answer depends on the location, and so does its tag.
    let (a, b) = (h.dir.path().join("a"), h.dir.path().join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let other = h.send(get("/api/location", &[("x-opencode-directory", &enc(a.to_str().unwrap()))])).await;
    let again = h.send(get("/api/location", &[("x-opencode-directory", &enc(b.to_str().unwrap()))])).await;
    assert_eq!((other.status, again.status), (StatusCode::OK, StatusCode::OK), "{:?}", String::from_utf8_lossy(&other.body));
    assert!(other.header("etag").is_some() && again.header("etag").is_some());
    assert_ne!(other.header("etag"), again.header("etag"));

    // Not a catalog path, not a 200: no tag. A preflight may ask for `If-None-Match`.
    for uri in ["/api/session", "/api/agent/missing", "/api/project/p1"] {
        let r = h.send(get(uri, &[])).await;
        assert!(r.header("etag").is_none(), "{uri}");
        assert_eq!(r.header("access-control-expose-headers"), Some("etag,vary"), "{uri}");
    }
    let preflight = h
        .send(
            Request::builder()
                .method("OPTIONS")
                .uri("/api/config")
                .header("origin", "http://localhost:3001")
                .header("access-control-request-method", "GET")
                .header("access-control-request-headers", "if-none-match")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(preflight.status, 204);
    assert_eq!(preflight.header("access-control-allow-headers"), Some("if-none-match"));
    assert_eq!(preflight.header("access-control-expose-headers"), Some("etag,vary"));
    let unauthorized = h.send(Request::get("/api/project").body(Body::empty()).unwrap()).await;
    assert_eq!(unauthorized.status, 401);
    assert!(unauthorized.header("etag").is_none());
}

#[test]
fn every_operation_is_routed_once() {
    assert_eq!(oc_server::OPS.len(), 214);
    let mut seen = std::collections::HashSet::new();
    for op in oc_server::OPS {
        assert!(seen.insert((op.method, op.path)), "{} {}", op.method, op.path);
    }
}

/// `media.test.ts`: immutable caching, strong ETags, 304s, always a download (2.2.7), the real type only for images.
#[tokio::test]
async fn media_get_headers_and_conditional_requests() {
    let h = harness(Some(PASSWORD));
    h.handle.set_ready();
    let png = format!("a{}", "0".repeat(63));
    let r = h.get(&format!("/api/experimental/media/{png}")).await;
    assert_eq!(r.status, 200);
    assert_eq!(&r.body[..], b"png");
    assert_eq!(r.header("content-type"), Some("image/png"));
    assert_eq!(r.header("cache-control"), Some("private, max-age=31536000, immutable"));
    assert_eq!(r.header("etag"), Some(format!("\"{png}\"").as_str()));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("content-security-policy"), Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox"));
    assert_eq!(r.header("content-disposition"), Some("attachment"));

    for inm in [format!("\"{png}\""), format!("W/\"{png}\""), format!("\"x\", w/\"{png}\""), "*".to_string()] {
        let r = h
            .send(
                Request::get(format!("/api/experimental/media/{png}"))
                    .header("authorization", basic(PASSWORD))
                    .header("if-none-match", inm.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 304, "{inm}");
        assert!(r.body.is_empty());
        assert_eq!(r.header("etag"), Some(format!("\"{png}\"").as_str()));
    }

    let html = format!("b{}", "0".repeat(63));
    let r = h.get(&format!("/api/experimental/media/{html}")).await;
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(r.header("content-disposition"), Some("attachment"));

    let missing = "c".repeat(64);
    let r = h.get(&format!("/api/experimental/media/{missing}")).await;
    assert_eq!(r.status, 404);
    assert_eq!(
        r.json(),
        json!({"_tag":"FileNotFoundError","path":format!("/api/experimental/media/{missing}"),"message":format!("Media blob not found: {missing}")})
    );

    let r = h.get("/api/experimental/media/ABC").await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["kind"], "Params");
}

#[tokio::test]
async fn server_info_reports_the_hostname_once_ready() {
    let h = harness(Some(PASSWORD));
    let v = h.get("/api/info").await.json();
    let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    match oc_server::context::machine_hostname() {
        Some(name) => {
            assert_eq!(v["hostname"], json!(name));
            assert_eq!(keys, vec!["version", "pid", "hostname", "urls", "paths", "capabilities"]);
        }
        None => assert!(v.get("hostname").is_none()),
    }
}

#[tokio::test]
async fn array_query_parameters_repeat_or_promote() {
    let h = harness(Some(PASSWORD));
    h.handle.set_ready();
    // model.list is not implemented by the mock (500), but decoding happens first
    let r = h.get(&format!("/api/model?location%5Bdirectory%5D={}&types=chat&types=image", enc(&h.dir()))).await;
    assert_eq!(r.status, 500);
}

/// `request-site.test.ts` (2.2.7): other sites may neither open API URLs as pages nor call the API from a disallowed
/// origin; the 403 comes before auth and carries CORS headers. Native clients, same-origin pages and pairing links pass.
#[tokio::test]
async fn cross_site_api_requests_are_forbidden() {
    let h = harness(Some(PASSWORD));
    h.handle.set_ready();
    let send = |path: &str, pairs: &[(&'static str, &'static str)], auth: bool| {
        let mut b = Request::get(path.to_string()).header("host", "127.0.0.1:4096");
        if auth {
            b = b.header("authorization", basic(PASSWORD));
        }
        for (k, v) in pairs {
            b = b.header(*k, *v);
        }
        b.body(Body::empty()).unwrap()
    };
    let navigate = |site: &'static str| [("sec-fetch-site", site), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")];
    for (site, status) in [("cross-site", 403), ("same-site", 403), ("same-origin", 200), ("none", 200)] {
        let r = h.send(send("/api/fs/read/hello.txt", &navigate(site), true)).await;
        assert_eq!(r.status.as_u16(), status, "{site}");
    }
    let r = h.send(send("/api/path", &navigate("cross-site"), false)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({"_tag": "ForbiddenError", "message": "Cross-site requests to the API are not allowed"}));
    let cors = |origin: &'static str| [("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "cors"), ("origin", origin)];
    let r = h.send(send("/api/fs/read/hello.txt", &cors("https://app.opencode.ai"), true)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("access-control-allow-origin"), Some("https://app.opencode.ai"));
    assert_eq!(h.send(send("/api/fs/read/hello.txt", &cors("https://example.com"), true)).await.status, StatusCode::FORBIDDEN);
    let media = [("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "video")];
    assert_eq!(h.send(send("/api/fs/read/hello.txt", &media, true)).await.status, StatusCode::OK);
    // 2.6.4: a pairing link opened from elsewhere goes to the web app; redeemed as JSON, an expired code is a 401.
    let r = h.send(send("/auth/connect/expired", &[navigate("cross-site")[0], navigate("cross-site")[1], ("accept", "text/html")], false)).await;
    assert_eq!(r.status, StatusCode::FOUND);
    assert_eq!(r.header("location"), Some("/#pair=expired"));
    let r = h.send(send("/auth/connect/expired", &[navigate("cross-site")[0], navigate("cross-site")[1], ("accept", "application/json")], false)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// 2.4.3 `handlers/skill.ts` `skill.file`: the path after `/file/` as `new URL(...).pathname` has it (dot segments
/// resolved), percent-decoded; a malformed escape is a 404 naming the raw path. The body is the file's bytes as
/// `application/octet-stream`, and `SkillLoadError` is a 502.
#[tokio::test]
async fn skill_file_route() {
    let h = harness(Some(PASSWORD));
    h.handle.set_ready();
    let r = h.get("/api/experimental/skill/pdf/file/references/FORMS%20v2.md").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(&r.body[..], b"pdf:references/FORMS v2.md");
    let (op, _, req) = h.mock.last_call();
    assert_eq!(op, "experimental.skill.file");
    assert!(req.contains("raw: \"references/FORMS%20v2.md\""), "{req}");
    let r = h.get("/api/experimental/skill/pdf/file/a/../SKILL.md").await;
    assert_eq!(&r.body[..], b"pdf:SKILL.md");
    // A path that does not decode matches no route: an empty 404.
    let r = h.get("/api/experimental/skill/pdf/file/%E0%A4%A").await;
    assert_eq!((r.status.as_u16(), r.body.len()), (404, 0));
    // `/file` and `/file/` name the empty path; a trailing slash stays in it.
    for path in ["/api/experimental/skill/pdf/file", "/api/experimental/skill/pdf/file/"] {
        assert_eq!(&h.get(path).await.body[..], b"pdf:", "{path}");
    }
    assert_eq!(&h.get("/api/experimental/skill/pdf/file/a.md/").await.body[..], b"pdf:a.md/");
    let r = h.get("/api/experimental/skill/gone/file/SKILL.md").await;
    assert_eq!(r.status, 404);
    assert_eq!(r.json(), json!({"_tag": "SkillNotFoundError", "skill": "gone", "message": "Skill not found: gone"}));
    let r = h.get("/api/experimental/skill/remote/file/SKILL.md").await;
    assert_eq!(r.status, 502);
    assert_eq!(
        r.json(),
        json!({"_tag": "SkillLoadError", "skill": "remote", "message": "Failed to load SKILL.md of skill remote: offline"})
    );
}

fn tunnel_request(auth: bool, upgrade: bool, ticket: Option<&str>, uri: &str, origin: Option<&str>) -> Request<Body> {
    let mut b = Request::get(uri);
    if auth {
        b = b.header("authorization", basic(PASSWORD));
    }
    if upgrade {
        b = b
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
    }
    if let Some(ticket) = ticket {
        b = b
            .header("x-opencode-browser-ticket", ticket)
            .header("x-opencode-browser-session", "ses_1")
            .header("x-opencode-browser-connection", "c1")
            .header("x-opencode-browser-protocol", "1");
    }
    if let Some(origin) = origin {
        b = b.header("origin", origin);
    }
    b.body(Body::empty()).unwrap()
}

/// 2.4.3 `experimental.browser.tunnel` with `browser_stream_tunnel` off (a release build): an upgrade carrying a ticket
/// header skips the credential check, but no ticket is ever issued, so it is an empty 403; a plain request needs
/// credentials and is an empty 400; a disallowed origin, a ticket in the query or no ticket are 403s.
#[tokio::test]
async fn browser_tunnel_route_without_tickets() {
    let h = harness(Some(PASSWORD));
    h.handle.set_ready();
    let path = "/api/experimental/browser/tunnel";
    let r = h.send(tunnel_request(false, false, None, path, None)).await;
    assert_eq!(r.status, 401);
    let r = h.send(tunnel_request(false, true, None, path, None)).await;
    assert_eq!(r.status, 401);
    let r = h.send(tunnel_request(false, true, Some("t"), path, None)).await;
    assert_eq!((r.status.as_u16(), r.body.len()), (403, 0));
    let r = h.send(tunnel_request(false, true, Some("t"), &format!("{path}?x=1"), None)).await;
    assert_eq!(r.status, 403);
    let r = h.send(tunnel_request(true, false, Some("t"), path, None)).await;
    assert_eq!((r.status.as_u16(), r.body.len()), (400, 0));
    let r = h.send(tunnel_request(true, true, None, path, None)).await;
    assert_eq!(r.status, 403);
    let r = h.send(tunnel_request(true, true, Some("t"), &format!("{path}?ticket=t"), None)).await;
    assert_eq!(r.status, 403);
    let r = h.send(tunnel_request(true, false, None, path, Some("https://evil.example"))).await;
    assert_eq!((r.status.as_u16(), r.body.len()), (403, 0));
    // The bypass is only for this exact path.
    let r = h.send(tunnel_request(false, true, Some("t"), &format!("{path}/"), None)).await;
    assert_eq!(r.status, 401);
}
