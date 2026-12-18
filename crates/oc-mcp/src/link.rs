//! One server connection, reconnected in place, with the catalogs it listed (`packages/core/src/mcp/connection.ts`,
//! `McpConnection`). A [`Link`] owns the [`Connection`] of one start; its owner (a Location's server entry, or the
//! pool's shared slot) hears about it through [`LinkEvents`], inline and in order.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use url::Url;

use crate::config::ServerConfig;
use crate::connection::{ConnectError, ConnectOptions, Connection, Refusal};
use crate::error::McpError;
use crate::oauth::ConnectAuth;
use crate::protocol::ElicitationHandler;
use crate::types::{ClientInfo, Status};

/// A catalog the server can change: its tools, resources, prompts or skills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tools,
    Resources,
    Prompts,
    Skills,
}

/// The catalogs in the order a teardown announces them (`KINDS`).
pub const KINDS: [Kind; 4] = [Kind::Tools, Kind::Resources, Kind::Prompts, Kind::Skills];

/// A raw listed item (tool, prompt or skill), as the connection checked it.
pub type Listed = Arc<Vec<Map<String, Value>>>;

/// What a connection listed last, taken before it is torn down (`Snapshot`).
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub tools: Option<Listed>,
    pub instructions: Option<String>,
    pub skills: Option<Listed>,
}

/// No skills: what a connection that doesn't offer MCP Skills lists, and what a server without saved or listed skills
/// keeps.
pub(crate) fn no_skills() -> Listed {
    static EMPTY: Lazy<Listed> = Lazy::new(|| Arc::new(Vec::new()));
    EMPTY.clone()
}

/// What a connection reports to its owner. Each runs inline, in order, so the owner can keep its own state and
/// publish in step with the connection.
#[async_trait]
pub trait LinkEvents: Send + Sync {
    /// An attempt is about to connect.
    async fn connecting(&self);
    /// The attempt connected and listed its tools.
    async fn connected(&self);
    /// `failure` is `failed` or `needs_auth`; `refusal` says why connecting the same way again would fail the same
    /// way.
    async fn failed(&self, failure: Status, refusal: Option<Refusal>);
    /// The attempt ended, however it ended.
    async fn settled(&self);
    /// The live connection ended on its own: it closed (`failed`), or the server refused its credential
    /// (`needs_auth`). Runs under the lock; the owner decides how to stop. A shared connection passes what it listed,
    /// since it empties its catalogs before its holders hear of it.
    async fn closed(&self, failure: Status, snapshot: Option<Snapshot>);
    /// A request found the session expired, before the connection stops and reconnects.
    async fn expired(&self) {}
    /// A catalog changed: the server said so, or the connection was torn down and every catalog emptied.
    async fn changed(&self, kind: Kind);
    /// Shared connections only: the server negotiated an older protocol than 2026-07-28, so the attempt closed right
    /// after the handshake, without listing tools. Reported instead of `connected` or `failed`.
    async fn legacy(&self, _version: Option<String>) {}
}

