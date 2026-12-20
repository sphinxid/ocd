//! `ProviderRefresh.start` (`packages/core/src/plugin/provider/refresh.ts`) for the gateway plugins that discover a
//! provider's models through their own integration (LiteLLM, Kong): a location's copy of the list loads in the
//! background when the location's catalog is first built, every 10 minutes measured from when the previous load
//! finished, on every `credential.switched` of the integration (the cached list at once, then a forced load), when
//! the identity the provider names signs in or out, and when what the load authenticates with changes. A load made
//! for a connection that is no longer the active one is dropped; a changed value reloads the location's providers.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use oc_ai::credentials::Integrations;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};

use crate::bus::Bus;
use crate::identity::Identities;
use crate::shared_cache::{FOREVER, INTERVAL};

/// What one load found: the connection it was made for, the value, and whether to keep polling.
pub struct Loaded<V> {
    pub connection: Option<String>,
    pub value: Option<Arc<V>>,
    pub poll: bool,
}

/// One gateway plugin's load.
#[async_trait::async_trait]
pub trait Load: Send + Sync + 'static {
    /// What the plugin reads from config and the catalog's provider on every catalog build.
    type Inputs: Clone + Send + Sync + 'static;
    type Value: PartialEq + std::fmt::Debug + Send + Sync + 'static;
    /// The integration whose connection the load uses.
    fn integration_id(&self) -> &'static str;
    /// The identity the provider names, whose sign-in or sign-out refreshes the list.
    fn identity(inputs: &Self::Inputs) -> Option<String>;
    /// `load(current, {interval, force})`.
    async fn load(&self, location: &Location<Self>, current: Option<Arc<Self::Value>>, interval: Duration, force: bool) -> Loaded<Self::Value>
    where
        Self: Sized;
}

/// The plugin at one location.
pub struct Location<P: Load> {
    pub key: String,
    pub integrations: Arc<Integrations>,
    pub identities: Arc<Identities>,
    pub inputs: RwLock<P::Inputs>,
    /// What the load authenticates with, to refresh when it changes.
    watched: Mutex<String>,
    current: RwLock<Option<Arc<P::Value>>>,
    applying: tokio::sync::Mutex<()>,
    loading: Mutex<Option<tokio::task::JoinHandle<()>>>,
    polling: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl<P: Load> Drop for Location<P> {
    fn drop(&mut self) {
        for task in [self.loading.get_mut().take(), self.polling.get_mut().take()].into_iter().flatten() {
            task.abort();
        }
    }
}

impl<P: Load> Location<P> {
    /// The value the last applied load found.
    pub fn current(&self) -> Option<Arc<P::Value>> {
        self.current.read().clone()
    }
}

/// The plugin across locations.
pub struct Refresher<P: Load> {
    pub plugin: P,
    locations: Mutex<HashMap<String, Arc<Location<P>>>>,
    bus: Bus,
    interval: RwLock<Duration>,
    subscribed: std::sync::Once,
    me: Weak<Refresher<P>>,
}

impl<P: Load> Refresher<P> {
    pub fn new(plugin: P, bus: Bus) -> Arc<Self> {
        Arc::new_cyclic(|me| Refresher {
            plugin,
            locations: Mutex::new(HashMap::new()),
            bus,
            interval: RwLock::new(INTERVAL),
            subscribed: std::sync::Once::new(),
            me: me.clone(),
        })
    }

    /// Test-only: the refresh interval (10 minutes).
    pub fn set_interval(&self, interval: Duration) {
        *self.interval.write() = interval;
    }

    /// The location, while the plugin runs there.
    pub fn location(&self, key: &str) -> Option<Arc<Location<P>>> {
        self.locations.lock().get(key).cloned()
    }

    /// The location's value, starting the plugin there the first time (`None` until a load found one). `inputs` are
    /// read on every catalog build; a change of `watched` loads again.
    pub async fn discovery(&self, key: &str, integrations: &Arc<Integrations>, identities: &Arc<Identities>, inputs: P::Inputs, watched: String) -> Option<Arc<P::Value>> {
        let (location, created) = {
            let mut locations = self.locations.lock();
            match locations.get(key) {
                Some(location) => (location.clone(), false),
                None => {
                    let location = Arc::new(Location {
                        key: key.to_string(),
                        integrations: integrations.clone(),
                        identities: identities.clone(),
                        inputs: RwLock::new(inputs.clone()),
                        watched: Mutex::new(watched.clone()),
                        current: RwLock::new(None),
                        applying: tokio::sync::Mutex::new(()),
                        loading: Mutex::new(None),
                        polling: Mutex::new(None),
                    });
                    locations.insert(key.to_string(), location.clone());
                    (location, true)
                }
            }
        };
        let Some(me) = self.me.upgrade() else { return None };
        if created {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                me.subscribe(&runtime);
            }
            me.run(&location, true);
        } else {
            *location.inputs.write() = inputs;
            let changed = {
                let mut current = location.watched.lock();
                let changed = *current != watched;
                *current = watched;
                changed
            };
            if changed {
                me.run(&location, false);
            }
        }
        location.current.read().clone()
    }

