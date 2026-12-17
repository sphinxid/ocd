//! Authentication (spec 06 §4): Basic / `auth_token` / session cookie, pairing-code session
//! tokens, and the pairing / PTY-ticket caches.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::json_response;

/// Fixed username.
pub const USERNAME: &str = "opencode";
/// The session cookie's `Max-Age` and the stamp of a session token: 400 days, the cap RFC 6265bis puts on a browser
/// cookie (2.5.1 #69039). A paired session itself no longer expires.
pub const SESSION_COOKIE_SECONDS: u64 = 400 * 24 * 60 * 60;
/// `www-authenticate` challenge.
pub const WWW_AUTHENTICATE: &str = "Basic realm=\"Secure Area\"";
const UNAUTHORIZED_MESSAGE: &str = "Authentication required";

/// Server credentials. Auth is required iff the password is non-empty.
#[derive(Debug, Clone, Default)]
pub struct Auth {
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub username: String,
    pub password: String,
}

fn empty() -> Credentials {
    Credentials { username: String::new(), password: String::new() }
}

fn decode_b64(input: &str) -> Option<Vec<u8>> {
    let t = input.trim();
    STANDARD
        .decode(t)
        .or_else(|_| STANDARD_NO_PAD.decode(t))
        .or_else(|_| URL_SAFE.decode(t))
        .or_else(|_| URL_SAFE_NO_PAD.decode(t))
        .ok()
}

pub(crate) fn decode_credential(input: &str) -> Credentials {
    let Some(bytes) = decode_b64(input) else { return empty() };
    let Ok(text) = String::from_utf8(bytes) else { return empty() };
    match text.find(':') {
        Some(i) => Credentials { username: text[..i].to_string(), password: text[i + 1..].to_string() },
        None => empty(),
    }
}

