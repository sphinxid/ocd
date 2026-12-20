//! Weak ETags on the catalog `GET`s (2.6.4's `middleware/etag.ts`, #72725), and the gzip event stream
//! (`compressEventStream` in `process.ts`, #72717).
//!
//! Both sit inside compression, as upstream's do: an ETag is the digest of the uncompressed bytes, and a 304 skips
//! compression.

use std::io::Write;
use std::sync::LazyLock;

use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use regex::Regex;
use sha2::{Digest, Sha256};

const MAX_ETAG_BYTES: usize = 2 * 1024 * 1024;
const VARY_HEADERS: [&str; 3] = ["Accept-Encoding", "Authorization", "X-OpenCode-Directory"];
const CACHEABLE_PATHS: [&str; 8] =
    ["/api/config", "/api/config/shell", "/api/model", "/api/provider", "/api/agent", "/api/skill", "/api/project", "/api/location"];

static NO_STORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s,])no-store(?:$|[\s,=;])").expect("regex"));

fn header_str<'a>(headers: &'a HeaderMap, name: header::HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `isJsonContentType`: `application/json` or any `+json` type.
fn is_json(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let media = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media == "application/json" || media.ends_with("+json")
}

fn strip_weak(tag: &str) -> &str {
    let t = tag.trim();
    t.strip_prefix("W/").or_else(|| t.strip_prefix("w/")).unwrap_or(t)
}

/// `matchesIfNoneMatch`: RFC 9110's weak comparison over `*` or a list of entity tags; a malformed list matches
/// nothing.
pub(crate) fn matches_if_none_match(header: Option<&str>, etag: &str) -> bool {
    let Some(header) = header else { return false };
    let s = header.trim();
    if s == "*" {
        return true;
    }
    let target = strip_weak(etag);
    let b = s.as_bytes();
    let mut matched = false;
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if matches!(b[i], b'W' | b'w') && b.get(i + 1) == Some(&b'/') {
            i += 2;
        }
        if b.get(i) != Some(&b'"') {
            return false;
        }
        let Some(close) = s[i + 1..].find('"').map(|p| p + i + 1) else { return false };
        if &s[i..=close] == target {
            matched = true;
        }
        i = close + 1;
        while i < b.len() && matches!(b[i], b' ' | b'\t') {
            i += 1;
        }
        if i < b.len() {
            if b[i] != b',' {
                return false;
            }
            i += 1;
        }
    }
    matched
}

/// `mergeVary`: the existing members, then those of [`VARY_HEADERS`] not named yet; `*` stays `*`.
pub(crate) fn merge_vary(existing: Option<&str>) -> String {
    let Some(existing) = existing.filter(|e| !e.trim().is_empty()) else { return VARY_HEADERS.join(", ") };
    let mut tokens: Vec<String> = existing.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    let mut seen: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    if seen.iter().any(|t| t == "*") {
        return "*".to_string();
    }
    for h in VARY_HEADERS {
        let lower = h.to_ascii_lowercase();
        if !seen.contains(&lower) {
            tokens.push(h.to_string());
            seen.push(lower);
        }
    }
    tokens.join(", ")
}

/// `W/"<sha256 base64url>"` of the bytes.
pub(crate) fn weak_etag(bytes: &[u8]) -> String {
    format!("W/\"{}\"", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(bytes)))
}

fn set(headers: &mut HeaderMap, name: header::HeaderName, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(name, v);
    }
}

/// `etagMiddleware`: a weak ETag, `Cache-Control: no-cache` (unless set) and the merged `Vary` on a buffered JSON
/// 200 of at most 2 MiB answering `GET` or `HEAD` on one of the catalog paths, and a bodiless 304 on a matching
/// `If-None-Match`. Skipped: an answer that has an ETag or an encoding already, `no-store`, a stream.
pub(crate) async fn etag(mut req: Request, next: Next) -> Response {
    let head = req.method() == Method::HEAD;
    if !(head || req.method() == Method::GET) || !CACHEABLE_PATHS.contains(&req.uri().path()) {
        return next.run(req).await;
    }
    let if_none_match = header_str(req.headers(), header::IF_NONE_MATCH).map(str::to_string);
    // The router strips a `HEAD` answer's body; upstream hashes the body its `GET` handler built, so ask for that.
    if head {
        *req.method_mut() = Method::GET;
    }
    let res = next.run(req).await;
    let finish = |res: Response| if head { strip_body(res) } else { res };
    let h = res.headers();
    if res.status() != StatusCode::OK || h.contains_key(header::ETAG) || h.contains_key(header::CONTENT_ENCODING) {
        return finish(res);
    }
    let cache_control = header_str(h, header::CACHE_CONTROL).map(str::to_string);
    if cache_control.as_deref().is_some_and(|cc| NO_STORE.is_match(cc)) || !is_json(header_str(h, header::CONTENT_TYPE)) {
        return finish(res);
    }
    // A buffered body has an exact size; a stream has none.
    match res.body().size_hint().exact() {
        Some(n) if n as usize <= MAX_ETAG_BYTES => {}
        _ => return finish(res),
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_ETAG_BYTES).await else {
        return finish(Response::from_parts(parts, Body::empty()));
    };
    let tag = weak_etag(&bytes);
    let vary = merge_vary(header_str(&parts.headers, header::VARY));
    let cache_control = cache_control.unwrap_or_else(|| "no-cache".to_string());
    if matches_if_none_match(if_none_match.as_deref(), &tag) {
        let mut not_modified = StatusCode::NOT_MODIFIED.into_response();
        let h = not_modified.headers_mut();
        set(h, header::ETAG, &tag);
        set(h, header::CACHE_CONTROL, &cache_control);
        set(h, header::VARY, &vary);
        not_modified.extensions_mut().insert(crate::webui::Bodiless);
        return not_modified;
    }
    set(&mut parts.headers, header::ETAG, &tag);
    set(&mut parts.headers, header::CACHE_CONTROL, &cache_control);
    parts.headers.remove(header::VARY);
    set(&mut parts.headers, header::VARY, &vary);
    finish(Response::from_parts(parts, Body::from(bytes)))
}