/// Runs work in the background: callbacks from the live connection, or recovery a background request triggered. A
/// runner may drop work, as a Location's does once it is closing.
pub trait Runner: Send + Sync {
    fn run(&self, work: BoxFuture<'static, ()>);
}

/// Spawns every piece of work on the current runtime.
pub struct Spawn;

impl Runner for Spawn {
    fn run(&self, work: BoxFuture<'static, ()>) {
        tokio::spawn(work);
    }
}

/// Builds the OAuth provider an attempt connects with. Read on every attempt, so a credential change applies to the
/// next one. `Err` fails the attempt with its text.
pub type AuthProvider = Arc<dyn Fn() -> BoxFuture<'static, Result<Option<Arc<ConnectAuth>>, String>> + Send + Sync>;

/// No OAuth provider.
pub fn no_auth() -> AuthProvider {
    Arc::new(|| Box::pin(async { Ok(None) }))
}

/// The per-server lifecycle lock (`lock`): callbacks and recovery take it; `start` and `stop` expect the caller to
/// hold it.
pub type Lock = Arc<tokio::sync::Mutex<()>>;

/// `McpConnection.Input`.
#[derive(Clone)]
pub struct LinkInput {
    pub name: String,
    pub config: ServerConfig,
    pub directory: PathBuf,
    /// Serves several Locations: it answers no `roots/list`, since no one directory owns it, and skips the
    /// per-endpoint handshake turn, since it is already the only connection for its key.
    pub shared: bool,
    /// Lists the server's MCP Skills when it offers them (`mcp_skills`).
    pub skills: bool,
    /// Declares MCP Apps (`mcp_apps`).
    pub apps: bool,
    pub client_info: ClientInfo,
    pub auth_provider: AuthProvider,
    pub elicitation: Option<Arc<dyn ElicitationHandler>>,
    pub lock: Lock,
    /// Runs callbacks from the live connection.
    pub callbacks: Arc<dyn Runner>,
    /// Runs recovery that a background request triggered.
    pub fork: Arc<dyn Runner>,
    pub events: Arc<dyn LinkEvents>,
}

#[derive(Default)]
struct KeyedLocks {
    locks: Mutex<std::collections::HashMap<String, Lock>>,
}

impl KeyedLocks {
    fn get(&self, key: &str) -> Lock {
        self.locks.lock().entry(key.to_string()).or_default().clone()
    }
}

/// Unshared connections to one remote endpoint, from any number of Locations, take turns at their handshake so the
/// endpoint does not receive a startup burst (`endpointLoads`).
static ENDPOINT_LOADS: Lazy<KeyedLocks> = Lazy::new(KeyedLocks::default);

#[derive(Default)]
struct State {
    /// The attempt's scope: set from the start of an attempt until it fails or the connection stops.
    open: bool,
    client: Option<Arc<Connection>>,
    tools: Option<Listed>,
    prompts: Option<Listed>,
    /// The skill entries as listed, when the server offers MCP Skills; `None` until listed.
    skills: Option<Listed>,
}

/// `McpConnection.make`: one server connection.
pub struct Link {
    input: LinkInput,
    state: Mutex<State>,
    this: Weak<Link>,
}

impl Link {
    pub fn new(input: LinkInput) -> Arc<Link> {
        Arc::new_cyclic(|this| Link { input, state: Mutex::new(State::default()), this: this.clone() })
    }

    pub fn input(&self) -> &LinkInput {
        &self.input
    }

    pub fn client(&self) -> Option<Arc<Connection>> {
        self.state.lock().client.clone()
    }

    /// The server's tool list as listed. Each refresh replaces it.
    pub fn tools(&self) -> Option<Listed> {
        self.state.lock().tools.clone()
    }

    pub fn prompts(&self) -> Option<Listed> {
        self.state.lock().prompts.clone()
    }

    /// The skills the server listed through MCP Skills: `None` while it is not connected or has yet to list them, and
    /// none for a server that doesn't offer them.
    pub fn skills(&self) -> Option<Listed> {
        self.state.lock().skills.clone()
    }

    /// What the live connection listed, before a teardown empties it.
    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock();
        Snapshot {
            tools: state.tools.clone(),
            instructions: state.client.as_ref().and_then(|c| c.instructions()),
            skills: state.skills.clone(),
        }
    }

    fn is_live(&self, client: &Arc<Connection>) -> bool {
        self.state.lock().client.as_ref().is_some_and(|c| Arc::ptr_eq(c, client))
    }

    /// Runs a connection callback under the lock, dropping it if the connection is no longer the live client, so
    /// late callbacks cannot commit obsolete state.
    fn when_live<F>(&self, client: &Arc<Connection>, work: F)
    where
        F: FnOnce(Arc<Link>, Arc<Connection>) -> BoxFuture<'static, ()> + Send + 'static,
    {
        let Some(this) = self.this.upgrade() else { return };
        let client = client.clone();
        let lock = self.input.lock.clone();
        self.input.callbacks.run(Box::pin(async move {
            let _guard = lock.lock().await;
            if this.is_live(&client) {
                work(this.clone(), client).await;
            }
        }));
    }

    /// Replaces a catalog listed by `client`, unless another connection has replaced it since (`update`).
    fn update(&self, client: &Arc<Connection>, apply: impl FnOnce(&mut State)) {
        let mut state = self.state.lock();
        if state.client.as_ref().is_some_and(|c| Arc::ptr_eq(c, client)) {
            apply(&mut state);
        }
    }

    async fn refresh_tools(&self, client: &Arc<Connection>) -> Result<(), McpError> {
        let tools = client.tools().await?;
        self.update(client, |state| state.tools = Some(Arc::new(tools)));
        Ok(())
    }