/// `auth_token` query (precedence) or `Authorization: Basic ...`.
pub(crate) fn credential_from_request(query: &[(String, String)], headers: &HeaderMap) -> Credentials {
    if let Some((_, token)) = query.iter().find(|(k, _)| k == "auth_token")
        && !token.is_empty()
    {
        return decode_credential(token);
    }
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    if auth.len() > 5 && auth[..5].eq_ignore_ascii_case("basic") {
        let rest = &auth[5..];
        if rest.starts_with(|c: char| c.is_whitespace()) {
            let value = rest.trim_start();
            if !value.is_empty() {
                return decode_credential(value);
            }
        }
    }
    empty()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

const SESSION_KEY: &str = "opencode-session-v1";
const FILE_TICKET_KEY: &str = "opencode-machine-file-v1";
/// `FILE_TICKET_TTL_SECONDS` (2.4.5): how long a machine file ticket reads its file.
pub const FILE_TICKET_TTL_SECONDS: u64 = 60 * 60;

fn sign(password: &str, payload: &str) -> String {
    sign_with(password, payload, SESSION_KEY)
}

fn sign_with(password: &str, payload: &str, label: &str) -> String {
    let mut k = Hmac::<Sha256>::new_from_slice(password.as_bytes()).expect("hmac key");
    k.update(label.as_bytes());
    let key = k.finalize().into_bytes();
    let mut m = Hmac::<Sha256>::new_from_slice(&key).expect("hmac key");
    m.update(payload.as_bytes());
    URL_SAFE_NO_PAD.encode(m.finalize().into_bytes())
}

impl Auth {
    pub fn new(password: Option<String>) -> Self {
        Self { password }
    }

    /// Whether credentials are required.
    pub fn required(&self) -> bool {
        self.password.as_deref().is_some_and(|p| !p.is_empty())
    }

    /// `passwordOf`: the password, unless none or an empty one is set.
    fn password_of(&self) -> Option<&str> {
        self.password.as_deref().filter(|p| !p.is_empty())
    }

    pub(crate) fn authorized(&self, c: &Credentials) -> bool {
        let Some(pw) = self.password_of() else { return false };
        if c.username != USERNAME {
            return false;
        }
        equal_secret(&c.password, pw) || self.verify_session(&c.password)
    }

    /// Issue a pairing session token `<stamp>.<sig>`, valid until the password changes (2.5.1 #69039). It keeps the
    /// `<seconds>.<mac>` format with a stamp 400 days ahead, so tokens already paired stay valid and new ones are still
    /// accepted by an older server that checks expiry.
    pub fn issue_session(&self) -> Option<String> {
        self.issue_session_at(now_ms())
    }

    pub(crate) fn issue_session_at(&self, now: u64) -> Option<String> {
        let pw = self.password_of()?;
        let stamp = (now / 1000 + SESSION_COOKIE_SECONDS).to_string();
        let sig = sign(pw, &stamp);
        Some(format!("{stamp}.{sig}"))
    }

    /// Verify a session token against the current password: only its signature counts, never its stamp, so a token
    /// an older version issued with a near expiry stays valid until the password rotates.
    pub fn verify_session(&self, token: &str) -> bool {
        let Some(pw) = self.password_of() else { return false };
        verify_signature(token, |stamp| sign(pw, stamp)).is_some()
    }

    /// `issueFileTicket` (2.4.5): file tickets stand in for credentials on machine file URLs, which media elements
    /// load without a header. Each is signed with its own key over its expiry and the exact path, so it reads that one
    /// file, can't pass as a session or the reverse, and is revoked with the password like a session. Returns the
    /// ticket and its expiry in milliseconds.
    pub fn issue_file_ticket(&self, path: &str) -> Option<(String, u64)> {
        self.issue_file_ticket_at(path, now_ms())
    }

    pub(crate) fn issue_file_ticket_at(&self, path: &str, now: u64) -> Option<(String, u64)> {
        let pw = self.password_of()?;
        let expires = now / 1000 + FILE_TICKET_TTL_SECONDS;
        let ticket = format!("{expires}.{}", sign_with(pw, &format!("{expires}\n{path}"), FILE_TICKET_KEY));
        Some((ticket, expires * 1000))
    }

    /// `verifyFileTicket`.
    pub fn verify_file_ticket(&self, ticket: &str, path: &str) -> bool {
        self.verify_file_ticket_at(ticket, path, now_ms())
    }

    pub(crate) fn verify_file_ticket_at(&self, ticket: &str, path: &str, now: u64) -> bool {
        let Some(pw) = self.password_of() else { return false };
        // File tickets still expire.
        verify_signature(ticket, |expires| sign_with(pw, &format!("{expires}\n{path}"), FILE_TICKET_KEY))
            .is_some_and(|expires| expires * 1000.0 > now as f64)
    }

    /// Full request check: credentials or same-origin session cookie. Always true when no
    /// password is configured.
    pub(crate) fn authorized_request(&self, query: &[(String, String)], headers: &HeaderMap) -> bool {
        if !self.required() {
            return true;
        }
        self.authorized(&credential_from_request(query, headers)) || self.authorized_cookie(headers)
    }

    /// `pairedRequest` (2.4.6): whether the request signs in with a session a pairing link issued rather than the
    /// server password, which wins.
    pub(crate) fn paired_request(&self, query: &[(String, String)], headers: &HeaderMap) -> bool {
        let credential = credential_from_request(query, headers);
        let session = self.verify_session(&credential.password);
        if !session && self.authorized(&credential) {
            return false;
        }
        session || self.authorized_cookie(headers)
    }

    fn authorized_cookie(&self, headers: &HeaderMap) -> bool {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let name = session_cookie_name(host);
        let Some(token) = cookie(headers, &name) else { return false };
        if token.is_empty() {
            return false;
        }
        if let Some(origin) = headers.get(header::ORIGIN) {
            let origin = origin.to_str().unwrap_or("");
            if url_host(origin).as_deref() != host {
                return false;
            }
        }
        self.verify_session(&token)
    }
}

/// `verify` (2.4.5): `<expires>.<mac>` with a digits-only expiry, in seconds, that is a safe integer still in the
/// future, and a MAC that matches in constant time.
/// `verifySignature`: the token's timestamp when it is `<digits>.<mac>` with a safe integer and a matching mac.
fn verify_signature(token: &str, mac: impl Fn(&str) -> String) -> Option<f64> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 2 || parts[0].is_empty() || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let timestamp = parts[0].parse::<f64>().ok()?;
    if timestamp > 9_007_199_254_740_991.0 {
        return None;
    }
    let expected = mac(parts[0]);
    (expected.len() == parts[1].len() && bool::from(expected.as_bytes().ct_eq(parts[1].as_bytes()))).then_some(timestamp)
}

