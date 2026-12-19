//! LiteLLM's browser sign-in (`packages/core/src/plugin/provider/litellm.ts`, 2.5.1 #68347, behind the `litellm`
//! flag): `lite login --pkce` as the proxy publishes it at `/.well-known/litellm-cli-auth` since LiteLLM v1.99.0.
//!
//! The sign-in reads the proxy's contract, which must be issued for the proxy it was read from with every endpoint on
//! that origin, so a code or refresh token never goes anywhere else; registers a client for a loopback redirect on an
//! ephemeral port; and exchanges the code (PKCE S256, `resource`) for an access token, which is a LiteLLM key, and a
//! refresh token. A member may read their team's info, which names the team the consent page attributed the sign-in
//! to. Renewing rotates the refresh token: LiteLLM refuses it once used, so only one renewal may reach it (the
//! integration's refresh lock), and `invalid_grant` ends the sign-in until the user signs in again. Removing the
//! sign-in revokes its refresh token. Posts never follow redirects, as LiteLLM's client does: a 307 or 308 would
//! replay the code, verifier or refresh token to wherever it points.

use super::{Received, await_deferred};
use crate::catalog::litellm::{INTEGRATION_ID, base_url_field, env_base_url, resolve_root, resolve_root_str};
use crate::credentials::callback::{Handler, Once, Request, Response};
use crate::credentials::form::FormAnswer;
use crate::credentials::http::FlowContext;
use crate::credentials::integration::{AuthorizeResult, FlowError, FlowResult, OAuthMethod, OAuthMethodInfo};
use crate::credentials::page::{self, CallbackPageOptions};
use crate::credentials::{EnvSource, Metadata, OAuthValue, now_ms, pkce, redirect};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const METHOD_ID: &str = "browser";
pub const LABEL: &str = "Sign in with LiteLLM";
/// The key method's label.
pub const KEY_LABEL: &str = "LiteLLM API key";
pub const INSTRUCTIONS: &str = "Sign in to LiteLLM in your browser and approve OpenCode. This window will close automatically.";
pub const TOO_OLD: &str =
    "This LiteLLM proxy doesn't offer browser sign-in, which needs LiteLLM v1.99.0 or later. Connect with a LiteLLM API key instead.";
/// The start of a refused renewal's message (`LiteLLM.RenewalRefused`).
const RENEWAL_REFUSED: &str = "LiteLLM refused to renew your sign-in (";
const PROVIDER: &str = "LiteLLM";

/// Whether an integration error's message is a renewal LiteLLM refused (`RenewalRefused`): the sign-in is over until
/// the user signs in again.
pub fn renewal_refused(message: &str) -> bool {
    message.starts_with(RENEWAL_REFUSED)
}

fn refused_renewal(reason: &str) -> FlowError {
    FlowError::new(format!("{RENEWAL_REFUSED}{reason}). Sign in with LiteLLM again."))
}

/// An OAuth error LiteLLM answered with (`LiteLLM.Refusal`).
struct Refusal {
    code: Option<String>,
    reason: String,
}

enum PostError {
    Refusal(Refusal),
    Other(FlowError),
}

impl From<PostError> for FlowError {
    fn from(error: PostError) -> Self {
        match error {
            PostError::Refusal(refusal) => FlowError::new(format!("LiteLLM refused the sign-in: {}", refusal.reason)),
            PostError::Other(error) => error,
        }
    }
}

/// What renewing and revoking a sign-in need, kept on its credential (`SignIn`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SignIn {
    pub base_url: String,
    pub client_id: String,
    pub token_endpoint: String,
    pub revocation_endpoint: String,
    pub resource: String,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
}

impl SignIn {
    /// `decodeSignIn`: the five endpoints as strings, and the optional names as strings when present.
    pub fn decode(metadata: Option<&Metadata>) -> Option<SignIn> {
        let metadata = metadata?;
        let required = |key: &str| metadata.get(key)?.as_str().map(String::from);
        let optional = |key: &str| match metadata.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        };
        Some(SignIn {
            base_url: required("baseURL")?,
            client_id: required("clientID")?,
            token_endpoint: required("tokenEndpoint")?,
            revocation_endpoint: required("revocationEndpoint")?,
            resource: required("resource")?,
            user_id: optional("userID").ok()?,
            team_id: optional("teamID").ok()?,
            team_name: optional("teamName").ok()?,
        })
    }

    /// The metadata a credential keeps, in the schema's order.
    pub fn metadata(&self) -> Metadata {
        let mut out = Metadata::new();
        out.insert("baseURL".into(), json!(self.base_url));
        out.insert("clientID".into(), json!(self.client_id));
        out.insert("tokenEndpoint".into(), json!(self.token_endpoint));
        out.insert("revocationEndpoint".into(), json!(self.revocation_endpoint));
        out.insert("resource".into(), json!(self.resource));
        for (key, value) in [("userID", &self.user_id), ("teamID", &self.team_id), ("teamName", &self.team_name)] {
            if let Some(value) = value {
                out.insert(key.into(), json!(value));
            }
        }
        out
    }
}

