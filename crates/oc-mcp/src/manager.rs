//! `McpManager`: the per-Location server registry and lifecycle
//! (`packages/core/src/mcp/index.ts`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::config::{ServerConfig, apply_codemode_defaults};
use crate::connection::{ConnectError, Connection, Refusal};
use crate::error::McpError;
use crate::lifecycle::{Phase, Starting, Transition};
use crate::link::{AuthProvider, KINDS, Kind, Link, LinkEvents, LinkInput, Listed, Runner, Snapshot};
use crate::oauth::fetch::Fetcher;
use crate::oauth::{self, AuthorizeHandle, AuthorizeOptions, McpCredentialStore};
use crate::pool::{self, McpPool, PoolInput, Pooled, Selection};
use crate::protocol::ElicitationHandler;
use crate::resilience::{self, Retained, Retry, SavedStore};
use crate::types::{
    ClientInfo, McpEvent, Prompt, PromptResult, Resource, ResourceCatalog, ResourceContent, ResourceContentPart,
    ResourceTemplate, ServerInfo, Status, Tool, ToolResult,
};

/// Errors surfaced by the registry (`MCP.NotFoundError`, `MCP.ToolCallError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManagerError {
    #[error("MCP server not found: {0}")]
    NotFound(String),
    #[error("{message}")]
    ToolCall { server: String, tool: String, message: String },
    #[error("{0}")]
    Other(String),
}

/// Why `subscribe` or `follow` cannot follow a server's events (`MCP.NotFoundError`).
/// Experimental: MCP Events is a beta extension.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubscribeError {
    #[error("MCP server not found: {0}")]
    NotFound(String),
}

/// Where following an event type resumes: the last cursor, and the latest event IDs it delivered, oldest first
/// (`Mcp.EventPosition`). Experimental: MCP Events is a beta extension.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventPosition {
    pub cursor: Option<String>,
    pub seen: Vec<String>,
}

/// One event `follow` yields.
#[derive(Debug, Clone, PartialEq)]
pub struct FollowedEvent {
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    /// Always an object.
    pub data: Value,
    pub cursor: Option<String>,
}

/// What `follow` yields (`Mcp.EventUpdate`). Experimental: MCP Events is a beta extension.
#[derive(Debug, Clone, PartialEq)]
pub enum EventUpdate {
    /// An event with the position after it. `truncated`: events before this one may have been missed.
    Event { event: FollowedEvent, position: EventPosition, truncated: bool },
    /// The cursor moved without an event.
    Position(EventPosition),
    /// The stream broke or the server is not connected; it reopens later.
    Pending,
}

/// Why following stopped for good.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FollowError {
    /// `MCP.EventsUnavailableError`: the server was removed or disabled, offers no events, or sent an oversized
    /// cursor.
    #[error("{message}")]
    Unavailable { server: String, message: String },
    /// The server (or the client, before asking) rejected the subscription, or the server terminated it.
    #[error("{0}")]
    Ended(crate::events::EventStreamError),
}

/// A running `follow`: its updates, then the error that stopped it. Dropping it stops following.
pub struct Following {
    updates: tokio::sync::mpsc::UnboundedReceiver<Result<EventUpdate, FollowError>>,
    task: tokio::task::JoinHandle<()>,
}

impl Following {
    /// The next update; `None` once following stopped without an error, as when the Location closed.
    pub async fn next(&mut self) -> Option<Result<EventUpdate, FollowError>> {
        self.updates.recv().await
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Event IDs a subscription remembers to skip a duplicate the server replays.
const SEEN_EVENTS: usize = 100;
/// A cursor is kept and sent back on every reopen, so a server can't make it arbitrarily large.
const MAX_CURSOR: usize = 4096;

/// `Mcp.SubscriptionStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionStatus {
    Pending,
    Active,
    /// `reason`: `unavailable`, `rejected` or `terminated`; `error` `{code, message}` for the last two.
    Ended { reason: String, error: Option<Value> },
}

impl SubscriptionStatus {
    fn kind(&self) -> &'static str {
        match self {
            SubscriptionStatus::Pending => "pending",
            SubscriptionStatus::Active => "active",
            SubscriptionStatus::Ended { .. } => "ended",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            SubscriptionStatus::Ended { reason, error } => {
                let mut out = json!({ "status": "ended", "reason": reason });
                if let Some(error) = error {
                    out["error"] = error.clone();
                }
                out
            }
            other => json!({ "status": other.kind() }),
        }
    }
}

/// An event type of a server, followed onto the bus as `experimental.mcp.event` (`Mcp.Subscription`).
/// Experimental: MCP Events is a beta extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The same for every subscribe to this server, event name and arguments, within this Location.
    pub id: String,
    pub server: String,
    pub name: String,
    pub arguments: Option<Value>,
    pub status: SubscriptionStatus,
    /// Where it resumes from: the last cursor the server sent.
    pub cursor: Option<String>,
}

/// A subscription and where it resumes.
type Followed = Arc<Mutex<(Subscription, EventPosition)>>;

/// `canonicalJson`: object keys sorted by UTF-16 code units, everything else as `JSON.stringify`.
pub(crate) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{}]", items.iter().map(canonical_json).collect::<Vec<_>>().join(",")),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let fields: Vec<String> =
                keys.into_iter().map(|k| format!("{}:{}", Value::String(k.clone()), canonical_json(&map[k]))).collect();
            format!("{{{}}}", fields.join(","))
        }
        other => other.to_string(),
    }
}

/// `String.prototype.localeCompare` approximation for ASCII names: case-insensitive first,
/// lowercase before uppercase on ties.
pub fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let la = a.to_lowercase();
    let lb = b.to_lowercase();
    la.cmp(&lb).then_with(|| {
        for (x, y) in a.chars().zip(b.chars()) {
            if x != y {
                return match (x.is_lowercase(), y.is_lowercase()) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => x.cmp(&y),
                };
            }
        }
        a.len().cmp(&b.len())
    })
}

#[derive(Default)]
pub struct ManagerOptions {
    /// The Location directory (stdio cwd base, `roots/list`).
    pub directory: PathBuf,
    /// `{name:"opencode", version: app version}`.
    pub client_info: ClientInfo,
    pub credentials: Option<Arc<dyn McpCredentialStore>>,
    pub elicitation: Option<Arc<dyn ElicitationHandler>>,
    /// The process's connection pool (`McpPool.Service`): servers with `pool: true` share one connection with every
    /// other Location that configures them identically. Without one, every server connects on its own.
    pub pool: Option<McpPool>,
    /// Where servers save the tools, instructions and skills they list (KV rows `mcp/tools/<sha256>`), so a server
    /// that is down at boot still serves its last tools. Without one, nothing is saved.
    pub saved: Option<Arc<dyn SavedStore>>,
    /// The Location's workspace, part of every saved listing's key.
    pub workspace_id: Option<String>,
    /// Lists the skills servers offer through MCP Skills (`mcp_skills`). Read once, when the Location's MCP service
    /// starts.
    pub skills: bool,
    /// Declares MCP Apps (`mcp_apps`), so servers attach their views to their tools. Read once, when the Location's
    /// MCP service starts.
    pub apps: bool,
    /// The Location's identities (2.5.1): a remote server whose config names one in `identity` sends its token instead
    /// of signing in itself. Without them such a server has no token to send.
    pub identities: Option<Arc<dyn oauth::McpIdentities>>,
}

#[derive(Default)]
struct KeyedMutex {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl KeyedMutex {
    fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().entry(key.to_string()).or_default().clone()
    }

    async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.get(key).lock_owned().await
    }
}

/// How long a model call may wait for a server that is still connecting, counted from when it began
/// (`STARTUP_GRACE_MS`).
pub const STARTUP_GRACE: std::time::Duration = std::time::Duration::from_millis(2_000);

/// A server's connection: its own, a pooled one (`McpConnection.Connection`), or none for a config that can't be
/// used as written (`McpConnection.invalid`): every attempt fails with the reason, and nothing ever connects.
enum Conn {
    Direct(Arc<Link>),
    Pooled(Arc<Pooled>),
    Invalid { reason: String, events: Arc<dyn LinkEvents> },
}

impl Conn {
    fn client(&self) -> Option<Arc<Connection>> {
        match self {
            Conn::Direct(link) => link.client(),
            Conn::Pooled(pooled) => pooled.client(),
            Conn::Invalid { .. } => None,
        }
    }

    /// The connection's MCP Events, when it offers them; through a shared connection they end with this Location's
    /// claim.
    fn events(&self) -> Option<crate::events::Events> {
        match self {
            Conn::Pooled(pooled) => pooled.events(),
            other => other.client().as_ref().and_then(crate::events::Events::of),
        }
    }

    fn tools(&self) -> Option<Listed> {
        match self {
            Conn::Direct(link) => link.tools(),
            Conn::Pooled(pooled) => pooled.tools(),
            Conn::Invalid { .. } => None,
        }
    }

    fn prompts(&self) -> Option<Listed> {
        match self {
            Conn::Direct(link) => link.prompts(),
            Conn::Pooled(pooled) => pooled.prompts(),
            Conn::Invalid { .. } => None,
        }
    }

    /// The skills the connection listed, `None` until it listed them.
    fn skills(&self) -> Option<Listed> {
        match self {
            Conn::Direct(link) => link.skills(),
            Conn::Pooled(pooled) => pooled.skills(),
            Conn::Invalid { .. } => None,
        }
    }

    fn start(&self) -> BoxFuture<'_, ()> {
        match self {
            Conn::Direct(link) => link.start(),
            Conn::Pooled(pooled) => pooled.start(),
            Conn::Invalid { reason, events } => Box::pin(async move {
                events.connecting().await;
                events.failed(Status::failed(reason.clone()), None).await;
                events.settled().await;
            }),
        }
    }

    fn stop(&self) -> BoxFuture<'_, ()> {
        match self {
            Conn::Direct(link) => link.stop(),
            Conn::Pooled(pooled) => pooled.stop(),
            Conn::Invalid { .. } => Box::pin(async {}),
        }
    }

    /// Runs a request and, on session expiry, reconnects and retries once on the new client. A request through a
    /// shared connection brings this Location's elicitation handler along.
    async fn recovering<T, F, Fut>(&self, client: Arc<Connection>, run: F) -> Result<T, McpError>
    where
        F: Fn(Arc<Connection>, Option<Arc<dyn ElicitationHandler>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, McpError>>,
    {
        match self {
            Conn::Direct(link) => link.recovering(client, |c| run(c, None)).await,
            Conn::Pooled(pooled) => pooled.recovering(client, run).await,
            Conn::Invalid { .. } => run(client, None).await,
        }
    }
}

struct Entry {
    config: ServerConfig,
    /// Set when a remote server is registered as an OAuth integration; for a server that uses an identity, only an
    /// OpenID Connect identity's sign-in registers one, and its credential lives under the identity's integration
    /// (see [`Entry::credentials_of`]).
    /// The integration it signs in with; registered again when its identity's definition changes (2.6.4 #71235).
    integration_id: Mutex<Option<String>>,
    /// That identity's definition when the server's sign-in was registered, to register it again when it changes.
    definition: Mutex<Option<String>>,
    /// The identity whose token this server is sent instead of its own OAuth (2.5.1).
    identity: Option<String>,
    /// Why the config can't be used as written (`MCP.InvalidConfigError`).
    invalid: Option<String>,
    phase: Mutex<Phase>,
    startup: watch::Sender<bool>,
    conn: OnceLock<Conn>,
    /// The initial reconcile already announced this start's `pending` status, before `set_servers` returned.
    announced: AtomicBool,
    /// The credential that authenticated this connection: `Some(None)` for anonymous, `None` before the first
    /// selection.
    credential: Mutex<Option<Option<String>>>,
    /// The last tool list the server served, as read (`tagged.source`): what a shared connection that already emptied
    /// its catalogs falls back to.
    tagged: Mutex<Option<Listed>>,
    /// Set once the server connects: a remote server's 404 or 410 after that is a restart that forgot the session,
    /// not a server that's gone (2.6.4 #70207).
    connected: AtomicBool,
}