/// `equalSecret` (2.4.5): both sides hashed first, so the comparison takes the same time whatever their lengths.
fn equal_secret(actual: &str, expected: &str) -> bool {
    use sha2::Digest;
    let a = Sha256::digest(actual.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    bool::from(a.as_slice().ct_eq(b.as_slice()))
}

/// `URL(origin).host` (host plus non-default port).
pub(crate) fn url_host(input: &str) -> Option<String> {
    let u = url::Url::parse(input).ok()?;
    let host = u.host_str()?;
    if host.is_empty() {
        return None;
    }
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    })
}

/// `opencode_session_<port>`, or `opencode_session` when Host has no (non-default) port.
pub fn session_cookie_name(host: Option<&str>) -> String {
    let port = url::Url::parse(&format!("http://{}", host.unwrap_or(""))).ok().and_then(|u| u.port());
    match port {
        Some(p) => format!("opencode_session_{p}"),
        None => "opencode_session".to_string(),
    }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(s) = value.to_str() else { continue };
        for pair in s.split(';') {
            if let Some((k, v)) = pair.split_once('=')
                && k.trim() == name
            {
                let v = v.trim().trim_matches('"');
                return Some(crate::location::decode_uri_component(v).unwrap_or_else(|| v.to_string()));
            }
        }
    }
    None
}

/// Whether a browser would show a native prompt: only when `sec-fetch-mode` is absent or
/// `navigate`.
pub(crate) fn challenge(headers: &HeaderMap) -> bool {
    match headers.get("sec-fetch-mode") {
        None => true,
        Some(v) => v.as_bytes() == b"navigate",
    }
}

/// `401 {"_tag":"UnauthorizedError","message":"Authentication required"}`.
pub(crate) fn unauthorized_response(headers: &HeaderMap) -> Response {
    let mut res = json_response(
        StatusCode::UNAUTHORIZED,
        &serde_json::json!({ "_tag": "UnauthorizedError", "message": UNAUTHORIZED_MESSAGE }),
    );
    if challenge(headers) {
        res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(WWW_AUTHENTICATE));
    }
    res
}

/// A small TTL cache with bounded capacity (oldest entries evicted first).
#[derive(Debug)]
pub(crate) struct TtlCache<V> {
    entries: HashMap<String, (Instant, V)>,
    order: std::collections::VecDeque<String>,
    capacity: usize,
    ttl: Duration,
}

impl<V> TtlCache<V> {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self { entries: HashMap::new(), order: Default::default(), capacity, ttl }
    }

    fn purge(&mut self) {
        let now = Instant::now();
        self.entries.retain(|_, (exp, _)| *exp > now);
        let entries = &self.entries;
        self.order.retain(|k| entries.contains_key(k));
    }

    pub fn insert(&mut self, key: String, value: V) {
        self.purge();
        while self.entries.len() >= self.capacity {
            match self.order.pop_front() {
                Some(old) => {
                    self.entries.remove(&old);
                }
                None => break,
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, (Instant::now() + self.ttl, value));
    }

    /// A live entry, left in place.
    pub fn get(&mut self, key: &str) -> Option<&V> {
        self.purge();
        self.entries.get(key).map(|(_, v)| v)
    }

    /// Remove and return a live entry (single use).
    pub fn take(&mut self, key: &str) -> Option<V> {
        self.purge();
        let (_, v) = self.entries.remove(key)?;
        self.order.retain(|k| k != key);
        Some(v)
    }
}

/// Pairing codes: 16 random bytes base64url, single-use, 5 min, capacity 1000.
pub(crate) struct Pairing {
    cache: parking_lot::Mutex<TtlCache<()>>,
}

pub(crate) const PAIRING_TTL_SECONDS: i64 = 300;

impl Pairing {
    pub fn new() -> Self {
        Self { cache: parking_lot::Mutex::new(TtlCache::new(1_000, Duration::from_secs(PAIRING_TTL_SECONDS as u64))) }
    }

    pub fn issue(&self) -> String {
        let mut bytes = [0u8; 16];
        rand::fill(&mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        self.cache.lock().insert(code.clone(), ());
        code
    }

    pub fn consume(&self, code: &str) -> bool {
        self.cache.lock().take(code).is_some()
    }
}

/// Scope stored with a connect ticket; consumption must match exactly. A ticket authorizes one upgrade to one target:
/// a PTY (`pty:<id>`), or a client MCP connection by client name (`mcp:<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TicketScope {
    pub target: String,
    /// `None` for persistent PTYs.
    pub directory: Option<String>,
    pub workspace_id: Option<String>,
}