/// What the router does to a `HEAD` answer: the length of the body it would have sent, and no body.
fn strip_body(res: Response) -> Response {
    let (mut parts, body) = res.into_parts();
    if let Some(n) = body.size_hint().exact()
        && !parts.headers.contains_key(header::CONTENT_LENGTH)
        && !parts.headers.contains_key(header::TRANSFER_ENCODING)
    {
        parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(n));
    }
    Response::from_parts(parts, Body::empty())
}

static ACCEPT_ENCODING_MEMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([a-z0-9!#$%&'*+.^_`|~-]+)(?:;q=(0(?:\.[0-9]{0,3})?|1(?:\.0{0,3})?))?$").expect("regex")
});
static PARAM_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]*;[ \t]*").expect("regex"));

/// `acceptsExplicitGzip`: `Accept-Encoding` names `gzip` with a quality above 0; `*` or `br` alone don't count, and a
/// member that isn't a token with an optional `q` spoils the whole header.
pub(crate) fn accepts_explicit_gzip(header: Option<&str>) -> bool {
    let Some(header) = header else { return false };
    let mut quality: Option<f64> = None;
    for part in header.split(',') {
        let member = PARAM_SPACE.replace_all(&part.trim().to_ascii_lowercase(), ";").into_owned();
        if member.is_empty() {
            continue;
        }
        let Some(m) = ACCEPT_ENCODING_MEMBER.captures(&member) else { return false };
        if &m[1] == "gzip" {
            quality = Some(m.get(2).map_or(1.0, |q| q.as_str().parse().unwrap_or(0.0)));
        }
    }
    quality.is_some_and(|q| q > 0.0)
}

/// `varyWithAcceptEncoding`.
fn vary_with_accept_encoding(vary: Option<&str>) -> String {
    match vary {
        None => "Accept-Encoding".to_string(),
        Some(v) => {
            let members: Vec<String> = v.split(',').map(|m| m.trim().to_ascii_lowercase()).collect();
            if members.iter().any(|m| m == "*" || m == "accept-encoding") { v.to_string() } else { format!("{v}, Accept-Encoding") }
        }
    }
}