/// The contract at `/.well-known/litellm-cli-auth`.
struct Contract {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    revocation_endpoint: String,
    resource: String,
    methods: Vec<String>,
}

fn decode_contract(body: &Value) -> Option<Contract> {
    let object = body.as_object()?;
    if object.get("contract_version")?.as_f64()? != 1.0 {
        return None;
    }
    let field = |key: &str| object.get(key)?.as_str().map(String::from);
    Some(Contract {
        issuer: field("issuer")?,
        authorization_endpoint: field("authorization_endpoint")?,
        token_endpoint: field("token_endpoint")?,
        registration_endpoint: field("registration_endpoint")?,
        revocation_endpoint: field("revocation_endpoint")?,
        resource: field("resource")?,
        methods: object
            .get("code_challenge_methods_supported")?
            .as_array()?
            .iter()
            .map(|m| m.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()?,
    })
}

/// `URL.parse(endpoint)?.origin`.
fn origin(endpoint: &str) -> Option<String> {
    url::Url::parse(endpoint).ok().map(|url| url.origin().ascii_serialization())
}

/// The browser sign-in, with what config and the environment say at the time it is registered.
pub struct LiteLlmBrowser {
    pub ctx: FlowContext,
    pub env: EnvSource,
    /// The configured provider's `settings.baseURL`.
    pub configured: Option<Value>,
    /// The posts' client, which never follows redirects.
    post: reqwest::Client,
}

impl LiteLlmBrowser {
    pub fn new(ctx: FlowContext, env: EnvSource, configured: Option<Value>) -> Self {
        let post = oc_util::http::client_builder().redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default();
        Self { ctx, env, configured, post }
    }

    /// A URL from config or the environment is used instead of a form answer.
    pub fn preset(&self) -> Option<String> {
        resolve_root(self.configured.as_ref()).or_else(|| resolve_root_str(env_base_url(&*self.env).as_deref()))
    }

    /// The sign-in's and the key method's form: the proxy URL, unless config or the environment names it.
    pub fn form(&self) -> Option<Vec<Value>> {
        self.preset().is_none().then(|| vec![base_url_field()])
    }

    async fn discover(&self, root: &str) -> FlowResult<Contract> {
        let request = self
            .ctx
            .http
            .get(format!("{root}/.well-known/litellm-cli-auth"))
            .header("Accept", "application/json")
            .header("User-Agent", &self.ctx.user_agent);
        let unreachable = || FlowError::new(format!("Couldn't reach the LiteLLM proxy at {root}. Check its URL and try again."));
        let exchange = async {
            // Any answer other than the document means the proxy predates browser sign-in.
            let response = request.send().await.map_err(|_| unreachable())?;
            if !response.status().is_success() {
                return Err(FlowError::new(TOO_OLD));
            }
            let body: Value = response.json().await.map_err(|_| FlowError::new(TOO_OLD))?;
            decode_contract(&body).ok_or_else(|| FlowError::new(TOO_OLD))
        };
        let contract = tokio::time::timeout(Duration::from_secs(15), exchange).await.map_err(|_| unreachable())??;
        if !contract.methods.iter().any(|m| m == "S256") {
            return Err(FlowError::new("This LiteLLM proxy doesn't support PKCE S256 sign-in"));
        }
        if resolve_root_str(Some(&contract.issuer)).as_deref() != Some(root) {
            return Err(FlowError::new(format!(
                "This LiteLLM proxy signs in at {}. Set that as its URL, then sign in again.",
                contract.issuer
            )));
        }
        let expected = origin(root).unwrap_or_default();
        let foreign: Vec<&str> = [
            &contract.authorization_endpoint,
            &contract.token_endpoint,
            &contract.registration_endpoint,
            &contract.revocation_endpoint,
            &contract.resource,
        ]
        .into_iter()
        .map(String::as_str)
        .filter(|endpoint| origin(endpoint).as_deref() != Some(expected.as_str()))
        .collect();
        if !foreign.is_empty() {
            return Err(FlowError::new(format!("LiteLLM's sign-in names endpoints outside {expected}: {}", foreign.join(", "))));
        }
        Ok(contract)
    }
}

/// A post without following redirects; anything but a 2xx answer is a [`Refusal`].
async fn post(client: &reqwest::Client, user_agent: &str, url: &str, body: PostBody<'_>) -> Result<Value, PostError> {
    let request = client.post(url).header("Accept", "application/json").header("User-Agent", user_agent);
    let request = match body {
        PostBody::Json(value) => request.header("Content-Type", "application/json").body(value.to_string()),
        PostBody::Form(pairs) => request.header("Content-Type", "application/x-www-form-urlencoded").body(pkce::form_encode(pairs)),
    };
    let exchange = async {
        let response = request.send().await.map_err(|e| PostError::Other(FlowError::new(e.to_string())))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return Ok(serde_json::from_str::<Value>(&text).unwrap_or(Value::Null));
        }
        // `{error?, error_description?, detail?}`, each a string when present.
        let detail: Option<serde_json::Map<String, Value>> = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .filter(|o| ["error", "error_description", "detail"].iter().all(|k| o.get(*k).is_none_or(Value::is_string)));
        let field = |key: &str| detail.as_ref().and_then(|d| d.get(key)).and_then(Value::as_str).map(String::from);
        let code = field("error");
        let reason = field("error_description").or_else(|| field("detail")).or_else(|| code.clone()).unwrap_or_else(|| format!("HTTP {status}"));
        Err(PostError::Refusal(Refusal { code, reason }))
    };
    tokio::time::timeout(Duration::from_secs(15), exchange)
        .await
        .unwrap_or_else(|_| Err(PostError::Other(FlowError::new("TimeoutError"))))
}

