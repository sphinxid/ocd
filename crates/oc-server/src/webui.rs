//! Static web UI serving (spec 06 §10.5, upstream `packages/cli/src/services/web-ui.ts`): SPA
//! fallback, CSP, brotli passthrough, strong ETags with `no-cache` revalidation (2.6.4: Rune Web's
//! file names carry no hash, so nothing is cached as immutable).
//!
//! Assets come from either an archive (`packages/cli/src/app-archive.ts`: `[u32 LE indexLen][JSON
//! {"path":[offset,len]}][brotli bodies]`, offsets relative to the body) or a plain directory (a
//! Rune Web build, like upstream's `OPENCODE_WEB_DIR`), whose files are read when requested so a
//! rebuild shows without a restart.

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, bail};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use bytes::Bytes;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::app::App;

/// Where [`crate::ServerOptions::web_ui`] comes from.
#[derive(Debug, Clone)]
pub enum WebUiSource {
    /// An archive file or a directory, loaded when the server starts.
    Path(PathBuf),
    /// Assets already loaded (e.g. an archive embedded in the binary).
    Loaded(Arc<WebUi>),
}

impl From<PathBuf> for WebUiSource {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<WebUi> for WebUiSource {
    fn from(ui: WebUi) -> Self {
        Self::Loaded(Arc::new(ui))
    }
}

/// Loaded web UI assets.
pub struct WebUi {
    /// Brotli-compressed bytes from an archive.
    assets: HashMap<String, Bytes>,
    /// A directory read on demand (upstream's `diskAssets`).
    dir: Option<PathBuf>,
    mime: fn(&str) -> String,
    /// ETags of archive assets (they never change), by name and encoding.
    etags: Mutex<HashMap<(String, bool), String>>,
}

impl fmt::Debug for WebUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebUi").field("assets", &self.assets.len()).field("dir", &self.dir).finish()
    }
}

/// `FSUtil.mimeType` stand-in: extension lookup, `application/octet-stream` when unknown. Callers
/// with upstream's exact `mime-types` table install it with [`WebUi::with_mime`].
fn default_mime(name: &str) -> String {
    mime_guess::from_path(name).first_raw().unwrap_or("application/octet-stream").to_string()
}

impl WebUi {
    /// No assets: every non-API path answers `404` (upstream with an empty embedded archive,
    /// i.e. a build made with `--skip-web-ui`).
    pub fn empty() -> Self {
        Self::new(HashMap::new(), None)
    }

    fn new(assets: HashMap<String, Bytes>, dir: Option<PathBuf>) -> Self {
        Self { assets, dir, mime: default_mime, etags: Mutex::new(HashMap::new()) }
    }