impl Entry {
    fn new(name: &str, config: ServerConfig, started: tokio::time::Instant, identities: Option<&Arc<dyn oauth::McpIdentities>>) -> Arc<Self> {
        // Only a remote server whose config parsed can sign in.
        let invalid = crate::config::invalid_reason(&config);
        let identity = config.as_remote().and_then(|remote| remote.identity.clone());
        let integration_id = Self::integration_for(name, &config, invalid.as_deref(), identity.as_deref(), identities);
        let definition = identity.as_deref().and_then(|id| identities.and_then(|i| i.definition(id)));
        Arc::new(Self {
            config,
            integration_id: Mutex::new(integration_id),
            definition: Mutex::new(definition),
            identity,
            invalid,
            phase: Mutex::new(Phase::Starting(Starting::new(started))),
            startup: watch::channel(false).0,
            conn: OnceLock::new(),
            announced: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            credential: Mutex::new(None),
            tagged: Mutex::new(None),
        })
    }

    fn conn(&self) -> &Conn {
        self.conn.get().expect("entry connection")
    }

    /// `advance`: every phase change goes through here. Returns whether retained tools appeared or vanished, so the
    /// caller can announce it.
    fn advance(&self, transition: Transition) -> bool {
        self.phase.lock().advance(transition)
    }

    fn starting(&self) -> bool {
        self.phase.lock().starting().is_some()
    }

    fn disabled(&self) -> bool {
        self.phase.lock().disabled()
    }

    fn needs_auth(&self) -> bool {
        self.phase.lock().needs_auth()
    }

    fn retained(&self) -> Option<Retained> {
        self.phase.lock().retained().cloned()
    }

    fn retry(&self) -> Option<Retry> {
        self.phase.lock().retry()
    }

    fn unavailable(&self, server: &str) -> String {
        self.phase.lock().unavailable(server)
    }

    /// `status`: connected only while idle with a live connection.
    fn status(&self) -> Status {
        let idle = matches!(*self.phase.lock(), Phase::Idle { .. });
        if idle && self.connection().is_some() {
            return Status::Connected;
        }
        self.offline()
    }

    /// `offline`: what a server reports while it has no live connection.
    fn offline(&self) -> Status {
        self.phase.lock().offline()
    }

    fn connection(&self) -> Option<Arc<Connection>> {
        self.conn.get().and_then(Conn::client)
    }

    fn open_startup(&self) {
        self.startup.send_replace(true);
    }

    async fn await_startup(&self) {
        let mut rx = self.startup.subscribe();
        let _ = rx.wait_for(|open| *open).await;
    }

    fn credential_id(&self) -> Option<String> {
        self.credential.lock().clone().flatten()
    }

    /// A server that uses an identity signs in only through it: an OpenID Connect identity's shared sign-in, or none
    /// for a command identity, which needs no sign-in.
    fn integration_for(
        name: &str,
        config: &ServerConfig,
        invalid: Option<&str>,
        identity: Option<&str>,
        identities: Option<&Arc<dyn oauth::McpIdentities>>,
    ) -> Option<String> {
        match config {
            ServerConfig::Remote(remote) if invalid.is_none() => match identity {
                Some(id) => identities.filter(|i| i.oidc(id)).map(|_| oauth::integration_id(name, &remote.url)),
                None => (!remote.oauth_disabled()).then(|| oauth::integration_id(name, &remote.url)),
            },
            _ => None,
        }
    }

    fn integration(&self) -> Option<String> {
        self.integration_id.lock().clone()
    }

    /// Where the server's credentials live: its identity's for a server that uses one, otherwise its own integration's.
    fn credentials_of(&self) -> Option<String> {
        match &self.identity {
            Some(identity) => Some(format!("identity:{identity}")),
            None => self.integration(),
        }
    }

    /// The tools a request may call: the connection's, or the ones the server kept from its last listing while it is
    /// down, tagged for this server.
    fn tools(&self, name: &str) -> Vec<Tool> {
        let codemode = self.config.codemode();
        let source = self.conn.get().and_then(Conn::tools).or_else(|| self.retained().map(|r| r.tools));
        let Some(listed) = source else { return Vec::new() };
        *self.tagged.lock() = Some(listed.clone());
        listed.iter().filter_map(|t| Tool::from_raw(name, codemode, t.clone())).collect()
    }

    fn prompts(&self, name: &str) -> Vec<Prompt> {
        let Some(listed) = self.conn.get().and_then(Conn::prompts) else { return Vec::new() };
        listed.iter().filter_map(|p| Prompt::from_raw(name, p.clone())).collect()
    }

    /// `snapshotOf`: the last listed tools, instructions and skills, for retention across a drop or restart. A shared
    /// connection may already have emptied its catalogs, so this falls back to the last tagged list too.
    fn snapshot(&self, snapshot: Option<Snapshot>) -> Option<Retained> {
        let kept = self.retained();
        let (tools, instructions, skills) = match snapshot {
            Some(snapshot) => (snapshot.tools, snapshot.instructions, snapshot.skills),
            None => {
                let conn = self.conn.get();
                let tools = conn
                    .and_then(Conn::tools)
                    .or_else(|| kept.as_ref().map(|k| k.tools.clone()))
                    .or_else(|| self.tagged.lock().clone());
                let instructions = self
                    .connection()
                    .and_then(|c| c.instructions())
                    .or_else(|| kept.as_ref().and_then(|k| k.instructions.clone()));
                (tools, instructions, conn.and_then(Conn::skills))
            }
        };
        let skills = skills.or_else(|| kept.map(|k| k.skills)).unwrap_or_else(crate::link::no_skills);
        tools.map(|tools| Retained { tools, instructions, skills })
    }
}

/// `fail`: the transition a connection failure takes.
fn fail(failure: Status, retained: Option<Retained>, retry: Option<Retry>) -> Transition {
    match failure {
        Status::NeedsAuth { error } => Transition::NeedsAuth { error, retained },
        Status::Failed { error } => Transition::Failed { error, retained, retry },
        other => Transition::Failed { error: format!("{other:?}"), retained, retry },
    }
}

/// What a server's connection reports to the registry (the `events` of `makeEntry`).
struct EntryEvents {
    manager: Weak<Inner>,
    name: String,
    entry: Weak<Entry>,
}

impl EntryEvents {
    fn parts(&self) -> Option<(McpManager, Arc<Entry>)> {
        Some((McpManager { inner: self.manager.upgrade()? }, self.entry.upgrade()?))
    }
}

#[async_trait]
impl LinkEvents for EntryEvents {
    async fn connecting(&self) {
        let Some((manager, entry)) = self.parts() else { return };
        // A server still pending from creation keeps the window that started with its entry.
        entry.advance(Transition::Connecting(tokio::time::Instant::now()));
        // Announce the handshake so connect() and credential reconnects don't show a stale disabled/failed status for
        // the duration of the connection attempt. The initial reconcile announced the first one already.
        if entry.announced.swap(false, Ordering::SeqCst) {
            return;
        }
        manager.publish(McpEvent::StatusChanged { server: self.name.clone() });
    }

    async fn connected(&self) {
        let Some((manager, entry)) = self.parts() else { return };
        // Only skills the connection has yet to list still show the retained ones, until it lists them.
        let kept = entry.retained();
        entry.connected.store(true, Ordering::SeqCst);
        let pending = kept.filter(|_| entry.conn().skills().is_none());
        entry.advance(Transition::Reset(
            pending.map(|kept| Retained { tools: Arc::new(Vec::new()), instructions: None, skills: kept.skills }),
        ));
        manager.save(&entry);
        let tools = entry.conn.get().and_then(Conn::tools).map(|t| t.len()).unwrap_or_default();
        tracing::info!(server = %self.name, tools, "mcp connected");
        // Announce every list a consumer may read, since each reads them only on these events. A connection another
        // Location already holds has loaded its prompts, and no later change would tell this one; prompts still
        // loading read empty now and announce themselves later.
        for kind in KINDS {
            manager.publish(changed(kind, &self.name));
        }
        manager.publish(McpEvent::StatusChanged { server: self.name.clone() });
    }

    async fn failed(&self, failure: Status, refusal: Option<Refusal>) {
        let Some((manager, entry)) = self.parts() else { return };
        let previous = entry.retry();
        let now = tokio::time::Instant::now();
        // A server that isn't there (a local command that doesn't exist, a URL that answers 404 or 410) is gone: it
        // isn't retried, and its saved tools go with it. Once a remote server has connected, a 404 is a restart: the
        // new instance doesn't know the session, so it is retried and keeps its tools. A first start that a remote
        // server answered and refused would fail the same way again, as would one that needs auth or has an invalid
        // config; a local process that exited, or a server that couldn't be reached for now, may come back.
        let gone = refusal == Some(Refusal::Missing)
            && !(entry.connected.load(Ordering::SeqCst) && matches!(entry.config, ServerConfig::Remote(_)));
        let kept = if gone { None } else { entry.retained() };
        let retry = if gone {
            None
        } else if kept.is_some() {
            Some(resilience::next_retry(previous, now))
        } else if matches!(failure, Status::Failed { .. })
            && entry.invalid.is_none()
            && !(refusal == Some(Refusal::Answered) && matches!(entry.config, ServerConfig::Remote(_)))
        {
            resilience::next_cold_start_retry(previous, now)
        } else {
            None
        };
        if gone && let Some(store) = manager.inner.options.saved.clone() {
            for key in manager.saved_keys(&entry, entry.credential_id().as_deref()) {
                store.remove(&key);
            }
        }
        let reconnect = kept.is_some();
        let changed = entry.advance(fail(failure.clone(), kept, retry));
        if reconnect {
            tracing::warn!(server = %self.name, error = ?failure, "mcp reconnect failed");
        } else {
            tracing::warn!(server = %self.name, status = ?failure, "mcp connect failed");
        }
        if changed {
            manager.retained_changed(&self.name);
        }
        manager.publish(McpEvent::StatusChanged { server: self.name.clone() });
    }

    /// An attempt interrupted before it reported an outcome stays pending, but no longer holds anyone up.
    async fn settled(&self) {
        if let Some(entry) = self.entry.upgrade() {
            entry.advance(Transition::Settled);
            entry.open_startup();
        }
    }

    /// A connection that ended on its own keeps its last tools unless it needs auth. Only a request may revive it
    /// (`drop`).
    async fn closed(&self, failure: Status, snapshot: Option<Snapshot>) {
        let Some((manager, entry)) = self.parts() else { return };
        let retained = entry.snapshot(snapshot);
        let error = match &failure {
            Status::Failed { error } | Status::NeedsAuth { error } => error.clone(),
            other => format!("{other:?}"),
        };
        let changed = entry.advance(fail(failure, retained, Some(Retry::now())));
        entry.conn().stop().await;
        tracing::warn!(server = %self.name, error = %error, "mcp connection dropped");
        if changed {
            manager.retained_changed(&self.name);
        }
        manager.publish(McpEvent::StatusChanged { server: self.name.clone() });
    }

    /// The connection performs the recovery itself, which matters when a pool owns that connection.
    async fn expired(&self) {
        let Some((manager, entry)) = self.parts() else { return };
        let retained = entry.snapshot(None);
        entry.advance(Transition::Failed { error: "MCP session expired".into(), retained, retry: Some(Retry::now()) });
        manager.publish(McpEvent::StatusChanged { server: self.name.clone() });
    }

    async fn changed(&self, kind: Kind) {
        let Some(manager) = self.manager.upgrade().map(|inner| McpManager { inner }) else { return };
        if let Some(entry) = self.entry.upgrade() {
            if kind == Kind::Skills && entry.conn.get().and_then(Conn::skills).is_some() && entry.retained().is_some() {
                entry.advance(Transition::Retain(None));
            }
            if matches!(kind, Kind::Tools | Kind::Skills) {
                manager.save(&entry);
            }
        }
        manager.publish(changed(kind, &self.name));
    }
}