/// `compressEventStream`: `/api/event` keeps `no-transform` (so proxies don't buffer it), which ordinary
/// compression skips. Every 200 event stream gets `Vary: Accept-Encoding`; a client that explicitly accepts `gzip`
/// gets it gzipped (level 6), each write flushed so every event arrives as it is sent.
pub(crate) async fn event_gzip(req: Request, next: Next) -> Response {
    if req.method() != Method::GET || req.uri().path() != "/api/event" {
        return next.run(req).await;
    }
    let gzip = accepts_explicit_gzip(header_str(req.headers(), header::ACCEPT_ENCODING));
    let res = next.run(req).await;
    let h = res.headers();
    let event_stream = header_str(h, header::CONTENT_TYPE)
        .is_some_and(|ct| ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/event-stream"));
    if res.status() != StatusCode::OK || h.contains_key(header::CONTENT_ENCODING) || !event_stream {
        return res;
    }
    let vary = vary_with_accept_encoding(header_str(h, header::VARY));
    let (mut parts, body) = res.into_parts();
    parts.headers.remove(header::VARY);
    set(&mut parts.headers, header::VARY, &vary);
    if !gzip {
        return Response::from_parts(parts, body);
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    Response::from_parts(parts, Body::from_stream(gzip_stream(body)))
}

/// Gzip a body chunk by chunk, sync-flushing after each (zlib's `Z_SYNC_FLUSH`), the trailer when it ends.
fn gzip_stream(body: Body) -> impl futures::Stream<Item = Result<Bytes, axum::Error>> + Send {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let encoder = Some(GzEncoder::new(Vec::new(), Compression::new(6)));
    futures::stream::unfold((body.into_data_stream(), encoder), |(mut stream, mut encoder)| async move {
        let enc = encoder.as_mut()?;
        match stream.next().await {
            Some(Ok(chunk)) => {
                let out = enc.write_all(&chunk).and_then(|_| enc.flush()).map(|_| Bytes::from(std::mem::take(enc.get_mut())));
                Some((out.map_err(axum::Error::new), (stream, encoder)))
            }
            Some(Err(e)) => Some((Err(e), (stream, None))),
            None => {
                let out = encoder.take()?.finish().map(Bytes::from).map_err(axum::Error::new);
                Some((out, (stream, None)))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match() {
        let etag = weak_etag(br#"{"data":[{"id":"m1"}]}"#);
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'));
        let strong = &etag[2..];
        for hit in [etag.clone(), strong.to_string(), "*".into(), format!("\"other\", {etag}"), format!("w/{strong}")] {
            assert!(matches_if_none_match(Some(&hit), &etag), "{hit}");
        }
        assert!(matches_if_none_match(Some(&format!("\"a,*,b\", {etag}")), &etag));
        for miss in [
            "W/\"different\"".to_string(),
            "W/\"a,*,b\"".into(),
            "\"foo, bar\"".into(),
            "\"unclosed, *".into(),
            format!("{etag}, \"unclosed"),
            "\"other\", *".into(),
            "\"a\" \"b\"".into(),
        ] {
            assert!(!matches_if_none_match(Some(&miss), &etag), "{miss}");
        }
        assert!(!matches_if_none_match(None, &etag));
    }

    #[test]
    fn vary() {
        assert_eq!(merge_vary(None), "Accept-Encoding, Authorization, X-OpenCode-Directory");
        assert_eq!(merge_vary(Some(" ")), "Accept-Encoding, Authorization, X-OpenCode-Directory");
        assert_eq!(merge_vary(Some("Origin, accept-encoding")), "Origin, accept-encoding, Authorization, X-OpenCode-Directory");
        assert_eq!(merge_vary(Some("Origin, *")), "*");
        assert_eq!(vary_with_accept_encoding(None), "Accept-Encoding");
        assert_eq!(vary_with_accept_encoding(Some("Origin")), "Origin, Accept-Encoding");
        assert_eq!(vary_with_accept_encoding(Some("accept-encoding")), "accept-encoding");
        assert_eq!(vary_with_accept_encoding(Some("*")), "*");
    }

    #[test]
    fn explicit_gzip() {
        for yes in ["gzip", "gzip, deflate, br", "br;q=1, gzip;q=0.5", "GZIP", "gzip ; q=0.001", "deflate,gzip;q=1.000"] {
            assert!(accepts_explicit_gzip(Some(yes)), "{yes}");
        }
        for no in ["gzip;q=0", "*", "br", "identity", "gzip;q=0.000", "gzip;q=2", "gzip;level=1", "gzip, x y", "", "gzip, gzip;q=0"] {
            assert!(!accepts_explicit_gzip(Some(no)), "{no}");
        }
        assert!(!accepts_explicit_gzip(None));
    }

    #[test]
    fn json_types() {
        assert!(is_json(Some("application/json")));
        assert!(is_json(Some("Application/JSON; charset=utf-8")));
        assert!(is_json(Some("application/problem+json")));
        assert!(!is_json(Some("text/plain")));
        assert!(!is_json(None));
        assert!(NO_STORE.is_match("private, no-store"));
        assert!(NO_STORE.is_match("No-Store"));
        assert!(!NO_STORE.is_match("no-storex"));
    }

    #[tokio::test]
    async fn gzip_flushes_each_chunk() {
        use flate2::read::MultiGzDecoder;
        use std::io::Read;
        let chunks: Vec<Result<Bytes, std::io::Error>> =
            vec![Ok(Bytes::from_static(b"data: one\n\n")), Ok(Bytes::from_static(b"data: two\n\n"))];
        let body = Body::from_stream(futures::stream::iter(chunks));
        let out: Vec<Bytes> = gzip_stream(body).map(|r| r.unwrap()).collect().await;
        assert_eq!(out.len(), 3, "one block per chunk, then the trailer");
        // What has arrived after the first chunk already decodes to the first event.
        let mut partial = flate2::read::GzDecoder::new(&out[0][..]);
        let mut first = vec![0u8; 11];
        partial.read_exact(&mut first).unwrap();
        assert_eq!(first, b"data: one\n\n");
        let all: Vec<u8> = out.iter().flat_map(|b| b.to_vec()).collect();
        let mut text = String::new();
        MultiGzDecoder::new(&all[..]).read_to_string(&mut text).unwrap();
        assert_eq!(text, "data: one\n\ndata: two\n\n");
    }
}