impl TicketScope {
    pub fn pty(pty_id: &str, directory: Option<String>, workspace_id: Option<String>) -> Self {
        Self { target: format!("pty:{pty_id}"), directory, workspace_id }
    }

    pub fn mcp_client(name: &str, directory: Option<String>, workspace_id: Option<String>) -> Self {
        Self { target: format!("mcp:{name}"), directory, workspace_id }
    }
}

/// PTY and client MCP WebSocket tickets: UUID v4, single use, 60 s, capacity 10 000.
pub(crate) struct Tickets {
    cache: parking_lot::Mutex<TtlCache<TicketScope>>,
}

pub(crate) const TICKET_TTL_SECONDS: i64 = 60;

impl Tickets {
    pub fn new() -> Self {
        Self { cache: parking_lot::Mutex::new(TtlCache::new(10_000, Duration::from_secs(TICKET_TTL_SECONDS as u64))) }
    }

    pub fn issue(&self, scope: TicketScope) -> String {
        let ticket = uuid::Uuid::new_v4().to_string();
        self.cache.lock().insert(ticket.clone(), scope);
        ticket
    }

    /// Removes the ticket when it is live and issued for exactly `scope` (`Cache.invalidateWhen`); a ticket presented
    /// for another target or location stays valid for its own.
    pub fn consume(&self, ticket: &str, scope: &TicketScope) -> bool {
        let mut cache = self.cache.lock();
        if cache.get(ticket) != Some(scope) {
            return false;
        }
        cache.take(ticket).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> Auth {
        Auth::new(Some("secret".into()))
    }

    #[test]
    fn basic_and_query_credentials() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("basic   {}", STANDARD.encode("opencode:secret"))).unwrap());
        assert!(auth().authorized_request(&[], &h));
        let q = vec![("auth_token".to_string(), STANDARD.encode("opencode:wrong"))];
        // query takes precedence over the header
        assert!(!auth().authorized_request(&q, &h));
        let q = vec![("auth_token".to_string(), STANDARD.encode("opencode:secret"))];
        assert!(auth().authorized_request(&q, &HeaderMap::new()));
        let q = vec![("auth_token".to_string(), STANDARD.encode("other:secret"))];
        assert!(!auth().authorized_request(&q, &HeaderMap::new()));
        assert!(!auth().authorized_request(&[], &HeaderMap::new()));
        assert!(Auth::new(None).authorized_request(&[], &HeaderMap::new()));
    }

    /// auth.test.ts (2.5.1 #69039): "session tokens do not expire, resist tampering, and are revoked by changing
    /// the password".
    #[test]
    fn session_tokens() {
        let a = auth();
        let now = now_ms();
        let t = a.issue_session_at(now).unwrap();
        assert_eq!(t.split_once('.').unwrap().0, (now / 1000 + SESSION_COOKIE_SECONDS).to_string());
        assert!(a.verify_session(&t));
        // A token whose stamp is long past (one an older version issued) is still valid.
        let past = a.issue_session_at(now - (SESSION_COOKIE_SECONDS + 60) * 1000).unwrap();
        assert!(past.split_once('.').unwrap().0.parse::<u64>().unwrap() * 1000 < now);
        assert!(a.verify_session(&past));
        assert!(a.authorized(&Credentials { username: USERNAME.into(), password: past.clone() }));
        assert!(!Auth::new(Some("rotated".into())).verify_session(&past));
        assert!(!a.verify_session(&format!("{t}x")));
        let (stamp, mac) = t.split_once('.').unwrap();
        assert!(!a.verify_session(&format!("{}.{mac}", stamp.parse::<u64>().unwrap() + 1)));
        assert!(!Auth::new(Some("rotated".into())).verify_session(&t));
        assert!(!a.verify_session("abc"));
        assert!(!a.verify_session("1.2.3"));
        // a token works as the Basic password
        assert!(a.authorized(&Credentials { username: USERNAME.into(), password: a.issue_session().unwrap() }));
    }

    /// 2.4.5 (#68279): an expiry must be digits only, where `Number()` took `+1e10`, ` 123`, `0x1f` and `1.0`.
    #[test]
    fn session_token_expiry_is_digits_only() {
        let a = auth();
        let now = 1_760_000_000_000;
        let t = a.issue_session_at(now).unwrap();
        let (expires, mac) = t.split_once('.').unwrap();
        let resign = |e: &str| format!("{e}.{}", sign("secret", e));
        assert!(a.verify_session(&resign(expires)));
        for bad in [format!("+{expires}"), format!(" {expires}"), format!("{expires}.0"), "0x7fffffff".into(), "1e10".into(), String::new(), "9007199254740992".into()] {
            assert!(!a.verify_session(&resign(&bad)), "{bad:?}");
        }
        assert!(!a.verify_session(&format!("{expires}.{mac}x")));
        // An empty password is no password: nothing is issued and nothing verifies.
        let empty = Auth::new(Some(String::new()));
        assert_eq!(empty.issue_session_at(now), None);
        assert!(!empty.verify_session(&t));
        assert!(!empty.authorized(&Credentials { username: USERNAME.into(), password: String::new() }));
    }

    /// `ServerAuth.issueFileTicket` / `verifyFileTicket` (2.4.5): an hour, bound to the exact path, not a session,
    /// revoked by the password.
    #[test]
    fn file_tickets() {
        let a = auth();
        let now = 1_760_000_000_000;
        let (ticket, expires) = a.issue_file_ticket_at("gpu:/work/a.png", now).unwrap();
        assert_eq!(expires, (now / 1000 + FILE_TICKET_TTL_SECONDS) * 1000);
        assert!(a.verify_file_ticket_at(&ticket, "gpu:/work/a.png", now));
        assert!(!a.verify_file_ticket_at(&ticket, "gpu:/work/b.png", now));
        assert!(!a.verify_file_ticket_at(&ticket, "gpu:/work/a.png", expires));
        assert!(!Auth::new(Some("rotated".into())).verify_file_ticket_at(&ticket, "gpu:/work/a.png", now));
        assert!(!a.verify_session(&ticket));
        assert!(!a.verify_file_ticket_at(&a.issue_session_at(now).unwrap(), "gpu:/work/a.png", now));
        assert_eq!(Auth::new(None).issue_file_ticket_at("gpu:/a", now), None);
    }

    #[test]
    fn cookie_name_and_same_origin() {
        assert_eq!(session_cookie_name(Some("127.0.0.1:4096")), "opencode_session_4096");
        assert_eq!(session_cookie_name(Some("localhost")), "opencode_session");
        assert_eq!(session_cookie_name(None), "opencode_session");
        let a = auth();
        let token = a.issue_session().unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4096"));
        h.insert(header::COOKIE, HeaderValue::from_str(&format!("x=1; opencode_session_4096={token}")).unwrap());
        assert!(a.authorized_request(&[], &h));
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:4096"));
        assert!(a.authorized_request(&[], &h));
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:5000"));
        assert!(!a.authorized_request(&[], &h));
    }

    #[test]
    fn challenge_only_for_navigation() {
        let mut h = HeaderMap::new();
        assert!(challenge(&h));
        h.insert("sec-fetch-mode", HeaderValue::from_static("navigate"));
        assert!(challenge(&h));
        h.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
        assert!(!challenge(&h));
    }

    #[test]
    fn pairing_codes_are_single_use() {
        let p = Pairing::new();
        let code = p.issue();
        assert_eq!(code.len(), 22);
        assert!(p.consume(&code));
        assert!(!p.consume(&code));
    }

    #[test]
    fn tickets_match_scope() {
        let t = Tickets::new();
        let scope = TicketScope::pty("pty_1", Some("/d".into()), None);
        let k = t.issue(scope.clone());
        let other = TicketScope { directory: Some("/e".into()), ..scope.clone() };
        assert!(!t.consume(&k, &other));
        // A mismatch leaves the ticket for its own scope; a match uses it up.
        assert!(t.consume(&k, &scope));
        assert!(!t.consume(&k, &scope));
        // Targets are distinct even when names collide across kinds.
        let k = t.issue(TicketScope::mcp_client("web", Some("/d".into()), None));
        assert!(!t.consume(&k, &TicketScope::mcp_client("other", Some("/d".into()), None)));
        assert!(!t.consume(&k, &TicketScope::pty("web", Some("/d".into()), None)));
        assert!(t.consume(&k, &TicketScope::mcp_client("web", Some("/d".into()), None)));
    }

    #[test]
    fn ttl_cache_capacity() {
        let mut c = TtlCache::new(2, Duration::from_secs(60));
        c.insert("a".into(), 1);
        c.insert("b".into(), 2);
        c.insert("c".into(), 3);
        assert!(c.take("a").is_none());
        assert_eq!(c.take("c"), Some(3));
    }
}