/// The event announcing that a catalog of `server` changed (`changes`).
fn changed(kind: Kind, server: &str) -> McpEvent {
    let server = server.to_string();
    match kind {
        Kind::Tools => McpEvent::ToolsChanged { server },
        Kind::Resources => McpEvent::ResourcesChanged { server },
        Kind::Prompts => McpEvent::PromptsChanged { server },
        Kind::Skills => McpEvent::SkillsChanged { server },
    }
}

/// Connection callbacks run here (`callbacks`): once the Location is closing, in-flight callbacks are dropped and
/// later ones never start, so connections closing with the Location publish nothing. Clients re-fetch on MCP events,
/// which would boot the Location straight back up.
/// No identities configured: a server that names one has no token, as when no config defines it.
struct NoIdentities;

#[async_trait::async_trait]
impl oauth::McpIdentities for NoIdentities {
    fn oidc(&self, _id: &str) -> bool {
        false
    }
    fn name(&self, _id: &str) -> Option<String> {
        None
    }
    async fn token(&self, id: &str) -> Result<String, oauth::IdentityFailure> {
        Err(oauth::IdentityFailure::Other(format!("Identity \"{id}\" isn't defined. Add it to \"identities\" in your config.")))
    }
}

struct Callbacks(Weak<Inner>);

impl Runner for Callbacks {
    fn run(&self, work: BoxFuture<'static, ()>) {
        let closing = |inner: &Weak<Inner>| inner.upgrade().is_none_or(|inner| inner.closing.load(Ordering::SeqCst));
        if closing(&self.0) {
            return;
        }
        let inner = self.0.clone();
        tokio::spawn(async move {
            if !closing(&inner) {
                work.await;
            }
        });
    }
}

struct Inner {
    options: ManagerOptions,
    entries: Mutex<IndexMap<String, Arc<Entry>>>,
    locks: KeyedMutex,
    events: broadcast::Sender<McpEvent>,
    base: Mutex<IndexMap<String, ServerConfig>>,
    overrides: Mutex<IndexMap<String, Option<ServerConfig>>>,
    applied: Mutex<Option<IndexMap<String, ServerConfig>>>,
    reconcile_lock: tokio::sync::Mutex<()>,
    sink: Mutex<Option<EventSink>>,
    /// Set first by [`McpManager::shutdown`]: connections closing with the Location publish nothing and
    /// their callbacks never run, because clients re-fetch on MCP events, which would boot the Location
    /// straight back up (`mcp/index.ts` `callbacks`).
    closing: std::sync::atomic::AtomicBool,
    /// The tools the session tool registry lists ([`McpManager::registered_tools`]), once read.
    registered: Mutex<Option<Vec<Tool>>>,
    /// Bumped by every `ToolsChanged`; the registry reads the tools again once these settle.
    tools_changed: tokio::sync::watch::Sender<u64>,
    /// Experimental MCP Events subscriptions, by id. Each follows its event type while this service lives.
    followed: Mutex<IndexMap<String, Followed>>,
    /// The running stream of each subscription, by id.
    streams: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// Work tied to this Location's MCP service (see [`McpManager::spawn_scoped`]).
    scoped: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Client-hosted MCP servers attached over a connection the client opened, by name (see [`McpManager::attach`]).
    attached: Mutex<IndexMap<String, Vec<Arc<AttachedEntry>>>>,
    /// Attached connections lock separately so a configured server of the same name never contends.
    attached_locks: KeyedMutex,
    next_attached: std::sync::atomic::AtomicU64,
}

/// A client-hosted MCP server attached over a connection the client opened. Internal: never listed, never reconciled
/// against config, and removed entirely once its [`Attachment`] or connection closes. Connections attached under one
/// name stack; the most recent live one serves the name's tools.
struct AttachedEntry {
    id: u64,
    connection: Arc<Connection>,
    tools: Mutex<Vec<Tool>>,
}

/// Bounds re-listing the tools of an attached connection that takes over the top of its stack
/// (`FALLBACK_LIST_TIMEOUT`).
pub const FALLBACK_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A client-hosted MCP server attached with [`McpManager::attach`]. It serves its name's tools until it is closed or
/// dropped, or its connection closes; then the most recent remaining connection under the name takes over.
pub struct Attachment {
    manager: Weak<Inner>,
    name: String,
    id: u64,
    done: bool,
}

impl Attachment {
    /// Detaches the connection and closes it, waiting for the fallback's tool list to settle.
    pub async fn close(mut self) {
        self.done = true;
        if let Some(inner) = self.manager.upgrade() {
            McpManager { inner }.detach_locked(&self.name, self.id).await;
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let (Some(inner), Ok(runtime)) = (self.manager.upgrade(), tokio::runtime::Handle::try_current()) else { return };
        let (name, id) = (std::mem::take(&mut self.name), self.id);
        runtime.spawn(async move { McpManager { inner }.detach_locked(&name, id).await });
    }
}

/// How long `ToolsChanged` bursts settle before the session tool registry reads the tools again (`tool/mcp.ts`
/// `Stream.debounce("100 millis")`).
pub const TOOLS_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Receives every `mcp.*.changed` event synchronously, in publication order (see [`McpManager::on_event`]).
pub type EventSink = Arc<dyn Fn(&McpEvent) + Send + Sync>;

/// The MCP server registry for one Location. Cheap to clone.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

impl McpManager {
    pub fn new(options: ManagerOptions) -> Self {
        let (events, _) = broadcast::channel(1024);
        let (tools_changed, mut changes) = tokio::sync::watch::channel(0u64);
        let inner = Arc::new(Inner {
            options,
            entries: Mutex::new(IndexMap::new()),
            locks: KeyedMutex::default(),
            events,
            base: Mutex::new(IndexMap::new()),
            overrides: Mutex::new(IndexMap::new()),
            applied: Mutex::new(None),
            reconcile_lock: tokio::sync::Mutex::new(()),
            sink: Mutex::new(None),
            closing: Default::default(),
            registered: Mutex::new(None),
            tools_changed,
            followed: Mutex::new(IndexMap::new()),
            streams: Mutex::new(HashMap::new()),
            scoped: Mutex::new(Vec::new()),
            attached: Mutex::new(IndexMap::new()),
            attached_locks: KeyedMutex::default(),
            next_attached: Default::default(),
        });
        // `fork(pool.maintenance)`: expired saved listings are pruned once per process.
        if let Some(store) = inner.options.saved.clone() {
            match &inner.options.pool {
                Some(pool) => pool.maintain(store),
                None => resilience::prune_in_background(store),
            }
        }
        // `tool/mcp.ts`: after the initial registration, `ToolsChanged` bursts settle for 100 ms before the
        // registry reads the tools again.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&inner);
            runtime.spawn(async move {
                while changes.changed().await.is_ok() {
                    loop {
                        match tokio::time::timeout(TOOLS_DEBOUNCE, changes.changed()).await {
                            Ok(Ok(())) => continue,
                            Ok(Err(_)) => return,
                            Err(_) => break,
                        }
                    }
                    let Some(inner) = weak.upgrade() else { return };
                    let manager = McpManager { inner };
                    let tools = manager.tools();
                    *manager.inner.registered.lock() = Some(tools);
                }
            });
        }
        Self { inner }
    }

    /// Subscribes to `mcp.*.changed` events.
    pub fn subscribe(&self) -> broadcast::Receiver<McpEvent> {
        self.inner.events.subscribe()
    }

    /// Delivers every event to `sink` as it is published, before the broadcast subscribers see it. Upstream
    /// publishes on the bus directly, so the startup `pending` statuses precede whatever the caller
    /// publishes after [`McpManager::set_servers`] returns (the location boot's `*.updated` burst).
    pub fn on_event(&self, sink: EventSink) {
        *self.inner.sink.lock() = Some(sink);
    }

