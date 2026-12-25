//! `loggedFetch` (`packages/core/src/mcp/oauth.ts`): every MCP HTTP request goes through here so OAuth token
//! requests and authentication rejections are logged. Concurrent refreshes of a stored credential are serialized
//! by the credential lock ([`super::refresh::refresh_credential`]), not here.

use std::time::Instant;

use bytes::Bytes;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::RemoteConfig;
use crate::error::McpError;

/// Request body.
#[derive(Debug, Clone)]
pub enum Body {
    Json(String),
    /// `application/x-www-form-urlencoded` parameters in order (a `URLSearchParams`).
    Form(Vec<(String, String)>),
}

impl Body {
    fn form_value(&self, key: &str) -> Option<&str> {
        match self {
            Body::Form(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: url::Url,
    /// Header names are case-insensitive; later entries replace earlier ones.
    pub headers: Vec<(String, String)>,
    pub body: Option<Body>,
}

impl HttpRequest {
    pub fn get(url: url::Url) -> Self {
        Self { method: Method::GET, url, headers: vec![], body: None }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// A fully buffered response (`Response` after `.text()`).
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl HttpResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Result<Value, McpError> {
        serde_json::from_slice(&self.body).map_err(|e| McpError::other(format!("SyntaxError: {e}")))
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).and_then(|v| v.to_str().ok()).map(String::from)
    }
}

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    oc_util::http::client_builder().redirect(reqwest::redirect::Policy::limited(20)).build().expect("reqwest client")
});

/// The process-wide HTTP client.
pub fn http_client() -> reqwest::Client {
    CLIENT.clone()
}

/// `application/x-www-form-urlencoded` serialization (`URLSearchParams.toString()`).
pub fn encode_form(pairs: &[(String, String)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

fn build(client: &reqwest::Client, request: &HttpRequest) -> reqwest::RequestBuilder {
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            headers.insert(name, value);
        }
    }
    let mut builder = client.request(request.method.clone(), request.url.clone());
    match &request.body {
        Some(Body::Json(text)) => {
            builder = builder.body(text.clone());
        }
        Some(Body::Form(pairs)) => {
            if !headers.contains_key(reqwest::header::CONTENT_TYPE) {
                headers.insert(
                    reqwest::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-www-form-urlencoded;charset=UTF-8"),
                );
            }
            builder = builder.body(encode_form(pairs));
        }
        None => {}
    }
    builder.headers(headers)
}

pub(crate) async fn send_buffered(request: HttpRequest) -> Result<HttpResponse, McpError> {
    let response = build(&CLIENT, &request).send().await.map_err(|e| McpError::from_reqwest(&e))?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.bytes().await.map_err(|e| McpError::from_reqwest(&e))?;
    Ok(HttpResponse {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or("").to_string(),
        headers,
        body,
    })
}

/// The headers a server's config names and the origin they may go to.
#[derive(Clone, Debug)]
struct ServerHeaders {
    origin: url::Origin,
    headers: IndexMap<String, String>,
}

/// Fetch used for the MCP traffic of one server: logging, and the server's configured headers merged into requests
/// to its own origin (`loggedFetch` with a target, 2.6.5 #72662).
#[derive(Clone)]
pub struct Fetcher {
    pub server: String,
    pub directory: Option<String>,
    server_headers: Option<ServerHeaders>,
    /// Extra structured fields for logs (e.g. the OAuth attempt id).
    pub fields: Vec<(String, String)>,
    /// A POST answered 429 or 5xx fails with `HTTP <status>` (the refresh's token endpoint: a failing endpoint says
    /// nothing about the login, so report its status, not its body).
    pub server_errors_fail: bool,
    /// A POST rejected with the OAuth error named in `code` instead of `error` reads as a standard error (the
    /// refresh's token endpoint, 2.6.7 #71723).
    pub code_errors: bool,
}

impl Fetcher {
    pub fn new(server: impl Into<String>) -> Self {
        Self { server: server.into(), directory: None, server_headers: None, fields: vec![], server_errors_fail: false, code_errors: false }
    }

    /// A copy whose POSTs answered 429 or 5xx fail with `HTTP <status>`.
    pub fn failing_server_errors(mut self) -> Self {
        self.server_errors_fail = true;
        self
    }

    /// A copy that reads a rejected POST's `{code, description}` as the OAuth error `{error, error_description}`.
    /// Some servers (awork) name the error in `code`; read only as `error`, a revoked refresh token would look like a
    /// server error and never sign out.
    pub fn reading_code_errors(mut self) -> Self {
        self.code_errors = true;
        self
    }

    /// A copy that sends `config`'s headers with requests to the server's own origin, which a gateway in front of
    /// it (Cloudflare Access) may require. Requests to any other origin, such as an authorization server elsewhere,
    /// never receive them: they are often secrets.
    pub fn for_server(mut self, config: &RemoteConfig) -> Self {
        self.server_headers = match (&config.headers, url::Url::parse(&config.url)) {
            (Some(headers), Ok(url)) => Some(ServerHeaders { origin: url.origin(), headers: headers.clone() }),
            _ => None,
        };
        self
    }