    /// A failed refresh keeps the previous prompts and publishes nothing.
    async fn refresh_prompts(&self, client: &Arc<Connection>) {
        let Ok(prompts) = client.prompts().await else { return };
        self.update(client, |state| state.prompts = Some(Arc::new(prompts)));
        self.input.events.changed(Kind::Prompts).await;
    }

    /// Relists the skills of a server that offers MCP Skills. A failed refresh keeps the last list, or none yet.
    async fn refresh_skills(&self, client: &Arc<Connection>) {
        if !client.offers_skills() {
            return;
        }
        match client.skills().await {
            Ok(skills) => {
                self.update(client, |state| state.skills = Some(Arc::new(skills)));
                self.input.events.changed(Kind::Skills).await;
            }
            Err(error) => tracing::warn!(server = %self.input.name, error = %error, "mcp skills list failed"),
        }
    }

    /// Re-establishes a connection whose HTTP session the server dropped, unless another path already replaced it
    /// while this one waited for the lock.
    async fn recover(&self, client: &Arc<Connection>) {
        let _guard = self.input.lock.lock().await;
        if !self.is_live(client) {
            return;
        }
        tracing::info!(server = %self.input.name, "mcp session expired, reconnecting");
        self.input.events.expired().await;
        self.stop().await;
        self.start().await;
    }

    /// A request the server refused for authorization ends the connection in `needs_auth`, as a refused connect does,
    /// so the status says so and later calls stop refreshing a token the server will not take.
    async fn refused(&self, client: &Arc<Connection>, message: String) {
        let _guard = self.input.lock.lock().await;
        if self.is_live(client) {
            self.input.events.closed(Status::NeedsAuth { error: message }, None).await;
        }
    }

    /// Runs `run` against `target`, ending the connection when the server refuses the request's credential.
    async fn attempt_on<T, F, Fut>(&self, target: Arc<Connection>, run: &F) -> Result<T, McpError>
    where
        F: Fn(Arc<Connection>) -> Fut,
        Fut: std::future::Future<Output = Result<T, McpError>>,
    {
        let result = run(target.clone()).await;
        if let Err(McpError::NeedsAuth { message, .. }) = &result {
            self.refused(&target, message.clone()).await;
        }
        result
    }

    /// Runs a request against `client` and, if that request observed a session expiry or was cut off by the reconnect
    /// after one, reconnects and runs it once more against the replacement. A request the server refused for
    /// authorization ends the connection; any other failure passes through.
    pub async fn recovering<T, F, Fut>(&self, client: Arc<Connection>, run: F) -> Result<T, McpError>
    where
        F: Fn(Arc<Connection>) -> Fut,
        Fut: std::future::Future<Output = Result<T, McpError>>,
    {
        match self.attempt_on(client.clone(), &run).await {
            Err(error @ (McpError::SessionExpired { .. } | McpError::RequestInterrupted { .. })) => {
                self.recover(&client).await;
                // A retry after reconnecting runs on the new client, so a refusal there must end that one.
                match self.client() {
                    Some(next) => self.attempt_on(next, &run).await,
                    None => Err(error),
                }
            }
            other => other,
        }
    }

    fn watch(&self, client: &Arc<Connection>) {
        let weak = self.this.clone();
        let target = Arc::downgrade(client);
        client.on_close(move |reason| {
            let (Some(this), Some(client)) = (weak.upgrade(), target.upgrade()) else { return };
            this.when_live(&client, move |this, _| {
                Box::pin(async move { this.input.events.closed(Status::Failed { error: reason }, None).await })
            });
        });
        // Background refreshes (list-changed) can observe the expiry too; they do not retry, so reconnect here for
        // them. Foreground calls reconnect through `recovering`.
        let weak = self.this.clone();
        let target = Arc::downgrade(client);
        client.on_session_expired(move || {
            let (Some(this), Some(client)) = (weak.upgrade(), target.upgrade()) else { return };
            let fork = this.input.fork.clone();
            fork.run(Box::pin(async move { this.recover(&client).await }));
        });
        let weak = self.this.clone();
        let target = Arc::downgrade(client);
        client.on_tools_changed(move || {
            let (Some(this), Some(client)) = (weak.upgrade(), target.upgrade()) else { return };
            this.when_live(&client, |this, client| {
                Box::pin(async move {
                    if this.refresh_tools(&client).await.is_ok() {
                        this.input.events.changed(Kind::Tools).await;
                    }
                })
            });
        });
        let weak = self.this.clone();
        let target = Arc::downgrade(client);
        client.on_prompts_changed(move || {
            let (Some(this), Some(client)) = (weak.upgrade(), target.upgrade()) else { return };
            this.when_live(&client, |this, client| Box::pin(async move { this.refresh_prompts(&client).await }));
        });
        let weak = self.this.clone();
        let target = Arc::downgrade(client);
        // MCP Skills announces a changed skill list as a resource list change.
        client.on_resources_changed(move || {
            let (Some(this), Some(client)) = (weak.upgrade(), target.upgrade()) else { return };
            this.when_live(&client, |this, client| {
                Box::pin(async move {
                    this.input.events.changed(Kind::Resources).await;
                    this.refresh_skills(&client).await;
                })
            });
        });
    }