    fn closing(&self) -> bool {
        self.inner.closing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// True once [`McpManager::shutdown`] began: the Location is going away.
    pub fn is_closing(&self) -> bool {
        self.closing()
    }

    fn publish(&self, event: McpEvent) {
        if self.closing() {
            return;
        }
        if matches!(event, McpEvent::ToolsChanged { .. }) {
            self.inner.tools_changed.send_modify(|n| *n += 1);
        }
        let sink = self.inner.sink.lock().clone();
        if let Some(sink) = sink {
            sink(&event);
        }
        let _ = self.inner.events.send(event);
    }

    fn entry(&self, name: &str) -> Option<Arc<Entry>> {
        self.inner.entries.lock().get(name).cloned()
    }

    fn require(&self, name: &str) -> Result<Arc<Entry>, ManagerError> {
        self.entry(name).ok_or_else(|| ManagerError::NotFound(name.to_string()))
    }

    /// The effective server map: runtime overrides win, removed names are ignored, then the
    /// built-in codemode defaults apply.
    fn effective(&self) -> IndexMap<String, ServerConfig> {
        let overrides = self.inner.overrides.lock().clone();
        let mut servers: IndexMap<String, ServerConfig> =
            overrides.iter().filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v))).collect();
        for (name, config) in self.inner.base.lock().iter() {
            if servers.contains_key(name) || overrides.get(name).is_some_and(Option::is_none) {
                continue;
            }
            servers.insert(name.clone(), config.clone());
        }
        apply_codemode_defaults(&mut servers);
        servers
    }

    /// Loads (or reloads after `config.updated`) the configured servers — the output of
    /// [`crate::config::merge_documents`] after policy filtering — and reconciles.
    ///
    /// The first call creates every entry as `pending`, marks disabled ones and starts the rest
    /// in the background. Later calls replace servers whose config changed (deep equality),
    /// remove missing ones and leave unchanged ones alone.
    pub async fn set_servers(&self, servers: IndexMap<String, ServerConfig>) {
        *self.inner.base.lock() = servers;
        self.reconcile().await;
    }

    async fn reconcile(&self) {
        let _permit = self.inner.reconcile_lock.lock().await;
        let servers = self.effective();
        let initial = self.inner.applied.lock().is_none() && self.inner.entries.lock().is_empty();
        if initial {
            let started = tokio::time::Instant::now();
            let entries: Vec<(String, Arc<Entry>)> =
                servers.iter().map(|(name, config)| (name.clone(), self.make_entry(name, config.clone(), started))).collect();
            {
                let mut map = self.inner.entries.lock();
                for (name, entry) in &entries {
                    map.insert(name.clone(), entry.clone());
                }
            }
            *self.inner.applied.lock() = Some(servers);
            // Saved tools are available before any connection starts, so the first step need not wait for them.
            futures::future::join_all(entries.iter().map(|(name, entry)| self.load(name, entry))).await;
            // Initial connections stay asynchronous so one slow server does not block startup.
            let mut starting = Vec::new();
            for (name, entry) in entries {
                if entry.config.disabled() {
                    entry.advance(Transition::Disabled);
                    entry.open_startup();
                    self.publish(McpEvent::StatusChanged { server: name });
                    continue;
                }
                starting.push((name, entry));
            }
            // Upstream forks each startup, and the forked fibers announce `pending` before the State
            // notification that started them returns; announcing here keeps that order.
            for (name, entry) in &starting {
                entry.announced.store(true, Ordering::SeqCst);
                self.publish(McpEvent::StatusChanged { server: name.clone() });
            }
            for (name, entry) in starting {
                let this = self.clone();
                tokio::spawn(async move {
                    let _guard = this.inner.locks.lock(&name).await;
                    // connect() or disconnect() may have settled the server while this startup waited to run.
                    if !entry.starting() {
                        entry.announced.store(false, Ordering::SeqCst);
                        entry.open_startup();
                        return;
                    }
                    entry.conn().start().await;
                });
            }
            return;
        }
        let previous = self.inner.applied.lock().clone().unwrap_or_default();
        let mut names: Vec<String> = previous.keys().cloned().collect();
        for name in servers.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        for name in names {
            let before = previous.get(&name);
            let after = servers.get(&name);
            if before == after {
                if let Some(entry) = self.entry(&name)
                    && let Some(identity) = entry.identity.clone()
                    && *entry.definition.lock() != self.inner.options.identities.as_ref().and_then(|i| i.definition(&identity))
                {
                    let _guard = self.inner.locks.lock(&name).await;
                    self.reregister(&name, &entry).await;
                }
                continue;
            }
            let _guard = self.inner.locks.lock(&name).await;
            match after {
                None => self.remove_server(&name).await,
                Some(config) => self.replace_server(&name, config.clone()).await,
            }
        }
        *self.inner.applied.lock() = Some(servers);
    }

    /// `reregister` (2.6.4 #71235): an identity's definition isn't part of the server's config. When it changes, the
    /// sign-in the server offers is registered again. A connection reads the identity's token as it goes, so it stays
    /// up; only a server waiting for sign-in tries again, as the changed identity may now give it a token.
    async fn reregister(&self, name: &str, entry: &Arc<Entry>) {
        let identities = self.inner.options.identities.as_ref();
        let previous = entry.integration();
        let next = Entry::integration_for(name, &entry.config, entry.invalid.as_deref(), entry.identity.as_deref(), identities);
        *entry.integration_id.lock() = next.clone();
        *entry.definition.lock() = entry.identity.as_deref().and_then(|id| identities.and_then(|i| i.definition(id)));
        if entry.needs_auth() {
            entry.advance(Transition::Reset(entry.snapshot(None)));
            entry.conn().stop().await;
            entry.conn().start().await;
            return;
        }
        if next != previous {
            self.publish(McpEvent::StatusChanged { server: name.to_string() });
        }
    }

    /// `disposeServer`.
    async fn dispose_server(&self, name: &str, entry: &Entry) {
        let changed = entry.advance(Transition::Reset(None));
        entry.conn().stop().await;
        if changed {
            self.retained_changed(name);
        }
    }

    async fn replace_server(&self, name: &str, config: ServerConfig) {
        if let Some(previous) = self.entry(name) {
            self.dispose_server(name, &previous).await;
        }
        let entry = self.make_entry(name, config, tokio::time::Instant::now());
        self.inner.entries.lock().insert(name.to_string(), entry.clone());
        self.load(name, &entry).await;
        if entry.config.disabled() {
            entry.advance(Transition::Disabled);
            self.publish(McpEvent::StatusChanged { server: name.to_string() });
        } else {
            entry.conn().start().await;
        }
        // Settle startup however the replacement ended, so readers cannot hang.
        entry.advance(Transition::Settled);
        entry.open_startup();
    }

    async fn remove_server(&self, name: &str) {
        let Some(entry) = self.entry(name) else { return };
        self.dispose_server(name, &entry).await;
        // Credentials are keyed by name + URL and intentionally survive removal.
        self.inner.entries.lock().shift_remove(name);
        self.publish(McpEvent::StatusChanged { server: name.to_string() });
    }

    /// `makeEntry`: the server's entry with its connection, pooled when its config asks for that.
    fn make_entry(&self, name: &str, config: ServerConfig, started: tokio::time::Instant) -> Arc<Entry> {
        let entry = Entry::new(name, config, started, self.inner.options.identities.as_ref());
        let options = &self.inner.options;
        let weak_entry = Arc::downgrade(&entry);
        let credentials = options.credentials.clone();
        // The credential one start connects with (`selectCredential`).
        let select_credential = {
            let (weak, manager, server) = (weak_entry.clone(), Arc::downgrade(&self.inner), name.to_string());
            move || {
                let (weak, manager, server) = (weak.clone(), manager.clone(), server.clone());
                async move {
                    let (Some(entry), Some(inner)) = (weak.upgrade(), manager.upgrade()) else { return Ok(None) };
                    McpManager { inner }.select_credential(&server, &entry, true).await
                }
            }
        };
        let provider = {
            let (weak, credentials, server) = (weak_entry.clone(), credentials.clone(), name.to_string());
            let identities = options.identities.clone();
            move |credential: Option<crate::oauth::StoredCredential>| -> Option<Arc<crate::oauth::ConnectAuth>> {
                let entry = weak.upgrade()?;
                if let (ServerConfig::Remote(_), Some(identity)) = (&entry.config, &entry.identity) {
                    let identities = identities.clone().unwrap_or_else(|| Arc::new(NoIdentities));
                    return Some(Arc::new(crate::oauth::ConnectAuth::identity(&server, identity, identities)));
                }
                let (ServerConfig::Remote(remote), Some(_)) = (&entry.config, entry.integration()) else { return None };
                Some(Arc::new(oauth::connect_provider(
                    remote,
                    credential,
                    credentials.as_ref(),
                    Fetcher::new(server.clone()).with_base_headers(remote.headers.clone()),
                )))
            }
        };
        let auth_provider: AuthProvider = {
            let (select_credential, provider) = (select_credential.clone(), provider.clone());
            Arc::new(move || {
                let (select_credential, provider) = (select_credential.clone(), provider.clone());
                Box::pin(async move { Ok(provider(select_credential().await?)) })
            })
        };
        let link = LinkInput {
            name: name.to_string(),
            config: entry.config.clone(),
            directory: options.directory.clone(),
            shared: false,
            skills: options.skills,
            apps: options.apps,
            client_info: options.client_info.clone(),
            auth_provider,
            elicitation: options.elicitation.clone(),
            lock: self.inner.locks.get(name),
            callbacks: Arc::new(Callbacks(Arc::downgrade(&self.inner))),
            fork: Arc::new(Callbacks(Arc::downgrade(&self.inner))),
            events: Arc::new(EntryEvents { manager: Arc::downgrade(&self.inner), name: name.to_string(), entry: weak_entry }),
        };
        if let Some(reason) = entry.invalid.clone() {
            let _ = entry.conn.set(Conn::Invalid { reason, events: link.events.clone() });
            return entry;
        }
        let conn = match options.pool.clone().filter(|_| pool::pooled(&entry.config)) {
            None => Conn::Direct(Link::new(link)),
            Some(pool) => {
                let config = link.config.clone();
                let (directory, client_info, skills, apps) =
                    (options.directory.clone(), options.client_info.clone(), options.skills, options.apps);
                let select: pool::Select = Arc::new(move || {
                    let (config, directory, client_info) = (config.clone(), directory.clone(), client_info.clone());
                    let (select_credential, provider) = (select_credential.clone(), provider.clone());
                    Box::pin(async move {
                        if let ServerConfig::Local(local) = &config {
                            // Resolved exactly as the spawn resolves it, `~` included, so the key matches where the
                            // server runs.
                            let cwd = crate::connection::resolve_cwd(&directory, local.cwd.as_deref());
                            let key = pool::key(&pool::KeyInput {
                                config: &config,
                                cwd: Some(&cwd),
                                credential: None,
                                client_info: Some(&client_info),
                                skills,
                                apps,
                            });
                            return Selection { key, auth_provider: crate::link::no_auth() };
                        }
                        let credential = select_credential().await;
                        let id = credential.as_ref().ok().and_then(|c| c.as_ref().map(|c| c.id.clone()));
                        let key = pool::key(&pool::KeyInput {
                            config: &config,
                            cwd: None,
                            credential: id.as_deref(),
                            client_info: Some(&client_info),
                            skills,
                            apps,
                        });
                        let auth_provider: AuthProvider = Arc::new(move || {
                            let result = credential.clone().map(|c| provider(c));
                            Box::pin(async move { result })
                        });
                        Selection { key, auth_provider }
                    })
                });
                Conn::Pooled(pool.connection(PoolInput { link, select }))
            }
        };
        let _ = entry.conn.set(conn);
        entry
    }

    /// Retained tools and skills appear and vanish together (`retainedChanged`).
    fn retained_changed(&self, name: &str) {
        self.publish(McpEvent::ToolsChanged { server: name.to_string() });
        self.publish(McpEvent::SkillsChanged { server: name.to_string() });
    }

    /// The credential one start connects with: the integration's latest, or none (`selectCredential`). Read it once
    /// per start and pass the result along, so anything keyed on it and the provider it builds agree on the account.
    /// If another process switched accounts, the previous account's retained tools go at the source.
    async fn select_credential(
        &self,
        name: &str,
        entry: &Entry,
        clear: bool,
    ) -> Result<Option<crate::oauth::StoredCredential>, String> {
        let owner = entry.credentials_of();
        let (ServerConfig::Remote(_), Some(integration_id)) = (&entry.config, owner.as_ref()) else {
            return Ok(None);
        };
        let credential = match &self.inner.options.credentials {
            Some(store) => store.list(integration_id).await.map(|mut rows| rows.pop()).map_err(|e| e.to_string())?,
            None => None,
        };
        let selected = credential.as_ref().map(|c| c.id.clone());
        let previous = entry.credential.lock().replace(selected.clone());
        if clear && previous.is_some_and(|previous| previous != selected) && entry.advance(Transition::Retain(None)) {
            self.retained_changed(name);
        }
        Ok(credential)
    }

    /// `savedKeys`: where a server's listing is saved. A local server saves under its resolved working directory and
    /// without one, and reads the first it finds.
    fn saved_keys(&self, entry: &Entry, credential: Option<&str>) -> Vec<String> {
        let workspace = self.inner.options.workspace_id.as_deref();
        let key = |cwd: Option<&str>| resilience::saved_key(workspace, &entry.config, credential, cwd);
        match &entry.config {
            ServerConfig::Local(local) => {
                let cwd = crate::connection::resolve_cwd(&self.inner.options.directory, local.cwd.as_deref());
                vec![key(Some(&cwd.to_string_lossy())), key(None)]
            }
            ServerConfig::Remote(_) => vec![key(None)],
        }
    }

    /// `readSaved`: the listing a server saved under its current credential, if any.
    async fn read_saved(&self, name: &str, entry: &Entry) -> Option<Retained> {
        let store = self.inner.options.saved.clone()?;
        // A server that uses an identity keeps no listing across restarts: another account (or none) could load it.
        if entry.config.disabled() || entry.identity.is_some() {
            return None;
        }
        let credential = self.select_credential(name, entry, false).await.ok().flatten();
        self.saved_keys(entry, credential.as_ref().map(|c| c.id.as_str())).into_iter().find_map(|key| {
            let saved = resilience::decode_saved(&store.get(&key)?)?;
            // Saved skills are checked against the skill entry schema, and used only with MCP Skills on.
            let skills = if self.inner.options.skills && !saved.skills.is_empty() {
                Arc::new(crate::skills::decode_saved(&saved.skills))
            } else {
                crate::link::no_skills()
            };
            Some(Retained { tools: Arc::new(saved.tools), instructions: saved.instructions, skills })
        })
    }

    /// `load`: a server starts out with the listing it saved last.
    async fn load(&self, name: &str, entry: &Entry) {
        if let Some(saved) = self.read_saved(name, entry).await
            && entry.advance(Transition::Retain(Some(saved)))
        {
            self.retained_changed(name);
        }
    }

    /// `save`: the listing and its credential identity are captured before writing, so a later reconnect cannot save
    /// one connection's tools under another connection's key.
    fn save(&self, entry: &Entry) {
        let Some(store) = self.inner.options.saved.clone() else { return };
        if entry.identity.is_some() {
            return;
        }
        let Some(tools) = entry.conn.get().and_then(Conn::tools) else { return };
        let instructions = entry.connection().and_then(|c| c.instructions());
        let skills = entry
            .conn()
            .skills()
            .or_else(|| entry.retained().map(|r| r.skills))
            .unwrap_or_else(crate::link::no_skills);
        let value = resilience::encode_saved(resilience::now_ms(), &tools, instructions.as_deref(), &skills);
        for key in self.saved_keys(entry, entry.credential_id().as_deref()) {
            store.set(&key, &value);
        }
    }

    /// `ensureReady`: a server waiting to reconnect reconnects once its backoff is due, and one waiting for sign-in
    /// checks for an account another process selected.
    async fn ensure_ready(&self, name: &str, entry: &Arc<Entry>) {
        let (name, entry) = (name.to_string(), entry.clone());
        if entry.retry().is_some() {
            let _ = self
                .transition(move |this| async move {
                    let _guard = this.inner.locks.lock(&name).await;
                    this.revive(&entry).await;
                    Ok(())
                })
                .await;
        } else if entry.needs_auth() {
            let _ = self
                .transition(move |this| async move {
                    let _guard = this.inner.locks.lock(&name).await;
                    this.reauthenticate(&name, &entry).await;
                    Ok(())
                })
                .await;
        }
    }

    /// `revive`: reconnects only when a request needs the server. The caller holds the server lock, so concurrent
    /// requests share one attempt; a failed attempt leaves its backoff in place for the others to observe.
    async fn revive(&self, entry: &Entry) {
        let Some(scheduled) = entry.retry() else { return };
        if entry.connection().is_some() || tokio::time::Instant::now() < scheduled.retry_at {
            return;
        }
        entry.conn().start().await;
    }

    /// `reauthenticate`: credential events reach only this process, so a server waiting for sign-in also checks for an
    /// account another process selected. Runs under the server lock.
    async fn reauthenticate(&self, name: &str, entry: &Arc<Entry>) {
        if !self.entry(name).is_some_and(|current| Arc::ptr_eq(&current, entry)) || !entry.needs_auth() {
            return;
        }
        let previous = entry.credential.lock().clone();
        let Ok(selected) = self.select_credential(name, entry, true).await else { return };
        if previous == Some(selected.map(|c| c.id)) {
            return;
        }
        self.switch_credential(name, entry).await;
    }

    /// `switchCredential`: another account's tools never carry over, even when the new start ends in needs_auth; the
    /// server swaps directly to a listing saved for the new credential (or none) in one step. Runs under the server
    /// lock.
    async fn switch_credential(&self, name: &str, entry: &Entry) {
        entry.conn().stop().await;
        let previous = entry.retained();
        let saved = self.read_saved(name, entry).await;
        let changed = previous.is_some() || saved.is_some();
        entry.advance(Transition::Reset(saved));
        if changed {
            self.retained_changed(name);
        }
        entry.conn().start().await;
    }

    /// `connected`: the server once its startup settled and, when a reconnect is due, after it.
    async fn connected(&self, name: &str) -> Result<(Arc<Entry>, Option<Arc<Connection>>), ManagerError> {
        let entry = self.require(name)?;
        entry.await_startup().await;
        self.ensure_ready(name, &entry).await;
        let client = entry.connection();
        Ok((entry, client))
    }

    // ---- public interface -------------------------------------------------------------------    // ---- public interface -------------------------------------------------------------------

    /// `servers()`: `{name, status, title?, integrationID?}` sorted by name.
    pub fn servers(&self) -> Vec<ServerInfo> {
        let mut servers: Vec<ServerInfo> = self
            .inner
            .entries
            .lock()
            .iter()
            .map(|(name, entry)| ServerInfo {
                name: name.clone(),
                status: entry.status(),
                title: entry.connection().and_then(|c| server_title(c.client().server_info())),
                integration_id: entry.integration(),
            })
            .collect();
        servers.sort_by(|a, b| locale_cmp(&a.name, &b.name));
        servers
    }

    pub fn status(&self, server: &str) -> Option<Status> {
        self.entry(server).map(|e| e.status())
    }

    /// The OAuth integration id of a remote server (`None` for local servers or `oauth: false`).
    pub fn integration_id(&self, server: &str) -> Option<String> {
        self.entry(server).and_then(|e| e.integration())
    }

    /// Waits until the server's first connect attempt has settled.
    pub async fn wait_ready(&self, server: &str) -> Result<(), ManagerError> {
        self.require(server)?.await_startup().await;
        Ok(())
    }

    /// `awaitStartup`: waits for servers that are still connecting, each until it settles or until its startup grace
    /// window ([`STARTUP_GRACE`] from when its attempt began) ends. Servers past their window never wait.
    pub async fn await_startup(&self) {
        let now = tokio::time::Instant::now();
        let entries: Vec<(String, Arc<Entry>)> =
            self.inner.entries.lock().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        // Servers without retained tools have nothing a call could revive, so a due cold-start retry runs here.
        for (name, entry) in &entries {
            let due = entry.retry().is_some_and(|retry| now >= retry.retry_at);
            if due && entry.retained().is_none() {
                let (this, name, entry) = (self.clone(), name.clone(), entry.clone());
                Callbacks(Arc::downgrade(&self.inner)).run(Box::pin(async move {
                    let _guard = this.inner.locks.lock(&name).await;
                    this.revive(&entry).await;
                }));
            }
        }
        let waits: Vec<_> = entries
            .iter()
            .filter_map(|(_, entry)| {
                let phase = entry.phase.lock();
                let attempt = phase.starting()?;
                // Background retries never hold a step; only a first start or a manual reconnect does.
                if attempt.retained.is_some() || attempt.retry.is_some() {
                    return None;
                }
                let deadline = attempt.started + STARTUP_GRACE;
                (deadline > now).then(|| (attempt.settled.subscribe(), deadline))
            })
            .collect();
        futures::future::join_all(waits.into_iter().map(|(mut settled, deadline)| async move {
            let _ = tokio::time::timeout_at(deadline, settled.wait_for(|done| *done)).await;
        }))
        .await;
    }

    /// `mcpTools.flush` (`tool/mcp.ts`): gives servers still connecting a bounded chance to finish
    /// ([`McpManager::await_startup`]), then brings the registered tools up to date without waiting for the debounced
    /// reload. Slow servers miss this step's tools and join once they publish a change.
    pub async fn flush(&self) {
        self.await_startup().await;
        let current = self.tools();
        let mut registered = self.inner.registered.lock();
        if registered.as_ref() != Some(&current) {
            *registered = Some(current);
        }
    }

    /// Runtime add/replace (not persisted); connects immediately.
    pub async fn add(&self, server: &str, config: ServerConfig) {
        self.inner.overrides.lock().insert(server.to_string(), Some(config));
        self.reconcile().await;
    }

    /// Runs a requested lifecycle operation to the end even if its caller goes away, such as a client dropping the
    /// HTTP request (`transition`). Stopped halfway, a server stays `pending` after a cancelled connect, or
    /// `connected` with no connection after a cancelled disconnect.
    async fn transition<F, Fut>(&self, run: F) -> Result<(), ManagerError>
    where
        F: FnOnce(McpManager) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), ManagerError>> + Send + 'static,
    {
        tokio::spawn(run(self.clone())).await.unwrap_or_else(|error| Err(ManagerError::Other(error.to_string())))
    }

    /// Stop + start; overrides `disabled` until restart.
    pub async fn connect(&self, server: &str) -> Result<(), ManagerError> {
        let server = server.to_string();
        self.transition(move |this| async move {
            let _guard = this.inner.locks.lock(&server).await;
            let entry = this.require(&server)?;
            // `restart`: a manual reconnect keeps the last tools until the new connection lists its own.
            entry.advance(Transition::Reset(entry.snapshot(None)));
            entry.conn().stop().await;
            entry.conn().start().await;
            Ok(())
        })
        .await
    }

    /// Stop and mark `disabled` until reconnect.
    pub async fn disconnect(&self, server: &str) -> Result<(), ManagerError> {
        let server = server.to_string();
        self.transition(move |this| async move {
            let _guard = this.inner.locks.lock(&server).await;
            let entry = this.require(&server)?;
            entry.conn().stop().await;
            if entry.advance(Transition::Disabled) {
                this.retained_changed(&server);
            }
            this.publish(McpEvent::StatusChanged { server });
            Ok(())
        })
        .await
    }

    /// Removes the server until restart (credentials survive).
    pub async fn remove(&self, server: &str) -> Result<(), ManagerError> {
        self.require(server)?;
        self.inner.overrides.lock().insert(server.to_string(), None);
        self.reconcile().await;
        Ok(())
    }

    /// The tools the session tool registry lists (`tool/mcp.ts`): read once when first needed (after the servers'
    /// first connection attempts settled), then again only once `ToolsChanged` events have settled for
    /// [`TOOLS_DEBOUNCE`]. A step that starts right after a server went away still lists its tools.
    pub fn registered_tools(&self) -> Vec<Tool> {
        self.inner.registered.lock().get_or_insert_with(|| self.tools()).clone()
    }

    /// All connected tools sorted by server, then name. Attached clients contribute the tools of the top connection of
    /// each name; like [`McpManager::call_tool`], an attached client's tool shadows a configured server's tool of the
    /// same name.
    pub fn tools(&self) -> Vec<Tool> {
        let clients: Vec<Tool> = self
            .inner
            .attached
            .lock()
            .values()
            .filter_map(|stack| stack.last().map(|top| top.tools.lock().clone()))
            .flatten()
            .collect();
        let shadowed: std::collections::HashSet<(&str, &str)> =
            clients.iter().map(|t| (t.server.as_str(), t.name.as_str())).collect();
        let mut tools: Vec<Tool> = self
            .inner
            .entries
            .lock()
            .iter()
            .flat_map(|(name, e)| e.tools(name))
            .filter(|t| !shadowed.contains(&(t.server.as_str(), t.name.as_str())))
            .collect();
        tools.extend(clients.iter().cloned());
        tools.sort_by(|a, b| locale_cmp(&a.server, &b.server).then_with(|| locale_cmp(&a.name, &b.name)));
        tools
    }

    /// Calls a tool; waits for the server's startup to settle first.
    pub async fn call_tool(
        &self,
        server: &str,
        name: &str,
        args: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<ToolResult, ManagerError> {
        // An attached client owns the tools it lists, even when a configured server shares its name, and owns its
        // name outright when no configured server has it.
        let client = self.inner.attached.lock().get(server).and_then(|stack| stack.last().cloned());
        if let Some(client) = client
            && (client.tools.lock().iter().any(|t| t.name == name) || self.entry(server).is_none())
        {
            let result = client
                .connection
                .call_tool(name, args, session_id)
                .await
                .map_err(|error| tool_call_error(server, name, "client", &error))?;
            return Ok(ToolResult {
                server: server.to_string(),
                tool: name.to_string(),
                is_error: result.is_error,
                structured: result.structured,
                content: result.content,
                blocks: result.blocks,
                meta: result.meta,
            });
        }
        let (entry, connection) = self.connected(server).await?;
        let Some(connection) = connection else {
            return Err(ManagerError::ToolCall {
                server: server.to_string(),
                tool: name.to_string(),
                message: entry.unavailable(server),
            });
        };
        // A call our own reconnect cut off had been sent and may have run, so it fails here instead of being sent
        // again: the interruption never reaches `recovering`.
        let result = entry
            .conn()
            .recovering(connection, |c, elicitation| {
                let args = args.clone();
                async move {
                    match c.call_tool_for(name, args, session_id, elicitation).await {
                        Err(McpError::RequestInterrupted { .. }) => Ok(Err(format!(
                            "MCP tool \"{name}\" on server \"{server}\" was interrupted when the connection was replaced. It may already have run, and OpenCode did not repeat it. Check before calling it again."
                        ))),
                        other => other.map(Ok),
                    }
                }
            })
            .await
            .map_err(|error| tool_call_error(server, name, "server", &error))?
            .map_err(|message| ManagerError::ToolCall { server: server.to_string(), tool: name.to_string(), message })?;
        Ok(ToolResult {
            server: server.to_string(),
            tool: name.to_string(),
            is_error: result.is_error,
            structured: result.structured,
            content: result.content,
            blocks: result.blocks,
            meta: result.meta,
        })
    }

    /// Each server's trimmed, non-empty `instructions`, sorted by server: a connected server's own, or the ones it
    /// kept from its last listing while it is down. An attached client's instructions speak for its name, as its
    /// tools do; the newest live one serves.
    pub fn instructions(&self) -> Vec<(String, String)> {
        let clients: Vec<(String, String)> = self
            .inner
            .attached
            .lock()
            .iter()
            .filter_map(|(name, stack)| stack.last()?.connection.instructions().map(|i| (name.clone(), i)))
            .collect();
        let mut out: Vec<(String, String)> = self
            .inner
            .entries
            .lock()
            .iter()
            .filter(|(name, _)| !clients.iter().any(|(client, _)| client == *name))
            .filter_map(|(name, e)| {
                let instructions = e.connection().and_then(|c| c.instructions()).or_else(|| e.retained()?.instructions);
                instructions.map(|i| (name.clone(), i))
            })
            .collect();
        out.extend(clients);
        out.sort_by(|a, b| locale_cmp(&a.0, &b.0));
        out
    }

    /// All prompts sorted by server, then name.
    pub fn prompts(&self) -> Vec<Prompt> {
        let mut prompts: Vec<Prompt> =
            self.inner.entries.lock().iter().flat_map(|(name, e)| e.prompts(name)).collect();
        prompts.sort_by(|a, b| locale_cmp(&a.server, &b.server).then_with(|| locale_cmp(&a.name, &b.name)));
        prompts
    }

    /// `prompts/get`; `Ok(None)` without a client. A failed request fails with its message.
    pub async fn prompt(
        &self,
        server: &str,
        name: &str,
        args: Option<IndexMap<String, String>>,
    ) -> Result<Option<PromptResult>, ManagerError> {
        let (entry, connection) = self.connected(server).await?;
        let Some(connection) = connection else { return Ok(None) };
        let result = entry
            .conn()
            .recovering(connection, |c, elicitation| {
                let args = args.clone();
                async move { c.prompt_for(name, args.as_ref(), elicitation).await }
            })
            .await
            .map_err(|error| ManagerError::Other(error.to_string()))?;
        let Value::Object(raw) = result else { return Ok(None) };
        Ok(Some(PromptResult {
            server: server.to_string(),
            name: name.to_string(),
            description: raw.get("description").and_then(Value::as_str).map(String::from),
            messages: raw.get("messages").and_then(Value::as_array).cloned().unwrap_or_default(),
            raw,
        }))
    }

    async fn load_catalog(&self, name: &str, entry: &Arc<Entry>, connection: Arc<Connection>) -> Result<ResourceCatalog, McpError> {
        let (resources, templates) = entry
            .conn()
            .recovering(connection, |c, _| async move {
                // Some servers declare resources without implementing template listing.
                let (resources, templates) = tokio::join!(c.resources(), c.resource_templates());
                Ok((resources?, templates.unwrap_or_default()))
            })
            .await?;
        let s = |v: &serde_json::Map<String, Value>, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Ok(ResourceCatalog {
            resources: resources
                .iter()
                .map(|r| Resource {
                    server: name.to_string(),
                    name: s(r, "name").unwrap_or_default(),
                    uri: s(r, "uri").unwrap_or_default(),
                    description: s(r, "description"),
                    mime_type: s(r, "mimeType"),
                })
                .collect(),
            templates: templates
                .iter()
                .map(|t| ResourceTemplate {
                    server: name.to_string(),
                    name: s(t, "name").unwrap_or_default(),
                    uri_template: s(t, "uriTemplate").unwrap_or_default(),
                    description: s(t, "description"),
                    mime_type: s(t, "mimeType"),
                })
                .collect(),
        })
    }

    /// Merged catalog of every connected server; per-server failures yield an empty catalog.
    pub async fn resource_catalog(&self) -> ResourceCatalog {
        let entries: Vec<(String, Arc<Entry>)> =
            self.inner.entries.lock().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let futures = entries.into_iter().map(|(name, entry)| async move {
            match entry.connection() {
                Some(c) => self.load_catalog(&name, &entry, c).await.unwrap_or_default(),
                None => ResourceCatalog::default(),
            }
        });
        merge_catalogs(futures::future::join_all(futures).await)
    }

    /// Catalog of one server (errors propagate).
    pub async fn resources(&self, server: &str) -> Result<ResourceCatalog, McpError> {
        let (entry, connection) = self.connected(server).await.map_err(|e| McpError::other(e.to_string()))?;
        let Some(connection) = connection else { return Ok(ResourceCatalog::default()) };
        Ok(merge_catalogs(vec![self.load_catalog(server, &entry, connection).await?]))
    }

    /// `resources/read`; `Ok(None)` when not connected or the server lacks resources.
    pub async fn read_resource(&self, server: &str, uri: &str) -> Result<Option<ResourceContent>, McpError> {
        let (entry, connection) = self.connected(server).await.map_err(|e| McpError::other(e.to_string()))?;
        let Some(connection) = connection else { return Ok(None) };
        let result = entry
            .conn()
            .recovering(connection, |c, elicitation| async move { c.read_resource_for(uri, elicitation).await })
            .await?;
        let Some(result) = result else { return Ok(None) };
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let contents = result
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|part| {
                // MCP Apps keep a view's CSP and permissions in its `_meta`.
                let meta = part.get("_meta").and_then(Value::as_object).cloned();
                if part.get("text").is_some() {
                    ResourceContentPart::Text {
                        uri: s(part, "uri").unwrap_or_default(),
                        text: s(part, "text").unwrap_or_default(),
                        mime_type: s(part, "mimeType"),
                        meta,
                    }
                } else {
                    ResourceContentPart::Blob {
                        uri: s(part, "uri").unwrap_or_default(),
                        blob: s(part, "blob").unwrap_or_default(),
                        mime_type: s(part, "mimeType"),
                        meta,
                    }
                }
            })
            .collect();
        Ok(Some(ResourceContent { server: server.to_string(), uri: uri.to_string(), contents }))
    }

    // ---- MCP Skills (experimental) ------------------------------------------------------------

    /// `mcp_apps` as it was when the Location's MCP service started: servers attach views to their tools, tools only
    /// their app may see are kept from the model, and a view's routes answer.
    pub fn apps(&self) -> bool {
        self.inner.options.apps
    }

    /// `skills()`: the skill entries servers list through MCP Skills, or, for a server that is down, the ones it kept.
    /// None without `mcp_skills`. Experimental: MCP Skills is a beta extension.
    pub fn skills(&self) -> Vec<(String, crate::skills::SkillEntry)> {
        if !self.inner.options.skills {
            return vec![];
        }
        let entries: Vec<(String, Arc<Entry>)> = self.inner.entries.lock().iter().map(|(n, e)| (n.clone(), e.clone())).collect();
        entries
            .into_iter()
            .flat_map(|(name, entry)| {
                let listed = entry.conn.get().and_then(Conn::skills).or_else(|| entry.retained().map(|r| r.skills)).unwrap_or_default();
                listed.iter().map(|skill| (name.clone(), skill.clone())).collect::<Vec<_>>()
            })
            .collect()
    }

    /// `getSkill`: one skill of a server by its `SKILL.md` URI, listed or not (`skills/get`). No file is read.
    pub async fn get_skill(&self, server: &str, uri: &str) -> Result<crate::skills::SkillEntry, McpError> {
        let (entry, connection) = self.connected(server).await.map_err(|e| McpError::other(e.to_string()))?;
        let Some(connection) = connection else { return Err(McpError::other(entry.unavailable(server))) };
        let name = server.to_string();
        entry
            .conn()
            .recovering(connection, |c, _| {
                let name = name.clone();
                async move {
                    if !c.offers_skills() {
                        return Err(McpError::other(format!("MCP server \"{name}\" does not offer skills")));
                    }
                    c.get_skill(uri).await
                }
            })
            .await
    }

    /// `readSkill`: one verified file of a skill from the server that listed it, its `SKILL.md` when `reference` is
    /// `None`.
    pub async fn read_skill(
        &self,
        server: &str,
        skill: &crate::skills::SkillEntry,
        reference: Option<&str>,
    ) -> Result<crate::skills::SkillFile, McpError> {
        let (entry, connection) = self.connected(server).await.map_err(|e| McpError::other(e.to_string()))?;
        let Some(connection) = connection else { return Err(McpError::other(entry.unavailable(server))) };
        let name = server.to_string();
        entry
            .conn()
            .recovering(connection, |c, _| {
                let name = name.clone();
                async move {
                    if !c.offers_skills() {
                        return Err(McpError::other(format!("MCP server \"{name}\" does not offer skills")));
                    }
                    c.read_skill(skill, reference).await
                }
            })
            .await
    }

    // ---- MCP Events (experimental) ------------------------------------------------------------

    /// Runs `work` for as long as this Location's MCP service lives: [`McpManager::shutdown`] stops it, as closing
    /// the Location's plugin scope interrupts what a tool forked into it upstream (the MCP event watches).
    pub fn spawn_scoped(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        if self.closing() {
            return;
        }
        let mut scoped = self.inner.scoped.lock();
        scoped.retain(|task| !task.is_finished());
        scoped.push(tokio::spawn(work));
    }

    /// Experimental: MCP Events of a connected server that offers them.
    pub async fn events(&self, server: &str) -> Result<Option<crate::events::Events>, ManagerError> {
        let (entry, _) = self.connected(server).await?;
        Ok(entry.conn.get().and_then(Conn::events))
    }

    /// What `follow` opens each time: the events of `server` while it is connected (`Mcp.follow`'s `open`). Fails
    /// with [`FollowError::Unavailable`] when following can't go on, and with `Ok(Err)` to retry later.
    async fn follow_events(&self, server: &str) -> Result<Result<crate::events::Events, String>, FollowError> {
        let unavailable = |message: &str| FollowError::Unavailable { server: server.to_string(), message: message.into() };
        let Some(entry) = self.entry(server).filter(|entry| !entry.disabled()) else {
            return Err(unavailable("The MCP server was removed or disabled."));
        };
        self.ensure_ready(server, &entry).await;
        if entry.connection().is_none() {
            return Ok(Err(format!("MCP server {server} is not connected")));
        }
        match entry.conn().events() {
            Some(events) => Ok(Ok(events)),
            None => Err(unavailable("The MCP server offers no events.")),
        }
    }

    /// Experimental: follows an event type of a server from `position`, or from now (`Mcp.follow`). It reopens a
    /// broken stream and waits for a disconnected server, skips events in `seen`, and yields each event with the
    /// position after it, a new position when the cursor moves without one, and `Pending` while it waits to reopen.
    /// It stops with an error when the server rejects or terminates the subscription, or is removed, disabled or
    /// offers no events, and without one once this service closes.
    pub fn follow(
        &self,
        server: &str,
        name: &str,
        arguments: Option<Value>,
        position: Option<EventPosition>,
    ) -> Result<Following, SubscribeError> {
        if self.entry(server).is_none() {
            return Err(SubscribeError::NotFound(server.to_string()));
        }
        let (tx, updates) = tokio::sync::mpsc::unbounded_channel();
        let this = self.clone();
        let (server, name) = (server.to_string(), name.to_string());
        let task = tokio::spawn(async move {
            use crate::events::{EventMessage, EventStreamError, StreamInput, reopen_delay};
            let mut position = position.unwrap_or_default();
            let mut gap = false;
            let mut attempt = 0;
            loop {
                if this.closing() {
                    return;
                }
                let failure: FollowError = 'open: {
                    let events = match this.follow_events(&server).await {
                        Err(ended) => break 'open ended,
                        Ok(Err(message)) => break 'open FollowError::Ended(EventStreamError::Broken(message)),
                        Ok(Ok(events)) => events,
                    };
                    let mut stream = events.stream(StreamInput {
                        name: name.clone(),
                        arguments: arguments.clone(),
                        cursor: Some(position.cursor.clone()),
                        max_age_ms: None,
                    });
                    loop {
                        let message = match stream.next().await {
                            Ok(Some(message)) => message,
                            Ok(None) => {
                                break 'open FollowError::Ended(EventStreamError::Broken(format!(
                                    "MCP server {server} closed the event stream"
                                )));
                            }
                            Err(error) => break 'open FollowError::Ended(error),
                        };
                        if let EventMessage::Error { error } = &message {
                            tracing::warn!(server = %server, name = %name, code = ?error.get("code"), "mcp event stream error");
                            continue;
                        }
                        if message.cursor().is_some_and(|cursor| cursor.encode_utf16().count() > MAX_CURSOR) {
                            break 'open FollowError::Unavailable {
                                server: server.clone(),
                                message: "The MCP server sent an oversized event cursor.".into(),
                            };
                        }
                        let update = match message {
                            EventMessage::Heartbeat { cursor } => {
                                let moved = cursor != position.cursor;
                                position.cursor = cursor;
                                moved.then(|| EventUpdate::Position(position.clone()))
                            }
                            EventMessage::Active { cursor, truncated } => {
                                // Only a confirmed open resets the reopen delay, not a failed attempt.
                                attempt = 0;
                                gap |= cursor.is_some() && truncated;
                                position.cursor = cursor;
                                Some(EventUpdate::Position(position.clone()))
                            }
                            EventMessage::Event { event_id, name, timestamp, data, cursor } => {
                                // A server replaying from an older cursor can send an event again; the last ones are
                                // remembered.
                                if position.seen.contains(&event_id) {
                                    let moved = cursor != position.cursor;
                                    position.cursor = cursor;
                                    moved.then(|| EventUpdate::Position(position.clone()))
                                } else {
                                    position.cursor = cursor.clone();
                                    position.seen.push(event_id.clone());
                                    if position.seen.len() > SEEN_EVENTS {
                                        position.seen.drain(..position.seen.len() - SEEN_EVENTS);
                                    }
                                    let truncated = std::mem::take(&mut gap);
                                    Some(EventUpdate::Event {
                                        event: FollowedEvent { event_id, name, timestamp, data, cursor },
                                        position: position.clone(),
                                        truncated,
                                    })
                                }
                            }
                            EventMessage::Error { .. } => None,
                        };
                        if let Some(update) = update
                            && tx.send(Ok(update)).is_err()
                        {
                            return;
                        }
                    }
                };
                let ended = match &failure {
                    FollowError::Unavailable { .. } => true,
                    FollowError::Ended(error) => error.ended(),
                };
                if ended {
                    let _ = tx.send(Err(failure));
                    return;
                }
                if this.closing() || tx.send(Ok(EventUpdate::Pending)).is_err() {
                    return;
                }
                // Wake waiting subscriptions as soon as the server connects instead of sleeping out the backoff timer.
                let mut statuses = this.subscribe();
                let connects = async {
                    loop {
                        match statuses.recv().await {
                            Ok(McpEvent::StatusChanged { server: changed })
                                if changed == server && this.entry(&server).is_some_and(|e| e.connection().is_some()) =>
                            {
                                return;
                            }
                            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                            _ => {}
                        }
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep(reopen_delay(attempt)) => {}
                    _ = connects => {}
                    _ = tx.closed() => return,
                }
                attempt += 1;
            }
        });
        Ok(Following { updates, task })
    }

    /// Experimental: follows an event type of a server, publishing each event as `experimental.mcp.event` and
    /// resuming from the last cursor after a reconnect or a broken stream. Its status changes publish
    /// `experimental.mcp.subscription.changed`. Subscribing again to the same server, name and arguments returns the
    /// existing subscription. An ended one stays until unsubscribed. `cursor`: where to start; `Some(None)` starts from
    /// now, and `None` resumes an ended subscription or starts from now.
    pub async fn subscribe_events(
        &self,
        server: &str,
        name: &str,
        arguments: Option<Value>,
        cursor: Option<Option<String>>,
    ) -> Result<Subscription, SubscribeError> {
        if self.entry(server).is_none() {
            return Err(SubscribeError::NotFound(server.to_string()));
        }
        let key = json!([server, name, arguments.clone().unwrap_or_else(|| json!({}))]);
        let digest = <sha2::Sha256 as sha2::Digest>::digest(canonical_json(&key).as_bytes());
        let id = format!("mcpsub_{}", &hex::encode(digest)[..24]);
        let (view, sub) = {
            let mut followed = self.inner.followed.lock();
            let existing = followed.get(&id).map(|sub| sub.lock().clone());
            if let Some((existing, _)) = &existing
                && !matches!(existing.status, SubscriptionStatus::Ended { .. })
            {
                return Ok(existing.clone());
            }
            // Only a resumed subscription keeps the event IDs it delivered; one given a cursor starts over from it.
            let position = match cursor {
                None => existing.map(|(_, position)| position).unwrap_or_default(),
                Some(cursor) => EventPosition { cursor, seen: Vec::new() },
            };
            let view = Subscription {
                id: id.clone(),
                server: server.to_string(),
                name: name.to_string(),
                arguments,
                status: SubscriptionStatus::Pending,
                cursor: position.cursor.clone(),
            };
            let sub: Followed = Arc::new(Mutex::new((view.clone(), position)));
            followed.insert(id.clone(), sub.clone());
            (view, sub)
        };
        self.publish(McpEvent::ExperimentalSubscriptionChanged { id: id.clone() });
        let task = tokio::spawn(self.clone().publish_events(sub));
        if let Some(previous) = self.inner.streams.lock().insert(id, task) {
            previous.abort();
        }
        Ok(view)
    }

    /// Experimental: stops following a subscription.
    pub fn unsubscribe_events(&self, id: &str) {
        if self.inner.followed.lock().shift_remove(id).is_none() {
            return;
        }
        if let Some(stream) = self.inner.streams.lock().remove(id) {
            stream.abort();
        }
        self.publish(McpEvent::ExperimentalSubscriptionChanged { id: id.to_string() });
    }

    /// Experimental: every subscription, with its status.
    pub fn event_subscriptions(&self) -> Vec<Subscription> {
        self.inner.followed.lock().values().map(|sub| sub.lock().0.clone()).collect()
    }

    fn set_status(&self, sub: &Followed, status: SubscriptionStatus) {
        let id = {
            let mut sub = sub.lock();
            if sub.0.status.kind() == status.kind() {
                return;
            }
            sub.0.status = status;
            sub.0.id.clone()
        };
        self.publish(McpEvent::ExperimentalSubscriptionChanged { id });
    }

    /// Follows a subscription onto the bus until it ends (`publish`).
    async fn publish_events(self, sub: Followed) {
        let (server, name, arguments, position) = {
            let sub = sub.lock();
            (sub.0.server.clone(), sub.0.name.clone(), sub.0.arguments.clone(), sub.1.clone())
        };
        let mut following = match self.follow(&server, &name, arguments, Some(position)) {
            Ok(following) => following,
            Err(_) => {
                return self.set_status(&sub, SubscriptionStatus::Ended { reason: "unavailable".into(), error: None });
            }
        };
        loop {
            let update = match following.next().await {
                None => return,
                Some(Ok(update)) => update,
                Some(Err(error)) => {
                    use crate::events::EventStreamError;
                    let status = match error {
                        FollowError::Ended(EventStreamError::Rejected { code, message, .. }) => SubscriptionStatus::Ended {
                            reason: "rejected".into(),
                            error: Some(json!({ "code": code, "message": message })),
                        },
                        FollowError::Ended(EventStreamError::Terminated { code, message, .. }) => SubscriptionStatus::Ended {
                            reason: "terminated".into(),
                            error: Some(json!({ "code": code, "message": message })),
                        },
                        _ => SubscriptionStatus::Ended { reason: "unavailable".into(), error: None },
                    };
                    return self.set_status(&sub, status);
                }
            };
            let position = match update {
                EventUpdate::Pending => {
                    self.set_status(&sub, SubscriptionStatus::Pending);
                    continue;
                }
                EventUpdate::Position(position) => position,
                EventUpdate::Event { event, position, truncated } => {
                    let mut payload = {
                        let sub = sub.lock();
                        json!({
                            "id": sub.0.id, "server": sub.0.server, "name": sub.0.name, "eventId": event.event_id,
                            "timestamp": event.timestamp, "data": event.data, "cursor": event.cursor,
                        })
                    };
                    if truncated {
                        payload["truncated"] = json!(true);
                    }
                    // The position moves past an event only once it is published.
                    self.publish(McpEvent::ExperimentalEvent { data: payload });
                    position
                }
            };
            {
                let mut sub = sub.lock();
                sub.0.cursor = position.cursor.clone();
                sub.1 = position;
            }
            self.set_status(&sub, SubscriptionStatus::Active);
        }
    }

    // ---- OAuth -------------------------------------------------------------------------------

    /// Starts the interactive OAuth flow for a remote server (`authorize`).
    pub async fn auth_start(&self, server: &str) -> Result<AuthorizeHandle, ManagerError> {
        let entry = self.require(server)?;
        let (ServerConfig::Remote(remote), Some(integration_id)) = (&entry.config, entry.integration()) else {
            return Err(ManagerError::Other(format!("MCP server \"{server}\" is not an OAuth-capable remote server")));
        };
        oauth::authorize(AuthorizeOptions {
            name: server.to_string(),
            config: remote.clone(),
            integration_id: integration_id.clone(),
            method_id: integration_id.clone(),
            credentials: self.inner.options.credentials.clone(),
        })
        .await
        .map_err(|e| ManagerError::Other(e.to_string()))
    }

    /// Stores a credential produced by [`AuthorizeHandle::wait`]: the new row keeps the previous
    /// label (default: the server name); older rows are removed after it is stored. Then
    /// reconnects the server. Returns the new credential id.
    pub async fn auth_finish(&self, server: &str, credential: Value) -> Result<String, ManagerError> {
        let entry = self.require(server)?;
        let Some(integration_id) = entry.integration() else {
            return Err(ManagerError::Other(format!("MCP server \"{server}\" is not an OAuth-capable remote server")));
        };
        let Some(store) = self.inner.options.credentials.clone() else {
            return Err(ManagerError::Other("No credential store configured".into()));
        };
        let previous = store.list(&integration_id).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        let label = previous.last().map(|p| p.label.clone()).unwrap_or_else(|| server.to_string());
        let id = store.create(&integration_id, &label, credential).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        for old in previous {
            store.remove(&old.id).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        }
        self.credential_switched(&integration_id).await;
        Ok(id)
    }

    /// Removes every stored credential of the server's integration; returns how many were removed.
    pub async fn logout(&self, server: &str) -> Result<usize, ManagerError> {
        let entry = self.require(server)?;
        let (Some(integration_id), Some(store)) = (entry.integration(), self.inner.options.credentials.clone())
        else {
            return Ok(0);
        };
        let rows = store.list(&integration_id).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        for row in &rows {
            store.remove(&row.id).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        }
        if !rows.is_empty() {
            self.credential_switched(&integration_id).await;
        }
        Ok(rows.len())
    }

    /// `Credential.Event.Switched` for an integration this registry owns: restart the server
    /// (unless disabled) so a login takes effect without a restart.
    pub async fn credential_switched(&self, integration_id: &str) {
        // Every server that uses one identity follows its sign-in.
        let names: Vec<String> = self
            .inner
            .entries
            .lock()
            .iter()
            .filter(|(_, e)| e.credentials_of().as_deref() == Some(integration_id))
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            let _guard = self.inner.locks.lock(&name).await;
            // add() or remove() may have replaced or deleted the entry while we waited for the lock.
            let Some(entry) = self.entry(&name) else { continue };
            if entry.credentials_of().as_deref() != Some(integration_id) || entry.disabled() {
                continue;
            }
            self.switch_credential(&name, &entry).await;
        }
    }

    /// Whether a server of this registry keeps its credentials under `integration_id` (its own integration, or the
    /// identity it uses), so a `credential.switched` for it concerns the registry.
    pub fn uses_credentials_of(&self, integration_id: &str) -> bool {
        self.inner.entries.lock().values().any(|e| e.credentials_of().as_deref() == Some(integration_id))
    }

    /// The identity a server uses, for a server that names one (2.5.1).
    pub fn identity(&self, server: &str) -> Option<String> {
        self.entry(server).and_then(|e| e.identity.clone())
    }

    /// Stops every server (Location disposal), publishing nothing. Servers stop in parallel, so one slow server's stop grace does not delay
    /// the rest past a service restart's kill deadline and leave them orphaned.
    pub async fn shutdown(&self) {
        self.inner.closing.store(true, std::sync::atomic::Ordering::SeqCst);
        let attached: Vec<Arc<AttachedEntry>> = self.inner.attached.lock().drain(..).flat_map(|(_, stack)| stack).collect();
        futures::future::join_all(attached.iter().map(|entry| entry.connection.close())).await;
        for (_, stream) in self.inner.streams.lock().drain() {
            stream.abort();
        }
        for task in self.inner.scoped.lock().drain(..) {
            task.abort();
        }
        let entries: Vec<(String, Arc<Entry>)> =
            self.inner.entries.lock().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        futures::future::join_all(entries.into_iter().map(|(name, entry)| async move {
            let _guard = self.inner.locks.lock(&name).await;
            entry.conn().stop().await;
        }))
        .await;
    }

    /// Attaches a client-hosted MCP server (`MCP.attach`): connects over `transport`, which the client already opened,
    /// with the legacy handshake, then lists its tools. Its tools are named after `name` like any server's. Attaching a
    /// name again stacks the new connection on top: it serves the name until it closes, then the most recent remaining
    /// connection takes over. A failed connect or tool list closes the transport.
    ///
    /// The handshake runs outside the lock, so a stalled client never blocks detach or fallback for its name; the lock
    /// only guards adding the finished connection to the stack.
    pub async fn attach(
        &self,
        name: &str,
        transport: Arc<dyn crate::transport::Transport>,
        events: tokio::sync::mpsc::UnboundedReceiver<crate::transport::TransportEvent>,
    ) -> Result<Attachment, ConnectError> {
        if self.closing() {
            transport.close().await;
            return Err(ConnectError::connect(name, "Connection closed"));
        }
        let options = &self.inner.options;
        let connection = Arc::new(
            Connection::attach(name, transport, events, &options.directory, options.elicitation.clone(), &options.client_info)
                .await?,
        );
        // Set before the first tool list, so a connection closing meanwhile is never added to the stack; once added,
        // its close detaches it.
        let state = Arc::new(AttachState::default());
        {
            let (state, weak, name) = (state.clone(), Arc::downgrade(&self.inner), name.to_string());
            connection.on_close(move |_| {
                state.closed.store(true, Ordering::SeqCst);
                let Some(id) = *state.id.lock() else { return };
                let (name, inner) = (name.clone(), weak.clone());
                Callbacks(weak.clone()).run(Box::pin(async move {
                    if let Some(inner) = inner.upgrade() {
                        McpManager { inner }.detach_locked(&name, id).await;
                    }
                }));
            });
        }
        let listed = match connection.tools().await {
            Ok(listed) => listed,
            Err(error) => {
                connection.close().await;
                return Err(ConnectError::connect(name, error.to_string()));
            }
        };
        let _guard = self.inner.attached_locks.lock(name).await;
        if state.closed.load(Ordering::SeqCst) || self.closing() {
            connection.close().await;
            return Err(ConnectError::connect(name, "Connection closed"));
        }
        let id = self.inner.next_attached.fetch_add(1, Ordering::SeqCst);
        let entry = Arc::new(AttachedEntry { id, connection: connection.clone(), tools: Mutex::new(attached_tools(name, listed)) });
        self.inner.attached.lock().entry(name.to_string()).or_default().push(entry.clone());
        *state.id.lock() = Some(id);
        {
            let (weak, name, entry) = (Arc::downgrade(&self.inner), name.to_string(), Arc::downgrade(&entry));
            connection.on_tools_changed(move || {
                let (weak_inner, name, entry) = (weak.clone(), name.clone(), entry.clone());
                Callbacks(weak.clone()).run(Box::pin(async move {
                    let (Some(inner), Some(entry)) = (weak_inner.upgrade(), entry.upgrade()) else { return };
                    McpManager { inner }.refresh_attached(&name, &entry).await;
                }));
            });
        }
        let count = entry.tools.lock().len();
        tracing::info!(server = %name, tools = count, "mcp client attached");
        self.publish(McpEvent::ToolsChanged { server: name.to_string() });
        Ok(Attachment { manager: Arc::downgrade(&self.inner), name: name.to_string(), id, done: false })
    }

    /// Lists the tools of the top connection again after it reported a change. Bounded like fallback, so a connection
    /// that stalls after announcing a change cannot hold the lock; a failed list publishes nothing.
    async fn refresh_attached(&self, name: &str, entry: &Arc<AttachedEntry>) {
        let _guard = self.inner.attached_locks.lock(name).await;
        let top = self.inner.attached.lock().get(name).and_then(|stack| stack.last().cloned());
        if !top.is_some_and(|top| Arc::ptr_eq(&top, entry)) {
            return;
        }
        let Ok(Ok(listed)) = tokio::time::timeout(FALLBACK_LIST_TIMEOUT, entry.connection.tools()).await else { return };
        *entry.tools.lock() = attached_tools(name, listed);
        self.publish(McpEvent::ToolsChanged { server: name.to_string() });
    }

    async fn detach_locked(&self, name: &str, id: u64) {
        let _guard = self.inner.attached_locks.lock(name).await;
        self.detach(name, id).await;
    }

    async fn detach(&self, name: &str, id: u64) {
        let (entry, top, next) = {
            let mut attached = self.inner.attached.lock();
            let Some(stack) = attached.get_mut(name) else { return };
            let Some(position) = stack.iter().position(|e| e.id == id) else { return };
            let top = position + 1 == stack.len();
            // Unlocked reads must never pick a closing connection, so update the stack before closing it.
            let entry = stack.remove(position);
            let next = stack.last().cloned();
            if next.is_none() {
                attached.shift_remove(name);
            }
            (entry, top, next)
        };
        entry.connection.close().await;
        let Some(next) = next else {
            self.publish(McpEvent::ToolsChanged { server: name.to_string() });
            return;
        };
        // Closing an idle connection changes nothing visible.
        if !top {
            return;
        }
        // Idle connections ignore tool list changes, so the one taking over lists its tools again. A short timeout keeps
        // a half-open connection from holding the lock; it then keeps its stored tools.
        let previous = next.tools.lock().clone();
        if let Ok(Ok(listed)) = tokio::time::timeout(FALLBACK_LIST_TIMEOUT, next.connection.tools()).await {
            *next.tools.lock() = attached_tools(name, listed);
        }
        // Readers may have seen the stored tools in the meantime, so compare against both.
        let current = next.tools.lock().clone();
        if *entry.tools.lock() != current || previous != current {
            self.publish(McpEvent::ToolsChanged { server: name.to_string() });
        }
    }

    /// The `{server}` payload helper for bus bridges.
    pub fn event_payload(event: &McpEvent) -> Value {
        json!({"server": event.server()})
    }
}