    fn merge_server_headers(&self, mut request: HttpRequest) -> HttpRequest {
        let Some(configured) = &self.server_headers else { return request };
        // An opaque origin never equals another, so only http(s) URLs of the same scheme, host and port match.
        if request.url.origin() != configured.origin {
            return request;
        }
        // `new Headers(configured)`, then every header of the request set over it.
        let mut headers: Vec<(String, String)> = configured.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (k, v) in request.headers.drain(..) {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&k));
            headers.push((k, v));
        }
        request.headers = headers;
        request
    }

    fn log_context(&self, request: &HttpRequest) -> (String, Option<&'static str>) {
        let grant = request.body.as_ref().and_then(|b| b.form_value("grant_type"));
        let operation = match grant {
            Some("refresh_token") => Some("refresh"),
            Some("authorization_code") => Some("exchange"),
            _ => None,
        };
        (uuid::Uuid::new_v4().to_string(), operation)
    }

    /// Buffered fetch (OAuth discovery, registration and token requests, session termination).
    pub async fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, McpError> {
        let request = self.merge_server_headers(request);
        let (request_id, operation) = self.log_context(&request);
        let origin = request.url.origin().ascii_serialization();
        let method = request.method.to_string();
        let span = tracing::info_span!(
            "mcp_http",
            server = %self.server,
            requestID = %request_id,
            origin = %origin,
            method = %method,
            operation = operation.unwrap_or(""),
        );
        let _guard = span.enter();
        let started = Instant::now();
        if operation.is_some() {
            tracing::info!("mcp oauth request started");
        }
        drop(_guard);
        let post = request.method == Method::POST;
        let result = send_buffered(request).await;
        let _guard = span.enter();
        let duration_ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(response) => {
                if operation.is_some() && !response.ok() {
                    let error = parse_error_response(response.status, &response.text());
                    let (code, message) = match &error {
                        McpError::OAuth { code, message } => (code.clone(), message.clone()),
                        other => (String::new(), other.to_string()),
                    };
                    tracing::warn!(status = response.status, durationMs = duration_ms, error = %code, message = %message, "mcp oauth request rejected");
                }
                if operation.is_some() && response.ok() {
                    tracing::info!(status = response.status, durationMs = duration_ms, "mcp oauth request succeeded");
                }
                if operation.is_none() && (response.status == 401 || response.status == 403) {
                    tracing::warn!(status = response.status, durationMs = duration_ms, "mcp http authentication rejected");
                }
            }
            Err(error) => {
                tracing::warn!(errors = %error, durationMs = duration_ms, "mcp http request failed");
            }
        }
        match result {
            Ok(response) if self.server_errors_fail && post && (response.status == 429 || response.status >= 500) => {
                Err(McpError::other(format!("HTTP {}", response.status)))
            }
            Ok(response) if self.code_errors && post && !response.ok() => Ok(rename_code_error(response)),
            other => other,
        }
    }

    /// Streaming fetch (MCP POST/GET); the caller reads the body. Cancelling `cancel` aborts.
    pub async fn fetch_stream(
        &self,
        request: HttpRequest,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, McpError> {
        let request = self.merge_server_headers(request);
        let (request_id, _) = self.log_context(&request);
        let origin = request.url.origin().ascii_serialization();
        let method = request.method.to_string();
        let started = Instant::now();
        let builder = build(&CLIENT, &request);
        let result = tokio::select! {
            _ = cancel.cancelled() => {
                tracing::debug!(server = %self.server, requestID = %request_id, origin = %origin, method = %method, "mcp http request aborted");
                return Err(McpError::Aborted("This operation was aborted".into()));
            }
            result = builder.send() => result,
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(response) => {
                let status = response.status().as_u16();
                if status == 401 || status == 403 {
                    tracing::warn!(server = %self.server, requestID = %request_id, origin = %origin, method = %method, status, durationMs = duration_ms, "mcp http authentication rejected");
                }
                Ok(response)
            }
            Err(error) => {
                let error = McpError::from_reqwest(&error);
                tracing::warn!(server = %self.server, requestID = %request_id, origin = %origin, method = %method, errors = %error, durationMs = duration_ms, "mcp http request failed");
                Err(error)
            }
        }
    }
}

/// `decodeMisnamedError` in `exchange`: a JSON object whose string `code` names the error, with an optional string
/// `description` and no `error` key, is answered as `{error: code, error_description: description}` with the same
/// status. Anything else is returned as it came.
fn rename_code_error(mut response: HttpResponse) -> HttpResponse {
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&response.body) else { return response };
    let Some(code) = obj.get("code").and_then(Value::as_str) else { return response };
    let description = match obj.get("description") {
        None => None,
        Some(Value::String(description)) => Some(description.clone()),
        Some(_) => return response,
    };
    if obj.contains_key("error") {
        return response;
    }
    let mut body = serde_json::Map::new();
    body.insert("error".into(), Value::String(code.to_string()));
    if let Some(description) = description {
        body.insert("error_description".into(), Value::String(description));
    }
    response.body = Bytes::from(Value::Object(body).to_string());
    response.headers.insert(reqwest::header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response.headers.remove(reqwest::header::CONTENT_LENGTH);
    response
}