enum PostBody<'a> {
    Json(Value),
    Form(&'a [(&'a str, &'a str)]),
}

/// `tokens`: exchanges a code or refresh token. A refresh token works once: LiteLLM refuses it after it rotates, so
/// the new pair is what the credential keeps.
async fn tokens(client: &reqwest::Client, user_agent: &str, sign: &SignIn, form: &[(&str, &str)]) -> Result<OAuthValue, PostError> {
    let body = post(client, user_agent, &sign.token_endpoint, PostBody::Form(form)).await?;
    let invalid = || PostError::Other(FlowError::new("Invalid LiteLLM token response"));
    let object = body.as_object().ok_or_else(invalid)?;
    let text = |key: &str| object.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from);
    let access = text("access_token").ok_or_else(invalid)?;
    let refresh = text("refresh_token").ok_or_else(invalid)?;
    let expires_in = object.get("expires_in").and_then(Value::as_f64).filter(|v| *v > 0.0).ok_or_else(invalid)?;
    let named = |key: &str| match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid()),
    };
    let (user_id, team_id) = (named("user_id")?, named("team_id")?);
    let mut sign = sign.clone();
    if let Some(user_id) = user_id.filter(|v| !v.is_empty()) {
        sign.user_id = Some(user_id);
    }
    if let Some(team_id) = team_id.filter(|v| !v.is_empty()) {
        sign.team_id = Some(team_id);
    }
    Ok(OAuthValue {
        method_id: METHOD_ID.into(),
        access,
        refresh,
        expires: (now_ms() as f64 + expires_in * 1000.0) as u64,
        metadata: Some(sign.metadata()),
    })
}

/// `withTeamName`: the token response names the team only by ID. A member may read their team's info, which has its
/// name; a proxy that refuses leaves the ID to name it.
async fn with_team_name(ctx: &FlowContext, root: &str, mut credential: OAuthValue) -> OAuthValue {
    let Some(mut sign) = SignIn::decode(credential.metadata.as_ref()) else { return credential };
    let Some(team_id) = sign.team_id.clone() else { return credential };
    let mut url = match url::Url::parse(&format!("{root}/team/info")) {
        Ok(url) => url,
        Err(_) => return credential,
    };
    url.query_pairs_mut().append_pair("team_id", &team_id);
    let request = ctx
        .http
        .get(url)
        .header("Accept", "application/json")
        .bearer_auth(&credential.access)
        .header("User-Agent", &ctx.user_agent);
    let read = async {
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body: Value = response.json().await.ok()?;
        match body.get("team_info")?.as_object()?.get("team_alias") {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(alias)) => Some(Some(alias.clone())),
            Some(_) => None,
        }
    };
    if let Ok(Some(Some(name))) = tokio::time::timeout(Duration::from_secs(5), read).await
        && !name.is_empty()
    {
        sign.team_name = Some(name);
        let mut metadata = credential.metadata.take().unwrap_or_default();
        metadata.insert("teamName".into(), json!(sign.team_name));
        credential.metadata = Some(metadata);
    }
    credential
}