    /// Connects and lists tools; a failure is reported through `failed`. The caller holds the lock.
    pub fn start(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let input = &self.input;
            input.events.connecting().await;
            self.attempt().await;
            input.events.settled().await;
        })
    }

    async fn attempt(&self) {
        let input = &self.input;
        // Checked before the OAuth provider is built, which parses the URL too.
        if let ServerConfig::Remote(remote) = &input.config
            && Url::parse(&remote.url).is_err()
        {
            return input.events.failed(Status::failed(format!("Invalid MCP server URL: {}", remote.url)), None).await;
        }
        self.state.lock().open = true;
        let result = async {
            let auth_provider = (input.auth_provider)().await.map_err(|message| ConnectError::connect(&input.name, message))?;
            // List tools as part of connect so a failure here marks the server failed rather than leaving it
            // connected with a silently empty tool list. A shared connection decides first: it can only be shared on
            // 2026-07-28, so an older server is never asked to list.
            let _endpoint = match &input.config {
                ServerConfig::Remote(remote) if !input.shared => Some(ENDPOINT_LOADS.get(&remote.url).lock_owned().await),
                _ => None,
            };
            let client = Connection::open(ConnectOptions {
                server: &input.name,
                config: &input.config,
                directory: &input.directory,
                auth_provider,
                elicitation: input.elicitation.clone(),
                client_info: &input.client_info,
                roots: !input.shared,
                // Every connection declares MCP Events (`McpConnection.make`).
                events: true,
                skills: input.skills,
                apps: input.apps,
            })
            .await?;
            if input.shared && !client.modern() {
                return Ok((client, None));
            }
            match client.tools().await {
                Ok(tools) => Ok((client, Some(tools))),
                Err(error) => {
                    client.close().await;
                    Err(match error {
                        McpError::NeedsAuth { message, .. } => ConnectError::NeedsAuth { server: input.name.clone(), message },
                        error => ConnectError::connect(&input.name, error.to_string()),
                    })
                }
            }
        }
        .await;
        match result {
            Ok((client, None)) => {
                client.close().await;
                self.state.lock().open = false;
                input.events.legacy(client.protocol_version()).await;
            }
            Ok((client, Some(tools))) => {
                let client = Arc::new(client);
                {
                    let mut state = self.state.lock();
                    state.client = Some(client.clone());
                    state.tools = Some(Arc::new(tools));
                    state.prompts = Some(Arc::new(Vec::new()));
                    // Not listed yet when the server offers MCP Skills.
                    state.skills = if client.offers_skills() { None } else { Some(no_skills()) };
                }
                self.watch(&client);
                input.events.connected().await;
                self.when_live(&client, |this, client| Box::pin(async move { this.refresh_prompts(&client).await }));
                self.when_live(&client, |this, client| Box::pin(async move { this.refresh_skills(&client).await }));
            }
            Err(error) => {
                self.state.lock().open = false;
                let (status, refusal) = match error {
                    ConnectError::NeedsAuth { message, .. } => (Status::NeedsAuth { error: message }, None),
                    ConnectError::Connect { message, refusal, .. } => (Status::Failed { error: message }, refusal),
                };
                input.events.failed(status, refusal).await;
            }
        }
    }

    /// Closes the connection and empties every catalog. The caller holds the lock.
    pub fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let client = {
                let mut state = self.state.lock();
                if !state.open {
                    return;
                }
                state.open = false;
                state.tools = None;
                state.prompts = None;
                state.skills = None;
                state.client.take()
            };
            if let Some(client) = client {
                client.close().await;
            }
            for kind in KINDS {
                self.input.events.changed(kind).await;
            }
        })
    }
}