/// `parseErrorResponse`: a standard OAuth error body becomes `OAuthError(error, error_description ?? error)`;
/// anything else is a `server_error` describing the raw body.
pub fn parse_error_response(status: u16, body: &str) -> McpError {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(obj)) if obj.get("error").is_some_and(Value::is_string) => {
            let code = obj["error"].as_str().unwrap().to_string();
            let message = obj
                .get("error_description")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| code.clone());
            McpError::OAuth { code, message }
        }
        Ok(_) => McpError::OAuth {
            code: "server_error".into(),
            message: format!("HTTP {status}: Invalid OAuth error response: ZodError: error is required. Raw body: {body}"),
        },
        Err(error) => McpError::OAuth {
            code: "server_error".into(),
            message: format!("HTTP {status}: Invalid OAuth error response: SyntaxError: {error}. Raw body: {body}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_encoding_matches_url_search_params() {
        assert_eq!(
            encode_form(&[("a".into(), "x y".into()), ("b".into(), "1/2*~".into())]),
            "a=x+y&b=1%2F2*%7E"
        );
    }

    /// `sends the server's configured headers only to its own origin` (2.6.5 #72662), without sending anything.
    #[test]
    fn configured_headers_go_only_to_the_servers_origin() {
        let config: RemoteConfig = serde_json::from_value(serde_json::json!({
            "type": "remote",
            "url": "https://mcp.example.com/mcp",
            "headers": {"CF-Access-Client-Id": "id", "Accept": "*/*"}
        }))
        .unwrap();
        let fetch = Fetcher::new("demo").for_server(&config);
        let get = |url: &str| HttpRequest::get(url::Url::parse(url).unwrap());
        let header = |request: &HttpRequest, name: &str| {
            request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
        };

        let own = fetch.merge_server_headers(
            get("https://mcp.example.com/.well-known/oauth-protected-resource/mcp").header("accept", "application/json"),
        );
        assert_eq!(header(&own, "cf-access-client-id").as_deref(), Some("id"));
        // The request's own headers win over the configured ones.
        assert_eq!(header(&own, "accept").as_deref(), Some("application/json"));
        assert_eq!(own.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("accept")).count(), 1);

        for other in [
            "https://auth.example.com/.well-known/oauth-authorization-server",
            "http://mcp.example.com/token",
            "https://mcp.example.com:8443/token",
            "https://example.com/token",
        ] {
            let request = fetch.merge_server_headers(get(other));
            assert_eq!(header(&request, "cf-access-client-id"), None, "{other}");
        }
        // Without configured headers nothing is added anywhere.
        let bare = Fetcher::new("demo").merge_server_headers(get("https://mcp.example.com/mcp"));
        assert!(bare.headers.is_empty());
    }

    fn response(status: u16, body: &str) -> HttpResponse {
        HttpResponse { status, status_text: String::new(), headers: HeaderMap::new(), body: Bytes::from(body.to_string()) }
    }

    /// `signs out when the token endpoint names invalid_grant in \`code\` instead of \`error\`` (2.6.7 #71723).
    #[test]
    fn an_error_named_in_code_reads_as_an_oauth_error() {
        let renamed = rename_code_error(response(
            400,
            r#"{"code":"invalid_grant","description":"The specified refresh token is no longer valid."}"#,
        ));
        assert_eq!(renamed.status, 400);
        match parse_error_response(renamed.status, &renamed.text()) {
            McpError::OAuth { code, message } => {
                assert_eq!(code, "invalid_grant");
                assert_eq!(message, "The specified refresh token is no longer valid.");
            }
            other => panic!("{other:?}"),
        }
        let bare = rename_code_error(response(400, r#"{"code":"invalid_grant"}"#));
        assert_eq!(bare.text(), r#"{"error":"invalid_grant"}"#);
        // A body that names `error`, a code that is not a string, a description that is not a string, or no JSON
        // object at all is left alone.
        for body in [
            r#"{"error":"invalid_client","code":"invalid_grant"}"#,
            r#"{"error":null,"code":"invalid_grant"}"#,
            r#"{"code":400}"#,
            r#"{"code":"invalid_grant","description":1}"#,
            r#"["code"]"#,
            "boom",
        ] {
            assert_eq!(rename_code_error(response(400, body)).text(), body);
        }
    }

    #[test]
    fn error_response_parsing() {
        match parse_error_response(400, r#"{"error":"invalid_grant"}"#) {
            McpError::OAuth { code, message } => {
                assert_eq!(code, "invalid_grant");
                assert_eq!(message, "invalid_grant");
            }
            other => panic!("{other:?}"),
        }
        match parse_error_response(500, "boom") {
            McpError::OAuth { code, message } => {
                assert_eq!(code, "server_error");
                assert!(message.starts_with("HTTP 500: Invalid OAuth error response:"));
                assert!(message.ends_with("Raw body: boom"));
            }
            other => panic!("{other:?}"),
        }
    }
}