fn options() -> CallbackPageOptions<'static> {
    CallbackPageOptions::provider(PROVIDER)
}

#[async_trait]
impl OAuthMethod for LiteLlmBrowser {
    fn integration_id(&self) -> String {
        INTEGRATION_ID.into()
    }

    fn info(&self) -> OAuthMethodInfo {
        let info = OAuthMethodInfo::new(METHOD_ID, LABEL);
        match self.form() {
            Some(form) => info.with_form(form),
            None => info,
        }
    }

    async fn authorize(&self, answer: FormAnswer, scope: CancellationToken) -> FlowResult<AuthorizeResult> {
        let root = resolve_root(self.configured.as_ref())
            .or_else(|| resolve_root(answer.get("baseURL")))
            .or_else(|| resolve_root_str(env_base_url(&*self.env).as_deref()))
            .ok_or_else(|| FlowError::new("Enter your LiteLLM proxy URL"))?;
        let contract = self.discover(&root).await?;
        let state = pkce::random_state();
        let pkce = pkce::base64_pkce(32);
        let (once, rx) = Once::<FlowResult<Received<String>>>::new();
        let submit = redirect::submit(state.clone(), once.clone(), |code, _| Received::pasted(code));
        let expected = state.clone();
        let handler: Handler = Arc::new(move |request: Request| {
            let once = once.clone();
            let state = expected.clone();
            Box::pin(async move {
                if request.method != "GET" || request.path != "/callback" {
                    return Some(Response::new(404, ""));
                }
                if request.param("state").as_deref() != Some(state.as_str()) {
                    return Some(Response::html(400, page::error("Invalid OAuth state", &CallbackPageOptions::default())));
                }
                let error = request.param("error_description").or_else(|| request.param("error")).filter(|e| !e.is_empty());
                if let Some(error) = error {
                    once.complete(Err(FlowError::new(error.clone())));
                    return Some(Response::html(400, page::error(&error, &options())));
                }
                let Some(code) = request.param("code").filter(|c| !c.is_empty()) else {
                    return Some(Response::new(400, "Missing authorization code"));
                };
                let (responder, response) = tokio::sync::oneshot::channel();
                if !once.complete(Ok(Received { value: code, responder: Some(responder) })) {
                    return Some(Response::new(409, "OAuth callback already received"));
                }
                response.await.ok()
            })
        });
        let bound = super::bind("127.0.0.1", 0, None).await?;
        let redirect_uri = format!("http://127.0.0.1:{}/callback", bound.port);
        bound.serve(handler, scope);
        let registration = json!({
            "client_name": "opencode",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        let registered = post(&self.post, &self.ctx.user_agent, &contract.registration_endpoint, PostBody::Json(registration)).await?;
        let client_id = registered
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(String::from)
            .ok_or_else(|| FlowError::new("Invalid LiteLLM client registration"))?;
        let url = format!(
            "{}?{}",
            contract.authorization_endpoint,
            pkce::form_encode(&[
                ("response_type", "code"),
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("state", state.as_str()),
                ("code_challenge", pkce.challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("resource", contract.resource.as_str()),
            ])
        );
        let sign = SignIn {
            base_url: root.clone(),
            client_id: client_id.clone(),
            token_endpoint: contract.token_endpoint.clone(),
            revocation_endpoint: contract.revocation_endpoint.clone(),
            resource: contract.resource.clone(),
            ..Default::default()
        };
        let (ctx, client) = (self.ctx.clone(), self.post.clone());
        let callback = async move {
            let Received { value: code, responder } = await_deferred(rx).await?;
            let form = [
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("client_id", client_id.as_str()),
                ("code_verifier", pkce.verifier.as_str()),
                ("resource", sign.resource.as_str()),
            ];
            let result = match tokens(&client, &ctx.user_agent, &sign, &form).await {
                Ok(credential) => Ok(with_team_name(&ctx, &root, credential).await),
                Err(error) => Err(FlowError::from(error)),
            };
            let page = match &result {
                Ok(_) => Response::html(200, page::success(&options())),
                Err(error) => Response::html(400, page::error(&error.message, &options())),
            };
            Received::<()>::respond(responder, page);
            result
        };
        Ok(AuthorizeResult::auto(url, INSTRUCTIONS, callback).with_submit(submit))
    }

    fn can_refresh(&self) -> bool {
        true
    }

    /// `renew`: `invalid_grant` is final (a revoked, already used or expired refresh token, or a user no longer in the
    /// team); anything else, such as a proxy that is briefly down, may pass.
    async fn refresh(&self, value: OAuthValue) -> FlowResult<OAuthValue> {
        let Some(sign) = SignIn::decode(value.metadata.as_ref()) else {
            return Err(refused_renewal("the sign-in is missing its LiteLLM details"));
        };
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", value.refresh.as_str()),
            ("client_id", sign.client_id.as_str()),
            ("resource", sign.resource.as_str()),
        ];
        tokens(&self.post, &self.ctx.user_agent, &sign, &form).await.map_err(|error| match error {
            PostError::Refusal(Refusal { code: Some(code), reason }) if code == "invalid_grant" => refused_renewal(&reason),
            other => other.into(),
        })
    }

    fn can_revoke(&self) -> bool {
        true
    }

    /// The access token is a LiteLLM key that runs out within its expiry on its own; revoking the refresh token stops
    /// it from being renewed. Removal waits on this, so it gives up after 5 seconds.
    async fn revoke(&self, value: OAuthValue) -> FlowResult<()> {
        let Some(sign) = SignIn::decode(value.metadata.as_ref()) else { return Ok(()) };
        let form = [
            ("token", value.refresh.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", sign.client_id.as_str()),
        ];
        let send = post(&self.post, &self.ctx.user_agent, &sign.revocation_endpoint, PostBody::Form(&form));
        match tokio::time::timeout(Duration::from_secs(5), send).await {
            Ok(result) => result.map(|_| ()).map_err(FlowError::from),
            Err(_) => Err(FlowError::new("TimeoutError")),
        }
    }

    /// Reads like `maria@acme.dev · Platform`: who signed in and the team the consent page attributed it to.
    fn label(&self, value: &OAuthValue) -> Option<String> {
        let sign = SignIn::decode(value.metadata.as_ref())?;
        let parts: Vec<String> =
            [sign.user_id, sign.team_name.or(sign.team_id)].into_iter().flatten().filter(|p| !p.is_empty()).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_renewing_and_revoking_need() {
        let metadata = json!({"baseURL": "http://h", "clientID": "c", "tokenEndpoint": "http://h/token", "revocationEndpoint": "http://h/revoke",
            "resource": "http://h", "teamID": "t", "extra": 1})
        .as_object()
        .cloned()
        .unwrap();
        let sign = SignIn::decode(Some(&metadata)).unwrap();
        assert_eq!(sign.team_id.as_deref(), Some("t"));
        assert_eq!(Value::Object(sign.metadata()), json!({"baseURL": "http://h", "clientID": "c", "tokenEndpoint": "http://h/token",
            "revocationEndpoint": "http://h/revoke", "resource": "http://h", "teamID": "t"}));
        let mut missing = metadata.clone();
        missing.remove("resource");
        assert!(SignIn::decode(Some(&missing)).is_none());
        let mut wrong = metadata;
        wrong.insert("userID".into(), json!(3));
        assert!(SignIn::decode(Some(&wrong)).is_none());
    }

    #[test]
    fn labels_the_user_and_team() {
        let browser = LiteLlmBrowser::new(FlowContext::new("ua"), crate::credentials::map_env(Vec::<(String, String)>::new()), None);
        let value = |metadata: Value| OAuthValue {
            method_id: METHOD_ID.into(),
            access: "a".into(),
            refresh: "r".into(),
            expires: 0,
            metadata: metadata.as_object().cloned(),
        };
        let base = json!({"baseURL": "h", "clientID": "c", "tokenEndpoint": "t", "revocationEndpoint": "r", "resource": "h"});
        let mut full = base.clone();
        full["userID"] = json!("alice@company.example");
        full["teamID"] = json!("team-payments");
        assert_eq!(browser.label(&value(full.clone())).as_deref(), Some("alice@company.example · team-payments"));
        full["teamName"] = json!("Payments");
        assert_eq!(browser.label(&value(full)).as_deref(), Some("alice@company.example · Payments"));
        assert_eq!(browser.label(&value(base)), None);
        assert!(renewal_refused(&refused_renewal("gone").message));
        assert_eq!(refused_renewal("gone").message, "LiteLLM refused to renew your sign-in (gone). Sign in with LiteLLM again.");
    }
}