    /// Load from an archive file or an existing directory.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if path.is_dir() {
            return Ok(Self::dir(path));
        }
        let data = std::fs::read(path).with_context(|| format!("reading web UI archive {}", path.display()))?;
        Self::from_archive(Bytes::from(data))
    }

    /// Serve the files of `root`, read when requested (upstream `diskAssets`): files a rebuild adds, removes or
    /// rewrites show at once, and a directory that doesn't exist yet serves nothing until it does. `.br` and
    /// `.map` files are left out, and nothing outside `root` is reachable.
    pub fn dir(root: &Path) -> Self {
        let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        Self::new(HashMap::new(), Some(root))
    }

    /// Decode an in-memory archive (`Bytes::from_static` keeps an embedded one zero-copy).
    pub fn from_archive(archive: Bytes) -> anyhow::Result<Self> {
        if archive.len() < 4 {
            bail!("web UI archive is truncated");
        }
        let len = u32::from_le_bytes([archive[0], archive[1], archive[2], archive[3]]) as usize;
        let body = 4 + len;
        if archive.len() < body {
            bail!("web UI archive index is truncated");
        }
        let index: HashMap<String, (usize, usize)> = serde_json::from_slice(&archive[4..body]).context("web UI archive index")?;
        let mut assets = HashMap::new();
        for (key, (offset, size)) in index {
            let start = body + offset;
            let end = start + size;
            if end > archive.len() {
                bail!("web UI archive entry {key} is out of range");
            }
            assets.insert(key, archive.slice(start..end));
        }
        Ok(Self::new(assets, None))
    }

    /// Use `lookup` (asset path → MIME type) for `content-type`.
    pub fn with_mime(mut self, lookup: fn(&str) -> String) -> Self {
        self.mime = lookup;
        self
    }

    /// Number of assets (for a directory, the files it holds now).
    pub fn len(&self) -> usize {
        match &self.dir {
            Some(root) => count_files(root),
            None => self.assets.len(),
        }
    }

    /// Whether there are no assets.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the asset `key` (path without leading `/`) exists.
    pub fn contains(&self, key: &str) -> bool {
        self.has(key)
    }

    /// Encode assets into the archive format (each body brotli-compressed by the caller).
    pub fn encode_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut at = 0usize;
        let mut index = serde_json::Map::new();
        for (key, body) in entries {
            index.insert(key.to_string(), serde_json::json!([at, body.len()]));
            at += body.len();
        }
        let index = serde_json::to_vec(&index).unwrap_or_default();
        let mut out = (index.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&index);
        for (_, body) in entries {
            out.extend_from_slice(body);
        }
        out
    }

    fn plain(&self, key: &str) -> Option<Bytes> {
        if let Some(root) = &self.dir {
            return std::fs::read(disk_path(root, key)?).ok().map(Bytes::from);
        }
        let b = self.assets.get(key)?;
        let mut out = Vec::new();
        brotli_decompressor::Decompressor::new(&b[..], 4096).read_to_end(&mut out).ok()?;
        Some(Bytes::from(out))
    }

    fn brotli(&self, key: &str) -> Option<Bytes> {
        self.assets.get(key).cloned()
    }

    fn has(&self, key: &str) -> bool {
        match &self.dir {
            Some(root) => disk_path(root, key).is_some(),
            None => self.assets.contains_key(key),
        }
    }

    /// `etagFor`: `"<first 16 of the base64url SHA-256>"` of the bytes sent, `-br` added for brotli ones. Archive
    /// assets keep theirs; a directory's are computed per request, as its files can change.
    fn etag(&self, name: &str, body: &[u8], brotli: bool) -> String {
        let key = (name.to_string(), brotli);
        if self.dir.is_none()
            && let Some(tag) = self.etags.lock().ok().and_then(|cache| cache.get(&key).cloned())
        {
            return tag;
        }
        let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(body));
        let tag = format!("\"{}{}\"", &digest[..16], if brotli { "-br" } else { "" });
        if self.dir.is_none()
            && let Ok(mut cache) = self.etags.lock()
        {
            cache.insert(key, tag.clone());
        }
        tag
    }

    /// `contentType`: Rune Web's own extensions, else the MIME lookup.
    fn content_type(&self, name: &str) -> String {
        if name.ends_with(".svg.body") {
            return "image/svg+xml; charset=utf-8".into();
        }
        if name.ends_with(".dic") || name.ends_with(".aff") {
            return "text/plain; charset=utf-8".into();
        }
        if name.ends_with(".psbcpack") {
            return "application/octet-stream".into();
        }
        (self.mime)(name)
    }

    /// Serve one request (`path` = URL pathname, not decoded).
    pub(crate) fn serve(&self, method: &Method, path: &str, headers: &HeaderMap) -> Response {
        let key = path.strip_prefix('/').unwrap_or(path);
        let encoded = if key != "index.html" && accepts_brotli(headers) { self.brotli(key) } else { None };
        let exists = encoded.is_some() || self.has(key);
        if is_static_asset_path(key) && !exists {
            let mut res = empty(StatusCode::NOT_FOUND);
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        }
        let name = if exists { key } else { "index.html" };
        if !self.has(name) {
            return empty(StatusCode::NOT_FOUND);
        }
        if method != Method::GET && method != Method::HEAD {
            return empty(StatusCode::METHOD_NOT_ALLOWED);
        }
        let html = name == "index.html";
        let body = match &encoded {
            Some(b) => b.clone(),
            None => match self.plain(name) {
                Some(b) => b,
                None => return empty(StatusCode::NOT_FOUND),
            },
        };
        let etag = self.etag(name, &body, encoded.is_some());
        let not_modified = matches_if_none_match(headers, &etag);
        // Upstream writes the asset without a content-length, so Node's compression applies to
        // every size (no 1 KiB threshold) and the response is chunked; a body without a size hint
        // does the same here.
        let mut res = if not_modified {
            empty(StatusCode::NOT_MODIFIED)
        } else if method == Method::HEAD {
            empty(StatusCode::OK)
        } else {
            (StatusCode::OK, unsized_body(body.clone())).into_response()
        };
        let h = res.headers_mut();
        let ct = self.content_type(name);
        h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&ct).unwrap_or(HeaderValue::from_static("application/octet-stream")));
        // Rune Web's file names carry no hash (app.js, app_bg.wasm, boot.js), so every response revalidates.
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        if let Ok(v) = HeaderValue::from_str(&etag) {
            h.insert(header::ETAG, v);
        }
        let policy = if html { csp_for_html(&String::from_utf8_lossy(&body)) } else { csp("") };
        if let Ok(v) = HeaderValue::from_str(&policy) {
            h.insert(header::CONTENT_SECURITY_POLICY, v);
        }
        h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        if !html && self.brotli(name).is_some() {
            h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        }
        if encoded.is_some() {
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
        }
        res
    }
}