    /// The plugin stops at a location: it closed, or the plugin was turned off.
    pub fn close(&self, key: &str) {
        self.locations.lock().remove(key);
    }

    /// `FiberHandle.run(loading, refresh)`: a refresh, replacing a waiting one unless `only_if_missing`.
    fn run(self: &Arc<Self>, location: &Arc<Location<P>>, only_if_missing: bool) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let mut loading = location.loading.lock();
        if only_if_missing && loading.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let (me, target) = (self.clone(), location.clone());
        let interval = *self.interval.read();
        if let Some(previous) = loading.replace(runtime.spawn(async move { me.refresh(&target, interval, false).await })) {
            previous.abort();
        }
    }

    async fn refresh(self: &Arc<Self>, location: &Arc<Location<P>>, interval: Duration, force: bool) {
        let current = location.current.read().clone();
        let loaded = self.plugin.load(location, current, interval, force).await;
        self.apply(location, loaded).await;
    }

    /// `ProviderRefresh.switched`: the cached list at once, however old, while a forced load runs alongside.
    fn switched(self: &Arc<Self>, location: &Arc<Location<P>>) {
        let (me, target) = (self.clone(), location.clone());
        let interval = *self.interval.read();
        let task = tokio::spawn(async move {
            let forced = {
                let (me, target) = (me.clone(), target.clone());
                tokio::spawn(async move {
                    let current = target.current.read().clone();
                    me.plugin.load(&target, current, interval, true).await
                })
            };
            me.refresh(&target, FOREVER, false).await;
            if let Ok(fresh) = forced.await {
                me.apply(&target, fresh).await;
            }
        });
        if let Some(previous) = location.loading.lock().replace(task) {
            previous.abort();
        }
    }

    /// Takes a load unless its connection is no longer the active one; keeps polling while the load asks to, and
    /// reloads the providers when the value changed.
    async fn apply(self: &Arc<Self>, location: &Arc<Location<P>>, loaded: Loaded<P::Value>) {
        let _permit = location.applying.lock().await;
        let active = location.integrations.active(self.plugin.integration_id()).await.ok().flatten().map(|c| c.key());
        if loaded.connection != active {
            return;
        }
        if loaded.poll {
            self.start_polling(location);
        } else if let Some(polling) = location.polling.lock().take() {
            polling.abort();
        }
        if *location.current.read() == loaded.value {
            return;
        }
        *location.current.write() = loaded.value;
        if !self.locations.lock().get(&location.key).is_some_and(|l| Arc::ptr_eq(l, location)) {
            return;
        }
        self.reload(&location.key);
    }

    /// `ctx.provider.reload()` at a location.
    pub fn reload(&self, key: &str) {
        let at = Some(oc_schema::types::LocationRef { directory: key.to_string(), workspace_id: None });
        self.bus.publish("provider.updated", json!({}), at.clone());
        self.bus.publish("model.updated", json!({}), at);
    }

    /// Every interval, a refresh unless one already runs, then waits for it.
    fn start_polling(&self, location: &Arc<Location<P>>) {
        let mut polling = location.polling.lock();
        if polling.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let me = self.me.clone();
        let weak = Arc::downgrade(location);
        let interval = *self.interval.read();
        *polling = Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let (Some(this), Some(location)) = (me.upgrade(), weak.upgrade()) else { return };
                this.run(&location, true);
                crate::account_models::settle(&location.loading).await;
            }
        }));
    }

    /// The integration's own switches load as `switched` does. An identity keeps its sign-in under its own
    /// integration, so signing in or out of it switches no credential of the plugin's: it refreshes instead.
    fn subscribe(&self, runtime: &tokio::runtime::Handle) {
        let me = self.me.clone();
        let bus = self.bus.clone();
        self.subscribed.call_once(|| {
            let mut events = bus.subscribe();
            runtime.spawn(async move {
                loop {
                    let event = match events.recv().await {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    };
                    if event.kind != "credential.switched" {
                        continue;
                    }
                    let Some(this) = me.upgrade() else { return };
                    let Some(integration) = event.data.get("integrationID").and_then(Value::as_str) else { continue };
                    let targets: Vec<Arc<Location<P>>> = this.locations.lock().values().cloned().collect();
                    for location in targets {
                        if integration == this.plugin.integration_id() {
                            this.switched(&location);
                        } else if P::identity(&location.inputs.read()).is_some_and(|named| crate::identity::integration_id(&named) == integration) {
                            this.run(&location, false);
                        }
                    }
                }
            });
        });
    }
}