#[derive(Default)]
struct AttachState {
    closed: AtomicBool,
    id: Mutex<Option<u64>>,
}

/// `toAttachedTools`: an attached client's tools, tagged with its name and without a Code Mode setting of their own.
/// A failed tool call's message. A lost reply is final: the call had been sent and may have run, so it is not sent
/// again.
fn tool_call_error(server: &str, tool: &str, owner: &str, error: &McpError) -> ManagerError {
    let message = match error {
        McpError::ReplyLost { .. } => format!(
            "MCP tool \"{tool}\" on {owner} \"{server}\" lost its reply before it finished. It may already have run, and OpenCode did not repeat it. Check before calling it again."
        ),
        error => format!("MCP tool \"{tool}\" on {owner} \"{server}\" failed: {error}"),
    };
    ManagerError::ToolCall { server: server.to_string(), tool: tool.to_string(), message }
}

fn attached_tools(name: &str, listed: Vec<serde_json::Map<String, Value>>) -> Vec<Tool> {
    listed.into_iter().filter_map(|raw| Tool::from_raw(name, None, raw)).collect()
}

/// `mergeCatalogs`: resources by server, name, uri; templates by server, name, uriTemplate.
pub fn merge_catalogs(catalogs: Vec<ResourceCatalog>) -> ResourceCatalog {
    let mut resources: Vec<Resource> = catalogs.iter().flat_map(|c| c.resources.clone()).collect();
    let mut templates: Vec<ResourceTemplate> = catalogs.iter().flat_map(|c| c.templates.clone()).collect();
    resources.sort_by(|a, b| {
        locale_cmp(&a.server, &b.server).then_with(|| locale_cmp(&a.name, &b.name)).then_with(|| locale_cmp(&a.uri, &b.uri))
    });
    templates.sort_by(|a, b| {
        locale_cmp(&a.server, &b.server)
            .then_with(|| locale_cmp(&a.name, &b.name))
            .then_with(|| locale_cmp(&a.uri_template, &b.uri_template))
    });
    ResourceCatalog { resources, templates }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `reconcile` (core/src/mcp/index.ts): the first reconcile announces disabled servers, then forks each
    /// startup, whose `pending` announcement lands before the State notification returns.
    #[tokio::test]
    async fn startup_statuses_are_published_before_set_servers_returns() {
        let manager = McpManager::new(ManagerOptions {
            directory: std::env::temp_dir(),
            client_info: ClientInfo { name: "opencode".into(), version: "test".into() },
            credentials: None,
            elicitation: None,
            pool: None,
            ..Default::default()
        });
        let seen: Arc<Mutex<Vec<McpEvent>>> = Arc::default();
        let sink_seen = seen.clone();
        manager.on_event(Arc::new(move |event: &McpEvent| sink_seen.lock().push(event.clone())));
        let servers: IndexMap<String, ServerConfig> = serde_json::from_value(serde_json::json!({
            "a": {"type": "local", "command": ["/nonexistent/ocd-mcp-test"]},
            "off": {"type": "local", "command": ["/nonexistent/ocd-mcp-test"], "disabled": true},
            "b": {"type": "local", "command": ["/nonexistent/ocd-mcp-test"]},
        }))
        .unwrap();
        manager.set_servers(servers).await;
        let seen = seen.lock().clone();
        let status = |server: &str| McpEvent::StatusChanged { server: server.into() };
        assert_eq!(seen[..3], [status("off"), status("a"), status("b")], "{seen:?}");
        let statuses: Vec<(String, Status)> = manager.servers().into_iter().map(|s| (s.name, s.status)).collect();
        assert!(statuses.contains(&("off".into(), Status::Disabled)), "{statuses:?}");
    }

    #[test]
    fn locale_ordering() {
        let mut names = vec!["b", "A", "a", "C"];
        names.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(names, vec!["a", "A", "b", "C"]);
    }
}

/// `client.getServerVersion()?.title?.trim() || undefined`: the display title a server reports in `serverInfo`.
pub fn server_title(server_info: Option<Value>) -> Option<String> {
    let title = server_info?.get("title")?.as_str()?.trim().to_string();
    (!title.is_empty()).then_some(title)
}

#[cfg(test)]
mod title_tests {
    use super::server_title;
    use serde_json::json;

    #[test]
    fn titles_are_trimmed_and_empty_ones_dropped() {
        assert_eq!(server_title(Some(json!({"name": "s", "version": "1", "title": "  Docs Server "}))), Some("Docs Server".into()));
        assert_eq!(server_title(Some(json!({"name": "s", "title": "   "}))), None);
        assert_eq!(server_title(Some(json!({"name": "s"}))), None);
        assert_eq!(server_title(None), None);
    }
}