/// A body without a size hint: hyper frames it chunked (or, for `HEAD`, sends no length), as
/// upstream's Node server does for web UI responses.
pub(crate) fn unsized_body(bytes: Bytes) -> axum::body::Body {
    let chunks = if bytes.is_empty() { Vec::new() } else { vec![Ok::<_, std::convert::Infallible>(bytes)] };
    axum::body::Body::from_stream(futures::stream::iter(chunks))
}

/// Response marker: a web UI answer without a body (its unsized body hides that from
/// `size_hint`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bodiless;

fn empty(status: StatusCode) -> Response {
    let mut res = (status, unsized_body(Bytes::new())).into_response();
    res.extensions_mut().insert(Bodiless);
    res
}

/// The file `key` names under `root`: `None` for `.br` and `.map` files, anything that isn't a regular file, and any
/// key that would leave `root`.
fn disk_path(root: &Path, key: &str) -> Option<PathBuf> {
    if key.is_empty() || key.ends_with(".br") || key.ends_with(".map") {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in key.split('/') {
        let mut components = Path::new(part).components();
        match (components.next(), components.next()) {
            (Some(std::path::Component::Normal(c)), None) => path.push(c),
            _ => return None,
        }
    }
    std::fs::metadata(&path).ok().filter(|m| m.is_file()).map(|_| path)
}

fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| {
            let p = entry.path();
            if p.is_dir() {
                count_files(&p)
            } else {
                let name = p.to_string_lossy();
                usize::from(!name.ends_with(".map") && !name.ends_with(".br"))
            }
        })
        .sum()
}

/// `STATIC_ASSET_PREFIXES`, `STATIC_ASSET_FILES` and the split chunks (`SPLIT_CHUNK_WASM`): a missing one is a 404,
/// never the app shell.
fn is_static_asset_path(key: &str) -> bool {
    const PREFIXES: [&str; 10] =
        ["_assets/", "assets/", "fonts/", "i18n/", "icons/", "math/", "plugins/", "snippets/", "sounds/", "spell/"];
    const FILES: [&str; 15] = [
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
        "app.js",
        "app_bg.wasm",
        "boot.js",
        "chunk-loader.js",
        "highlights.wasm",
        "manifest.webmanifest",
        "mermaid.wasm",
        "spell.wasm",
        "split-manifest.json",
        "sw.js",
        "terminal.wasm",
        "themes.json",
        "warm.js",
    ];
    static SPLIT_CHUNK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-z0-9][a-z0-9_-]*(?:\.[a-z0-9][a-z0-9_-]*)?\.[0-9a-f]{12}\.wasm$").expect("regex")
    });
    FILES.contains(&key) || SPLIT_CHUNK.is_match(key) || PREFIXES.iter().any(|p| key.starts_with(p))
}

/// `matchesIfNoneMatch`: `*`, or any listed tag equal to `etag` once a `W/` is dropped.
fn matches_if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) else { return false };
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if value == "*" {
        return true;
    }
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:W/)?"[^"]*""#).expect("regex"));
    let target = etag.strip_prefix("W/").unwrap_or(etag);
    TAG.find_iter(value).any(|m| m.as_str().strip_prefix("W/").unwrap_or(m.as_str()) == target)
}

fn accepts_brotli(headers: &HeaderMap) -> bool {
    let value = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("");
    static Q0: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^q=0(?:\.0*)?$").expect("regex"));
    value.split(',').any(|entry| {
        let parts: Vec<String> = entry.split(';').map(|p| p.trim().to_ascii_lowercase()).collect();
        parts[0] == "br" && !parts[1..].iter().any(|p| Q0.is_match(p))
    })
}

fn csp(hash: &str) -> String {
    let script = if hash.is_empty() { String::new() } else { format!(" 'sha256-{hash}'") };
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'{script}; style-src 'self' 'unsafe-inline'; img-src 'self' data: https: blob:; font-src 'self' data:; media-src 'self' data: blob:; connect-src * data: blob:; worker-src 'self' blob:; frame-src 'self' blob:; object-src 'self' blob:"
    )
}

fn csp_for_html(body: &str) -> String {
    // <script ... id="oc-theme-preload-script" ...> (no src) — the regex crate has no lookahead,
    // so match the open tag and reject `src=` separately.
    static OPEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<script\b([^>]*)>(.*?)</script>"#).expect("regex")
    });
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\bid=(?:"oc-theme-preload-script"|'oc-theme-preload-script')"#).expect("regex"));
    static SRC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bsrc\s*=").expect("regex"));
    for cap in OPEN.captures_iter(body) {
        let attrs = &cap[1];
        if ID.is_match(attrs) && !SRC.is_match(attrs) {
            let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(cap[2].as_bytes()));
            return csp(&hash);
        }
    }
    csp("")
}

/// Whether a path belongs to the API (never served by the web UI).
pub(crate) fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path.starts_with("/auth/") || path == "/openapi.json"
}

/// `URL.parse(request.url, "http://localhost")?.pathname`: dot segments resolved, `\\` read as `/`; `None` when the
/// target does not parse.
pub(crate) fn pathname(path_and_query: &str) -> Option<String> {
    static BASE: LazyLock<url::Url> = LazyLock::new(|| url::Url::parse("http://localhost").expect("base url"));
    BASE.join(path_and_query).ok().map(|u| u.path().to_string())
}

/// Middleware: serve non-API paths from the web UI before auth/readiness. A target that starts with `//` or does not
/// parse goes to the API (2.4.5, #68360).
pub(crate) async fn web_ui(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let Some(ui) = &app.web_ui else { return next.run(req).await };
    let target = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let Some(path) = pathname(target).filter(|p| !target.starts_with("//") && !is_api_path(p)) else { return next.run(req).await };
    ui.serve(req.method(), &path, req.headers())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pathname_like_whatwg_url() {
        let p = |s: &str| pathname(s).unwrap();
        assert_eq!(p("/"), "/");
        assert_eq!(p("/a/../_assets/x.js?v=1"), "/_assets/x.js");
        assert_eq!(p("/x/%2e%2e/api/info"), "/api/info");
        assert_eq!(p("/a b"), "/a%20b");
        assert_eq!(p("/settings#frag"), "/settings");
        assert_eq!(pathname("//a:b/api/info"), None);
    }

    #[test]
    fn brotli_acceptance() {
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, br"));
        assert!(accepts_brotli(&h));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br;q=0"));
        assert!(!accepts_brotli(&h));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br;q=0.5"));
        assert!(accepts_brotli(&h));
    }

    #[test]
    fn csp_hash_of_theme_script() {
        let html = r#"<html><script id="oc-theme-preload-script">abc</script></html>"#;
        let expected = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b"abc"));
        assert!(csp_for_html(html).contains(&format!("'sha256-{expected}'")));
        assert!(!csp_for_html("<script src=x id=\"oc-theme-preload-script\"></script>").contains("sha256"));
    }
}
