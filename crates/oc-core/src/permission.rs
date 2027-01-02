//! Permissions (`core/src/permission.ts`, `core/src/permission/saved.ts`).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use oc_schema::types::{Effect, PermissionRule, Ruleset};

use crate::wildcard;

pub use oc_config::policy::{ignores_case, PATH_ACTIONS};
pub use oc_tools::policy::{matches_action, EXPLICIT_ACTIONS};

pub fn evaluate(action: &str, resource: &str, rules: &[PermissionRule]) -> PermissionRule {
    let ignore_case = ignores_case(action, resource);
    rules
        .iter()
        .rev()
        .find(|r| matches_action(r, action) && wildcard::matches_case(resource, &r.resource, ignore_case))
        .cloned()
        .unwrap_or(PermissionRule { action: action.into(), resource: "*".into(), effect: Effect::Ask })
}

/// `PermissionPolicy.evaluate(fallback(fromRules(base), fromRules(saved)), …)`: saved approvals settle only an `ask`.
fn fallback(action: &str, resource: &str, base: &[PermissionRule], saved: &[PermissionRule]) -> PermissionRule {
    let matching = |rules: &[PermissionRule]| {
        let ignore_case = ignores_case(action, resource);
        rules
            .iter()
            .rev()
            .find(|r| matches_action(r, action) && wildcard::matches_case(resource, &r.resource, ignore_case))
            .cloned()
    };
    let primary = matching(base);
    if let Some(rule) = primary.as_ref().filter(|r| r.effect != Effect::Ask) {
        return rule.clone();
    }
    matching(saved)
        .or(primary)
        .unwrap_or(PermissionRule { action: action.into(), resource: "*".into(), effect: Effect::Ask })
}

pub fn merge(sets: &[&[PermissionRule]]) -> Ruleset {
    sets.iter().flat_map(|s| s.iter().cloned()).collect()
}

tokio::task_local! {
    /// `Permission.Unattended`: rules that settle a request which would otherwise ask, for work nobody is present to
    /// answer (an automation's code). A request they do not allow is denied; configured denies still win.
    static UNATTENDED: Ruleset;
}

/// Runs `future` with the `Unattended` rules in effect (`Effect.provideService(Permission.Unattended, rules)`).
pub async fn unattended<F: std::future::Future>(rules: Ruleset, future: F) -> F::Output {
    UNATTENDED.scope(rules, future).await
}

/// The `Unattended` rules of the current task, if any.
pub fn current_unattended() -> Option<Ruleset> {
    UNATTENDED.try_with(Clone::clone).ok()
}

/// Calls made by another call, such as the calls inside a Code Mode program, by ID: the parent each one's requests
/// show on (2.3.1, #64324). Call IDs are unique across the process.
static PARENTS: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

/// `Permission.nested`: marks `call` as made by `parent`. It has an ID of its own but no row, so until the guard is
/// dropped, requests naming it as their source show on `parent`'s row, or on the row `parent` shows on when it is
/// nested itself (2.4.3, #66919: a tool a nested call calls through `context.tool.call`).
pub fn nested(call: &str, parent: &str) -> Nested {
    let mut parents = PARENTS.lock();
    let row = parents.get(parent).cloned().unwrap_or_else(|| parent.to_string());
    parents.insert(call.to_string(), row);
    Nested(call.to_string())
}

/// The call whose row a nested call's requests show on, while it is marked; see [`nested`].
pub fn nested_parent(call: &str) -> Option<String> {
    PARENTS.lock().get(call).cloned()
}

/// Keeps a call marked as nested; see [`nested`].
pub struct Nested(String);

impl Drop for Nested {
    fn drop(&mut self) {
        PARENTS.lock().remove(&self.0);
    }
}

/// The row a request's source shows on: a nested call's parent's.
fn row(source: &Option<Source>) -> Option<Source> {
    let source = source.as_ref()?;
    let parent = PARENTS.lock().get(&source.id).cloned();
    Some(match parent {
        Some(id) => Source { id, ..source.clone() },
        None => source.clone(),
    })
}

pub fn missing_agent_permissions() -> Ruleset {
    vec![PermissionRule { action: "*".into(), resource: "*".into(), effect: Effect::Deny }]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    pub id: String,
}

/// `Permission.Request` (ephemeral).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reply {
    Once,
    Always,
    Reject,
}

/// `Permission.AlreadyExistsError` (2.4.5).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("Permission request already pending: {request_id}")]
pub struct AlreadyExists {
    pub request_id: String,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum PermissionError {
    #[error("{}", reason.clone().unwrap_or_else(|| format!("Permission denied: {permission}")))]
    Blocked { rules: Ruleset, permission: String, resources: Vec<String>, reason: Option<String> },
    #[error("{feedback}")]
    Corrected { feedback: String },
    #[error("The user declined this tool call")]
    Declined,
    /// `Permission.CancelledError` (2.6.4, #71748): the request's location shut down (or reloaded) before anyone
    /// answered, or a prompt was asked of a closed location. Not the user's stop.
    #[error("Permission request cancelled because the location shut down.")]
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct AssertInput {
    pub id: Option<String>,
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub save: Option<Vec<String>>,
    pub metadata: Option<serde_json::Map<String, Value>>,
    pub source: Option<Source>,
    pub agent: Option<String>,
    /// The directory of the location the request is made from, whose agents' rules decide it (`Permission.Service` is
    /// a location's own). The session's own location by default.
    pub location: Option<String>,
}

/// What the permission service needs from the rest of core.
pub trait PermissionContext: Send + Sync {
    /// Loads the agents whose rules decide a session's requests from `location` (by default its own), if they aren't yet.
    fn prepare(&self, _session_id: &str, _location: Option<&str>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    /// Agent + session rules (`configured`) at `location` (by default the session's own), or `None` if the session does
    /// not exist. Rules that aren't loaded deny everything.
    fn configured(&self, session_id: &str, agent: Option<&str>, location: Option<&str>) -> Option<Ruleset>;
    /// Saved "always" rules for the project of `session_id`.
    fn saved(&self, session_id: &str) -> Vec<PermissionRule>;
    /// Save "always" rules for the project of `session_id`.
    fn save(&self, session_id: &str, action: &str, resources: &[String]);
    fn publish(&self, kind: &str, data: Value);
    /// [`PermissionContext::publish`] from a given location's permission service, for a session that may already be
    /// gone or have moved away.
    fn publish_at(&self, kind: &str, data: Value, _location: Option<oc_schema::types::LocationRef>) {
        self.publish(kind, data)
    }
    /// `permission.evaluate` plugin hook: returns the (possibly mutated) event.
    fn evaluate_hook(&self, _session_id: &str, event: Value) -> futures::future::BoxFuture<'static, Value> {
        Box::pin(async move { event })
    }
    /// `ManagedPolicy.statements(config.entries())` where the session's location runs: its `tool.use`,
    /// `experimental.tool.auto` and `experimental.permission.save` statements decide before the evaluate hooks run
    /// (2.4.5, #67687).
    fn policies(&self, _session_id: &str) -> Vec<oc_config::policy::Statement> {
        Vec::new()
    }
}

struct Pending {
    request: Request,
    agent: Option<String>,
    location: Option<String>,
    tx: oneshot::Sender<Result<(), PermissionError>>,
}

pub struct Permissions {
    ctx: Arc<dyn PermissionContext>,
    pending: Mutex<indexmap::IndexMap<String, Pending>>,
    closed: Mutex<bool>,
}

pub enum Evaluated {
    Deny(Ruleset),
    Allow(Ruleset),
    Ask(Ruleset),
}

/// What an evaluation decided (`evaluateInput`'s result).
struct Hooked {
    evaluated: Evaluated,
    message: Option<String>,
    /// `metadata.required`: an `experimental.tool.auto` ask, which no Allow always settles.
    required: bool,
    /// The patterns an Allow always may save; none when `experimental.permission.save` denies saving.
    save: Option<Vec<String>>,
}

impl Hooked {
    fn new(evaluated: Evaluated, message: Option<String>) -> Self {
        Hooked { evaluated, message, required: false, save: None }
    }
}

impl Permissions {
    pub fn new(ctx: Arc<dyn PermissionContext>) -> Self {
        Permissions { ctx, pending: Mutex::new(Default::default()), closed: Mutex::new(false) }
    }

    /// `evaluateInput`'s rules: configured denies first, then saved approvals settle only what would ask
    /// (`PermissionPolicy.fallback(base, saved)`, 2.4.3), unless `experimental.permission.save` turns them off. The
    /// rules carried are those `PermissionPolicy.relevant` lists.
    fn evaluate_rules(&self, input: &AssertInput, rules: Ruleset, use_saved: bool) -> Evaluated {
        let saved = if use_saved { self.ctx.saved(&input.session_id) } else { Vec::new() };
        let ask = input.resources.iter().any(|r| fallback(&input.action, r, &rules, &saved).effect == Effect::Ask);
        // `relevant(fallback(base, saved))`: saved rules come first, and only while the base can still ask.
        let all = if saved.is_empty() {
            rules
        } else if rules.is_empty()
            || oc_tools::policy::reachable_effects(&rules, &input.action).contains(&Effect::Ask)
        {
            saved.into_iter().chain(rules).collect()
        } else {
            rules
        };
        if ask { Evaluated::Ask(all) } else { Evaluated::Allow(all) }
    }

    /// `evaluateInput`: configured denies, then the managed policy (`tool.use` denies, `experimental.tool.auto` asks,
    /// `experimental.permission.save` drops saved approvals and Allow always, 2.4.5 #67687), then the
    /// `permission.evaluate` hook (not run for denies before it), then the unattended rules.
    async fn evaluate_hooked(&self, input: &AssertInput) -> Option<Hooked> {
        self.ctx.prepare(&input.session_id, input.location.as_deref()).await;
        let base = self.ctx.configured(&input.session_id, input.agent.as_deref(), input.location.as_deref())?;
        if input.resources.iter().any(|r| evaluate(&input.action, r, &base).effect == Effect::Deny) {
            return Some(Hooked::new(Evaluated::Deny(base), None));
        }
        let statements = self.ctx.policies(&input.session_id);
        let unanalyzed = input.metadata.as_ref().is_some_and(|m| m.get("reason").is_some_and(Value::is_string));
        let policy = oc_config::policy::tool_policy(&statements, &input.action, &input.resources, unanalyzed);
        if let Some(oc_config::policy::ToolPolicy::Deny(message)) = policy {
            return Some(Hooked::new(Evaluated::Deny(base), Some(message)));
        }
        let save_denied =
            oc_config::policy::save_denied(&statements, &input.action, &input.resources, input.save.as_deref().unwrap_or_default());
        let (effect, rules) = match self.evaluate_rules(input, base, !save_denied) {
            Evaluated::Deny(rules) => ("deny", rules),
            Evaluated::Allow(rules) => ("allow", rules),
            Evaluated::Ask(rules) => ("ask", rules),
        };
        let mut event = serde_json::Map::new();
        event.insert("sessionID".into(), Value::String(input.session_id.clone()));
        if let Some(agent) = &input.agent {
            event.insert("agent".into(), Value::String(agent.clone()));
        }
        event.insert("action".into(), Value::String(input.action.clone()));
        event.insert("resources".into(), serde_json::to_value(&input.resources).unwrap_or_default());
        if let Some(metadata) = &input.metadata {
            event.insert("metadata".into(), Value::Object(metadata.clone()));
        }
        if let Some(source) = row(&input.source) {
            event.insert("source".into(), serde_json::to_value(source).unwrap_or_default());
        }
        event.insert("effect".into(), Value::String(effect.into()));
        let out = self.ctx.evaluate_hook(&input.session_id, Value::Object(event)).await;
        let message = out.get("message").and_then(Value::as_str).map(String::from);
        let evaluated = match out.get("effect").and_then(Value::as_str).unwrap_or(effect) {
            "deny" => Evaluated::Deny(rules),
            "allow" => Evaluated::Allow(rules),
            _ => Evaluated::Ask(rules),
        };
        let unattended = current_unattended();
        // `experimental.tool.auto` denies: a fresh decision from someone present, never saved, never settled
        // unattended (`metadata.required`).
        if policy == Some(oc_config::policy::ToolPolicy::Ask) && !matches!(evaluated, Evaluated::Deny(_)) {
            let rules = match evaluated {
                Evaluated::Deny(rules) | Evaluated::Allow(rules) | Evaluated::Ask(rules) => rules,
            };
            if unattended.is_none() {
                return Some(Hooked { evaluated: Evaluated::Ask(rules), message, required: true, save: None });
            }
            let message = format!("Permission {} needs approval, and nobody is present to give it", input.action);
            return Some(Hooked::new(Evaluated::Deny(rules), Some(message)));
        }
        let save = if save_denied { None } else { input.save.clone() };
        // Nobody is present to answer: the unattended rules settle the ask. When the evaluate hook downgraded `allow`
        // to `ask`, they must allow the request themselves rather than inherit the pre-hook `allow` (2.4.3, #65945).
        if let (Evaluated::Ask(rules), Some(unattended)) = (&evaluated, unattended) {
            let asked = effect == "ask";
            let base = if asked { self.ctx.configured(&input.session_id, input.agent.as_deref(), input.location.as_deref()).unwrap_or_default() } else { vec![] };
            let saved = if asked && !save_denied { self.ctx.saved(&input.session_id) } else { vec![] };
            // `override(effective, unattended)`: the last matching unattended rule, else the configured and saved ones.
            let settled = |r: &str| match unattended.iter().rev().find(|u| {
                matches_action(u, &input.action)
                    && wildcard::matches_case(r, &u.resource, ignores_case(&input.action, r))
            }) {
                Some(rule) => rule.effect,
                None if asked => fallback(&input.action, r, &base, &saved).effect,
                None => Effect::Ask,
            };
            if (asked || !input.resources.is_empty()) && input.resources.iter().all(|r| settled(r) == Effect::Allow) {
                return Some(Hooked::new(Evaluated::Allow(rules.clone()), None));
            }
            let message = format!("Permission {} needs approval, and nobody is present to give it", input.action);
            return Some(Hooked::new(Evaluated::Deny(rules.clone()), Some(message)));
        }
        Some(Hooked { evaluated, message, required: false, save })
    }

    /// `request(input, result)`: the request a result asks with. A required one says so in its metadata, and its
    /// saved patterns are those the result kept.
    fn request_for(mut request: Request, hooked: &Hooked) -> Request {
        request.message = hooked.message.clone();
        request.save = hooked.save.clone();
        if hooked.required {
            request.metadata.get_or_insert_with(Default::default).insert("required".into(), Value::Bool(true));
        }
        request
    }

    fn request(input: &AssertInput) -> Request {
        Request {
            id: input.id.clone().unwrap_or_else(oc_schema::id::permission),
            session_id: input.session_id.clone(),
            action: input.action.clone(),
            resources: input.resources.clone(),
            save: input.save.clone(),
            metadata: input.metadata.clone(),
            source: row(&input.source),
            message: None,
        }
    }

    /// `create`: fails with `Permission.AlreadyExistsError` (the request's ID) while a request with its ID is pending.
    fn create(
        &self,
        request: Request,
        agent: Option<String>,
        location: Option<String>,
    ) -> Result<oneshot::Receiver<Result<(), PermissionError>>, AlreadyExists> {
        self.create_at(request, agent, location, false)
    }

    /// [`Self::create`] for a caller whose location may have closed (`location_closed`): only creating a prompt needs
    /// an open location (2.6.4, #71748).
    fn create_at(
        &self,
        request: Request,
        agent: Option<String>,
        location: Option<String>,
        location_closed: bool,
    ) -> Result<oneshot::Receiver<Result<(), PermissionError>>, AlreadyExists> {
        let (tx, rx) = oneshot::channel();
        if location_closed || *self.closed.lock() {
            let _ = tx.send(Err(PermissionError::Cancelled));
            return Ok(rx);
        }
        // Registered before it is announced, so a reply that follows the event at once finds it (`pending.set`, then
        // `publish`).
        let event = serde_json::to_value(&request).unwrap();
        {
            let mut pending = self.pending.lock();
            if pending.contains_key(&request.id) {
                return Err(AlreadyExists { request_id: request.id });
            }
            pending.insert(request.id.clone(), Pending { request, agent, location, tx });
        }
        self.ctx.publish("permission.asked", event);
        Ok(rx)
    }

    /// `assert`: Ok when allowed, waits for a reply when `ask`.
    pub async fn assert(&self, input: AssertInput) -> Result<(), PermissionError> {
        self.assert_at(input, &|| false).await
    }

    /// `assert` from a location that may have closed since the caller started: a running step still borrows its
    /// location after a reload, so the rules keep being evaluated, and only an `ask` of a closed location is
    /// cancelled (`Permission.CancelledError`, 2.6.4, #71748).
    pub async fn assert_at(&self, input: AssertInput, location_closed: &(dyn Fn() -> bool + Send + Sync)) -> Result<(), PermissionError> {
        let Some(hooked) = self.evaluate_hooked(&input).await else {
            return Err(PermissionError::Blocked {
                rules: vec![],
                permission: input.action.clone(),
                resources: input.resources.clone(),
                reason: Some(format!("Session not found: {}", input.session_id)),
            });
        };
        let request = Self::request_for(Self::request(&input), &hooked);
        match hooked.evaluated {
            Evaluated::Deny(rules) => Err(PermissionError::Blocked {
                rules: rules.into_iter().filter(|r| matches_action(r, &input.action)).collect(),
                permission: input.action.clone(),
                resources: input.resources.clone(),
                reason: hooked.message,
            }),
            Evaluated::Allow(_) => Ok(()),
            Evaluated::Ask(_) => {
                let id = request.id.clone();
                // Internal callers never supply a request ID, so a duplicate is a defect here, not caller input.
                let rx = match self.create_at(request, input.agent.clone(), input.location.clone(), location_closed()) {
                    Ok(rx) => rx,
                    Err(error) => {
                        tracing::error!(%error, "permission request ID reused");
                        return Err(PermissionError::Declined);
                    }
                };
                let guard = PendingGuard { owner: self, id };
                let result = rx.await.unwrap_or(Err(PermissionError::Declined));
                drop(guard);
                result
            }
        }
    }

    /// `assertNotDenied`: fails only when the rules (or the `permission.evaluate` hook) deny;
    /// `ask` and `allow` both pass without creating a request.
    pub async fn assert_not_denied(&self, input: AssertInput) -> Result<(), PermissionError> {
        let Some(hooked) = self.evaluate_hooked(&input).await else {
            return Err(PermissionError::Blocked {
                rules: vec![],
                permission: input.action.clone(),
                resources: input.resources.clone(),
                reason: Some(format!("Session not found: {}", input.session_id)),
            });
        };
        match hooked.evaluated {
            Evaluated::Deny(rules) => Err(PermissionError::Blocked {
                rules: rules.into_iter().filter(|r| matches_action(r, &input.action)).collect(),
                permission: input.action.clone(),
                resources: input.resources.clone(),
                reason: hooked.message,
            }),
            Evaluated::Allow(_) | Evaluated::Ask(_) => Ok(()),
        }
    }

    /// `allows`: true only when the rules (and the `permission.evaluate` hook) already allow the
    /// request; never asks the user.
    /// The agent's and session's configured rules (no saved approvals); empty for an unknown session.
    pub async fn configured_rules(&self, session_id: &str, agent: Option<&str>, location: Option<&str>) -> Ruleset {
        self.ctx.prepare(session_id, location).await;
        self.ctx.configured(session_id, agent, location).unwrap_or_default()
    }

    pub async fn allows(&self, input: AssertInput) -> bool {
        matches!(self.evaluate_hooked(&input).await, Some(Hooked { evaluated: Evaluated::Allow(_), .. }))
    }

    /// `ask`: returns the request id and effect without waiting.
    /// `ask`: a request ID the caller gave that is already pending fails with `AlreadyExists` (2.4.5, #68073) and
    /// leaves that request as it was.
    pub async fn ask(&self, input: AssertInput) -> Result<(String, Effect), AlreadyExists> {
        let request = Self::request(&input);
        let id = request.id.clone();
        if *self.closed.lock() {
            return Ok((id, Effect::Deny));
        }
        let evaluated = self.evaluate_hooked(&input).await;
        let request = match &evaluated {
            Some(hooked) => Self::request_for(request, hooked),
            None => request,
        };
        Ok(match evaluated.map(|hooked| hooked.evaluated) {
            Some(Evaluated::Ask(_)) => {
                drop(self.create(request, input.agent.clone(), input.location.clone())?);
                (id, Effect::Ask)
            }
            Some(Evaluated::Allow(_)) => (id, Effect::Allow),
            _ => (id, Effect::Deny),
        })
    }

    /// `reply`. After an "always" reply with rules to save, every other pending request is
    /// re-evaluated like a new ask, including the `permission.evaluate` hook, and the ones now
    /// allowed are approved (`core/src/permission.ts` `reply`).
    pub async fn reply(&self, request_id: &str, reply: Reply, message: Option<String>) -> Result<(), String> {
        let publish = |sid: &str, rid: &str, r: &str| {
            self.ctx.publish("permission.replied", serde_json::json!({"sessionID": sid, "requestID": rid, "reply": r}))
        };
        let candidates: Vec<(String, AssertInput)> = {
            let mut pending = self.pending.lock();
            let Some(existing) = pending.shift_remove(request_id) else {
                return Err(request_id.to_string());
            };
            publish(&existing.request.session_id, &existing.request.id, reply_str(reply));
            let fail = || match &message {
                Some(m) => PermissionError::Corrected { feedback: m.clone() },
                None => PermissionError::Declined,
            };
            if reply == Reply::Reject {
                let _ = existing.tx.send(Err(fail()));
                let same: Vec<String> = pending
                    .iter()
                    .filter(|(_, p)| p.request.session_id == existing.request.session_id)
                    // Only the asks of the same assistant message (2.3.1).
                    .filter(|(_, p)| {
                        p.request.source.as_ref().map(|s| &s.message_id) == existing.request.source.as_ref().map(|s| &s.message_id)
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for id in same {
                    if let Some(item) = pending.shift_remove(&id) {
                        publish(&item.request.session_id, &item.request.id, "reject");
                        let _ = item.tx.send(Err(fail()));
                    }
                }
                return Ok(());
            }
            let save = existing.request.save.clone().unwrap_or_default();
            if reply == Reply::Always && !save.is_empty() {
                self.ctx.save(&existing.request.session_id, &existing.request.action, &save);
            }
            let _ = existing.tx.send(Ok(()));
            if reply != Reply::Always || save.is_empty() {
                return Ok(());
            }
            pending
                .iter()
                // A required ask (`experimental.tool.auto`) needs its own decision.
                .filter(|(_, item)| item.request.metadata.as_ref().and_then(|m| m.get("required")) != Some(&Value::Bool(true)))
                .map(|(id, item)| {
                    (
                        id.clone(),
                        AssertInput {
                            id: Some(item.request.id.clone()),
                            session_id: item.request.session_id.clone(),
                            action: item.request.action.clone(),
                            resources: item.request.resources.clone(),
                            save: item.request.save.clone(),
                            metadata: item.request.metadata.clone(),
                            source: item.request.source.clone(),
                            agent: item.agent.clone(),
                            location: item.location.clone(),
                        },
                    )
                })
                .collect()
        };
        for (id, input) in candidates {
            // A missing session is skipped (upstream catches `Session.NotFoundError`).
            if !matches!(self.evaluate_hooked(&input).await, Some(Hooked { evaluated: Evaluated::Allow(_), .. })) {
                continue;
            }
            // Still pending? It may have been answered or abandoned while the hook ran.
            let Some(item) = self.pending.lock().shift_remove(&id) else { continue };
            publish(&item.request.session_id, &item.request.id, "always");
            let _ = item.tx.send(Ok(()));
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<Request> {
        self.pending.lock().values().map(|p| p.request.clone()).collect()
    }

    pub fn for_session(&self, session_id: &str) -> Vec<Request> {
        self.pending.lock().values().filter(|p| p.request.session_id == session_id).map(|p| p.request.clone()).collect()
    }

    pub fn get(&self, id: &str) -> Option<Request> {
        self.pending.lock().get(id).map(|p| p.request.clone())
    }

    pub fn close(&self) {
        *self.closed.lock() = true;
        self.reject_where(|_| true);
    }

    /// Reject pending requests of the matching sessions (a location scope closing): each waiting assert fails with
    /// `Permission.CancelledError`.
    pub fn reject_where(&self, mut matches: impl FnMut(&str) -> bool) {
        let drained: Vec<Pending> = {
            let mut pending = self.pending.lock();
            let ids: Vec<String> = pending.iter().filter(|(_, p)| matches(&p.request.session_id)).map(|(k, _)| k.clone()).collect();
            ids.iter().filter_map(|id| pending.shift_remove(id)).collect()
        };
        for item in drained {
            self.ctx.publish(
                "permission.replied",
                serde_json::json!({"sessionID": item.request.session_id, "requestID": item.request.id, "reply": "reject"}),
            );
            let _ = item.tx.send(Err(PermissionError::Cancelled));
        }
    }

    /// Rejects every pending request of a session that was deleted or moved away from `location`
    /// (`InteractionSettlement.settle`), announcing each reply from that location.
    pub fn reject_session(&self, session_id: &str, location: Option<oc_schema::types::LocationRef>) {
        let drained: Vec<Pending> = {
            let mut pending = self.pending.lock();
            let ids: Vec<String> = pending.iter().filter(|(_, p)| p.request.session_id == session_id).map(|(k, _)| k.clone()).collect();
            ids.iter().filter_map(|id| pending.shift_remove(id)).collect()
        };
        for item in drained {
            self.ctx.publish_at(
                "permission.replied",
                serde_json::json!({"sessionID": item.request.session_id, "requestID": item.request.id, "reply": "reject"}),
                location.clone(),
            );
            let _ = item.tx.send(Err(PermissionError::Declined));
        }
    }
}

struct PendingGuard<'a> {
    owner: &'a Permissions,
    id: String,
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.owner.pending.lock().shift_remove(&self.id);
    }
}

fn reply_str(r: Reply) -> &'static str {
    match r {
        Reply::Once => "once",
        Reply::Always => "always",
        Reply::Reject => "reject",
    }
}

#[allow(dead_code)]
type _Unused = HashMap<(), ()>;

#[cfg(test)]
mod tests {

    /// permission.test.ts (2.4.1, #64626): file rules match without case where file systems ignore it by default.
    #[test]
    fn matches_file_rules_without_case_where_file_systems_ignore_it() {
        let rule = |action: &str, resource: &str, effect: Effect| PermissionRule { action: action.into(), resource: resource.into(), effect };
        let rules = vec![
            rule("*", "*", Effect::Allow),
            rule("edit", ".opencode/*", Effect::Ask),
            rule("read", "*.env", Effect::Deny),
            rule("shell", "git push*", Effect::Ask),
        ];
        let files = cfg!(any(target_os = "macos", windows));
        assert_eq!(evaluate("edit", ".OPENCODE/plugins/guard.ts", &rules).effect, if files { Effect::Ask } else { Effect::Allow });
        assert_eq!(evaluate("read", "Secrets.ENV", &rules).effect, if files { Effect::Deny } else { Effect::Allow });
        // Commands and other resources keep their case outside Windows.
        assert_eq!(evaluate("shell", "GIT PUSH origin dev", &rules).effect, if cfg!(windows) { Effect::Ask } else { Effect::Allow });
        assert!(crate::wildcard::matches_case(".OPENCODE/x", ".opencode/*", true));
        assert!(!crate::wildcard::matches_case(".OPENCODE/x", ".opencode/*", false));
        assert_eq!(crate::wildcard::matches(".OPENCODE/x", ".opencode/*"), cfg!(windows));
    }
    use super::*;

    /// permission.test.ts "matches a Windows machine's file rules without case on any server" (2.4.3, #66912).
    #[test]
    fn matches_a_windows_machines_file_rules_without_case_on_any_server() {
        let rule = |action: &str, resource: &str, effect: Effect| PermissionRule { action: action.into(), resource: resource.into(), effect };
        let rules = vec![
            rule("*", "*", Effect::Allow),
            rule("read", "win:C:/Windows/*", Effect::Deny),
            rule("read", "win://server/share/*", Effect::Deny),
            rule("read", "gpu:/work/*", Effect::Deny),
        ];
        assert_eq!(evaluate("read", "win:c:/windows/win.ini", &rules).effect, Effect::Deny);
        assert_eq!(evaluate("read", "win://SERVER/Share/x", &rules).effect, Effect::Deny);
        assert_eq!(evaluate("read", "win:\\\\SERVER\\Share\\x", &rules).effect, Effect::Deny);
        // Local Windows paths match case-insensitively on any server platform (2.4.5, #67211).
        let local_windows = vec![
            rule("*", "*", Effect::Allow),
            rule("read", "C:/Users/Alice/*", Effect::Deny),
            rule("read", "//server/share/*", Effect::Deny),
        ];
        assert_eq!(evaluate("read", "c:/users/alice/secret.txt", &local_windows).effect, Effect::Deny);
        assert_eq!(evaluate("read", "C:\\USERS\\ALICE\\secret.txt", &local_windows).effect, Effect::Deny);
        assert_eq!(evaluate("read", "//SERVER/Share/x", &local_windows).effect, Effect::Deny);
        assert_eq!(evaluate("read", "\\\\SERVER\\Share\\x", &local_windows).effect, Effect::Deny);
        // A POSIX machine's paths keep their case where this server's files do.
        let files = cfg!(any(target_os = "macos", windows));
        assert_eq!(evaluate("read", "gpu:/WORK/a", &rules).effect, if files { Effect::Deny } else { Effect::Allow });
        // POSIX workspace sandboxes stay case-sensitive on every host; Windows sandboxes ignore case.
        for action in PATH_ACTIONS {
            let sandbox = vec![rule(action, "wrk_abc:/workspace/secret/*", Effect::Allow)];
            assert_eq!(evaluate(action, "wrk_abc:/workspace/secret/file", &sandbox).effect, Effect::Allow);
            assert_eq!(evaluate(action, "wrk_abc:/workspace/Secret/file", &sandbox).effect, Effect::Ask);
        }
        let sandbox = vec![rule("read", "wrk_abc:C:/Windows/*", Effect::Deny)];
        assert_eq!(evaluate("read", "wrk_abc:c:/windows/win.ini", &sandbox).effect, Effect::Deny);
        assert!(ignores_case("read", "local:C:/x"));
        assert_eq!(ignores_case("read", "mac:*"), files);
        assert_eq!(ignores_case("shell", "C:/x"), cfg!(windows));
    }

    /// permission.test.ts "grants artifact_publish only through an allow that names it" (2.4.6, #66227).
    #[test]
    fn grants_artifact_publish_only_through_an_allow_that_names_it() {
        let rule = |action: &str, resource: &str, effect: Effect| PermissionRule { action: action.into(), resource: resource.into(), effect };
        let all = rule("*", "*", Effect::Allow);
        let named = rule("artifact_publish", "console:*", Effect::Allow);
        let publish = |rules: Vec<PermissionRule>| evaluate("artifact_publish", "console:org_1:private", &rules).effect;
        assert_eq!(publish(vec![all.clone()]), Effect::Ask);
        assert_eq!(publish(vec![all.clone(), named.clone()]), Effect::Allow);
        assert_eq!(publish(vec![named.clone(), rule("*", "*", Effect::Deny)]), Effect::Deny);
        assert_eq!(publish(vec![named, rule("artifact_*", "*", Effect::Ask)]), Effect::Ask);
        assert_eq!(evaluate("read", "src/index.ts", &[all]).effect, Effect::Allow);
    }

    /// permission.test.ts "leaves artifact_publish out of the rules a blanket allow scopes" (2.4.6).
    #[test]
    fn leaves_artifact_publish_out_of_the_rules_a_blanket_allow_scopes() {
        let rules = vec![PermissionRule { action: "*".into(), resource: "console:*".into(), effect: Effect::Allow }];
        assert!(oc_tools::policy::scoped_rules(&rules, "artifact_publish").is_empty());
        assert_eq!(oc_tools::policy::reachable_effects(&rules, "artifact_publish"), [Effect::Ask]);
        assert_eq!(oc_tools::policy::scoped_rules(&rules, "read").len(), 1);
    }

    /// permission.test.ts "lets an Allow always grant artifact_publish where a blanket allow doesn't" (2.4.6).
    #[tokio::test]
    async fn lets_an_allow_always_grant_artifact_publish_where_a_blanket_allow_doesnt() {
        let ctx = Arc::new(PolicyCtx::default());
        *ctx.rules.lock() = vec![PermissionRule { action: "*".into(), resource: "*".into(), effect: Effect::Allow }];
        let permissions = Permissions::new(ctx.clone());
        let publish = || AssertInput {
            id: None,
            session_id: "ses_any".into(),
            action: "artifact_publish".into(),
            resources: vec!["console:org_1:private".into()],
            save: None,
            metadata: None,
            source: None,
            agent: None,
            location: None,
        };
        assert!(!permissions.allows(publish()).await);
        ctx.saved.lock().push(PermissionRule { action: "artifact_publish".into(), resource: "console:org_1:private".into(), effect: Effect::Allow });
        assert!(permissions.allows(publish()).await);
    }

    /// An agent that allows everything, under a plugin that downgrades every request to `ask`.
    struct Downgraded;

    impl PermissionContext for Downgraded {
        fn configured(&self, _session_id: &str, _agent: Option<&str>, _location: Option<&str>) -> Option<Ruleset> {
            Some(vec![PermissionRule { action: "read".into(), resource: "*".into(), effect: Effect::Allow }])
        }
        fn saved(&self, _session_id: &str) -> Vec<PermissionRule> {
            vec![]
        }
        fn save(&self, _session_id: &str, _action: &str, _resources: &[String]) {}
        fn publish(&self, _kind: &str, _data: Value) {}
        fn evaluate_hook(&self, _session_id: &str, mut event: Value) -> futures::future::BoxFuture<'static, Value> {
            event["effect"] = "ask".into();
            Box::pin(async move { event })
        }
    }

    /// permission.test.ts "denies when Unattended is empty and an evaluate hook downgrades allow to ask" (2.4.3,
    /// #65945): the unattended rules must allow such a request themselves.
    #[tokio::test]
    async fn unattended_rules_must_allow_what_a_hook_downgraded() {
        let permissions = Permissions::new(Arc::new(Downgraded));
        let request = || input("per_downgraded", "ses_any", "README.md", false);
        let denied = unattended(vec![], permissions.assert(request())).await;
        assert!(matches!(denied, Err(PermissionError::Blocked { .. })), "{denied:?}");
        let allow = vec![PermissionRule { action: "read".into(), resource: "*".into(), effect: Effect::Allow }];
        assert!(unattended(allow, permissions.assert(request())).await.is_ok());
    }

    #[derive(Default)]
    struct Ctx {
        saved: Mutex<Vec<PermissionRule>>,
        hooked: Arc<Mutex<Vec<Value>>>,
        replies: Mutex<Vec<(String, String)>>,
    }

    impl PermissionContext for Ctx {
        fn configured(&self, session_id: &str, _agent: Option<&str>, _location: Option<&str>) -> Option<Ruleset> {
            let effect = if session_id == "ses_deny" { Effect::Deny } else { Effect::Ask };
            (session_id != "ses_gone").then(|| vec![PermissionRule { action: "*".into(), resource: "*".into(), effect }])
        }
        fn saved(&self, _session_id: &str) -> Vec<PermissionRule> {
            self.saved.lock().clone()
        }
        fn save(&self, _session_id: &str, action: &str, resources: &[String]) {
            self.saved.lock().extend(resources.iter().map(|r| PermissionRule { action: action.into(), resource: r.clone(), effect: Effect::Allow }));
        }
        fn publish(&self, kind: &str, data: Value) {
            if kind == "permission.replied" {
                self.replies.lock().push((data["requestID"].as_str().unwrap().into(), data["reply"].as_str().unwrap().into()));
            }
        }
        fn evaluate_hook(&self, _session_id: &str, mut event: Value) -> futures::future::BoxFuture<'static, Value> {
            let hooked = self.hooked.clone();
            Box::pin(async move {
                hooked.lock().push(event.clone());
                // A plugin keeps asking for `veto.env` even when a saved rule allows it.
                if event["resources"].as_array().is_some_and(|r| r.iter().any(|v| v == "veto.env")) {
                    event["effect"] = "ask".into();
                }
                event
            })
        }
    }

    fn input(id: &str, session: &str, resource: &str, save: bool) -> AssertInput {
        let mut metadata = serde_json::Map::new();
        metadata.insert("file".into(), resource.into());
        AssertInput {
            id: Some(id.into()),
            session_id: session.into(),
            action: "read".into(),
            resources: vec![resource.into()],
            save: save.then(|| vec!["*".into()]),
            metadata: Some(metadata),
            source: None,
            agent: Some("build".into()),
            location: None,
        }
    }

    /// Configured rules, saved approvals and managed policy statements a test sets.
    #[derive(Default)]
    struct PolicyCtx {
        rules: Mutex<Ruleset>,
        saved: Mutex<Vec<PermissionRule>>,
        policies: Mutex<Vec<oc_config::policy::Statement>>,
    }

    impl PermissionContext for PolicyCtx {
        fn configured(&self, _session_id: &str, _agent: Option<&str>, _location: Option<&str>) -> Option<Ruleset> {
            Some(self.rules.lock().clone())
        }
        fn saved(&self, _session_id: &str) -> Vec<PermissionRule> {
            self.saved.lock().clone()
        }
        fn save(&self, _session_id: &str, action: &str, resources: &[String]) {
            self.saved.lock().extend(resources.iter().map(|r| PermissionRule { action: action.into(), resource: r.clone(), effect: Effect::Allow }));
        }
        fn publish(&self, _kind: &str, _data: Value) {}
        fn policies(&self, _session_id: &str) -> Vec<oc_config::policy::Statement> {
            self.policies.lock().clone()
        }
    }

    fn rule(action: &str, resource: &str, effect: Effect) -> PermissionRule {
        PermissionRule { action: action.into(), resource: resource.into(), effect }
    }

    fn statements(list: &[(&str, &str, &str)]) -> Vec<oc_config::policy::Statement> {
        list.iter()
            .map(|(action, resource, effect)| oc_config::policy::Statement {
                action: oc_config::schema::PolicyAction::parse(action).unwrap(),
                resource: resource.to_string(),
                effect: oc_config::schema::PolicyEffect::parse(effect).unwrap(),
                message: oc_config::policy::CONFIGURATION_POLICY_MESSAGE.into(),
            })
            .collect()
    }

    fn assertion(id: &str, action: &str, resource: &str, save: Option<&str>, reason: Option<&str>) -> AssertInput {
        AssertInput {
            id: Some(id.into()),
            session_id: "ses_test".into(),
            action: action.into(),
            resources: vec![resource.into()],
            save: save.map(|s| vec![s.into()]),
            metadata: reason.map(|r| {
                let mut m = serde_json::Map::new();
                m.insert("reason".into(), r.into());
                m
            }),
            source: None,
            agent: None,
            location: None,
        }
    }

    fn required(perms: &Permissions, id: &str) -> Option<Value> {
        perms.get(id).and_then(|r| r.metadata).and_then(|m| m.get("required").cloned())
    }

    // permission.test.ts "experimental.tool.auto deny requires a fresh decision and cannot be saved or auto-settled"
    // (2.4.5, #67687)
    #[tokio::test]
    async fn experimental_tool_auto_deny_requires_a_fresh_decision() {
        let ctx = Arc::new(PolicyCtx::default());
        *ctx.rules.lock() = vec![rule("*", "*", Effect::Allow), rule("read", ".env", Effect::Ask)];
        ctx.saved.lock().push(rule("shell", "git push *", Effect::Allow));
        let perms = Permissions::new(ctx.clone());
        *ctx.policies.lock() = statements(&[
            ("tool.use", "shell:git push --force*", "deny"),
            ("tool.use", "shell:git *", "allow"),
            ("experimental.tool.auto", "shell:git push *", "deny"),
            ("experimental.tool.auto", "shell:git push --dry-run*", "allow"),
        ]);
        // An allowed exception lifts the experimental.tool.auto deny.
        assert_eq!(perms.ask(assertion("per_dry", "shell", "git push --dry-run", None, None)).await.unwrap().1, Effect::Allow);
        // An earlier tool.use deny is never weakened by a later experimental.tool.auto deny.
        *ctx.policies.lock() = statements(&[
            ("tool.use", "shell:git push --force*", "deny"),
            ("experimental.tool.auto", "shell:git push *", "deny"),
            ("experimental.tool.auto", "shell:git push --dry-run*", "allow"),
            ("tool.use", "shell:git push origin*", "allow"),
        ]);
        assert_eq!(perms.ask(assertion("per_force", "shell", "git push --force", None, None)).await.unwrap().1, Effect::Deny);
        // A matching command forces a required ask with its save stripped, ignoring saved approvals.
        let asked = perms.ask(assertion("per_req", "shell", "git push origin main", Some("git push *"), None)).await.unwrap();
        assert_eq!(asked.1, Effect::Ask);
        assert_eq!(required(&perms, "per_req"), Some(Value::Bool(true)));
        assert_eq!(perms.get("per_req").unwrap().save, None);
        // Required asks are not settled by another request's Allow always.
        let other = perms.ask(assertion("per_other", "read", ".env", Some("*"), None)).await.unwrap();
        perms.reply(&other.0, Reply::Always, None).await.unwrap();
        assert!(perms.get("per_req").is_some());
        perms.reply("per_req", Reply::Once, None).await.unwrap();
        // assertNotDenied only checks hard denies; unattended work cannot pass a required call.
        perms.assert_not_denied(assertion("per_check", "shell", "git push origin main", None, None)).await.unwrap();
        let allow_all = vec![rule("*", "*", Effect::Allow)];
        let unattended_ask = unattended(allow_all, perms.ask(assertion("per_unattended", "shell", "git push origin main", None, None))).await;
        assert_eq!(unattended_ask.unwrap().1, Effect::Deny);
        // Unanalyzable shell commands also require approval while a shell experimental.tool.auto deny exists.
        let opaque = perms.ask(assertion("per_opaque", "shell", "eval $CMD", None, Some("dynamic command"))).await.unwrap();
        assert_eq!(opaque.1, Effect::Ask);
        assert_eq!(required(&perms, "per_opaque"), Some(Value::Bool(true)));
        perms.reply("per_opaque", Reply::Once, None).await.unwrap();
        // ... and while only a shell deny policy exists.
        *ctx.policies.lock() = statements(&[("tool.use", "shell:rm -rf *", "deny")]);
        let opaque = perms.ask(assertion("per_opaque_deny", "shell", "eval $CMD", None, Some("dynamic command"))).await.unwrap();
        assert_eq!(opaque.1, Effect::Ask);
        assert_eq!(required(&perms, "per_opaque_deny"), Some(Value::Bool(true)));
        perms.reply("per_opaque_deny", Reply::Once, None).await.unwrap();
        // A later broad allow lifts earlier shell denies for opaque commands too.
        *ctx.policies.lock() = statements(&[("tool.use", "shell:rm -rf *", "deny"), ("tool.use", "shell:*", "allow")]);
        let lifted = perms.ask(assertion("per_lifted", "shell", "eval $CMD", None, Some("dynamic command"))).await.unwrap();
        assert_eq!(lifted.1, Effect::Allow);
    }

    // permission.test.ts "experimental.permission.save deny blocks saving and saved replays without prompting allowed
    // tools" (2.4.5, #67687)
    #[tokio::test]
    async fn experimental_permission_save_deny_blocks_saving_and_saved_replays() {
        let ctx = Arc::new(PolicyCtx::default());
        *ctx.rules.lock() = vec![rule("*", "*", Effect::Allow), rule("shell", "*", Effect::Ask), rule("external_directory", "*", Effect::Ask)];
        ctx.saved.lock().extend([rule("shell", "ls *", Effect::Allow), rule("external_directory", "/other/*", Effect::Allow)]);
        let perms = Permissions::new(ctx.clone());
        *ctx.policies.lock() = statements(&[
            ("experimental.permission.save", "*", "deny"),
            ("experimental.permission.save", "external_directory:*", "allow"),
        ]);
        // Already-allowed tools stay allowed silently.
        assert_eq!(perms.ask(assertion("per_read", "read", "src/index.ts", None, None)).await.unwrap().1, Effect::Allow);
        // A scoped allow lets external_directory keep its saved replay.
        assert_eq!(perms.ask(assertion("per_ext", "external_directory", "/other/file.ts", None, None)).await.unwrap().1, Effect::Allow);
        // A denied shell ignores its saved approval and strips its save, without marking it required.
        let asked = perms.ask(assertion("per_nosave", "shell", "ls -la", Some("ls *"), None)).await.unwrap();
        assert_eq!(asked.1, Effect::Ask);
        assert_eq!(perms.get("per_nosave").unwrap().save, None);
        assert_eq!(required(&perms, "per_nosave"), None);
        perms.reply("per_nosave", Reply::Once, None).await.unwrap();
    }

    // permission.test.ts "shows a nested call's request on its parent's row until the scope closes" (2.3.1, #64324)
    #[tokio::test]
    async fn shows_a_nested_calls_request_on_its_parents_row_until_the_scope_closes() {
        let perms = Permissions::new(Arc::new(Ctx::default()));
        let source = Source { kind: "tool".into(), message_id: "msg_test".into(), id: "call_child_64324".into() };
        let ask = |id: &str| {
            let mut asked = input(id, "ses_1", "a.txt", false);
            asked.source = Some(source.clone());
            perms.ask(asked)
        };
        {
            let _nested = nested("call_child_64324", "call_parent_64324");
            ask("per_nested").await.unwrap();
        }
        ask("per_after").await.unwrap();
        assert_eq!(perms.get("per_nested").unwrap().source, Some(Source { id: "call_parent_64324".into(), ..source.clone() }));
        assert_eq!(perms.get("per_after").unwrap().source, Some(source));
    }

    // permission.test.ts "shows a call nested two deep on the outermost call's row" (2.4.3, #66919)
    #[tokio::test]
    async fn shows_a_call_nested_two_deep_on_the_outermost_calls_row() {
        let perms = Permissions::new(Arc::new(Ctx::default()));
        let source = Source { kind: "tool".into(), message_id: "msg_test".into(), id: "call_grandchild_66919".into() };
        {
            let _child = nested("call_child_66919", "call_parent_66919");
            let _grandchild = nested("call_grandchild_66919", "call_child_66919");
            let mut asked = input("per_deep", "ses_1", "a.txt", false);
            asked.source = Some(source.clone());
            perms.ask(asked).await.unwrap();
        }
        assert_eq!(perms.get("per_deep").unwrap().source, Some(Source { id: "call_parent_66919".into(), ..source }));
    }

    // permission-duplicate-id.test.ts (2.4.5, #68073): a request ID already pending is refused and the first request
    // stays as it was.
    #[tokio::test]
    async fn a_pending_request_id_cannot_be_asked_again() {
        let perms = Permissions::new(Arc::new(Ctx::default()));
        assert_eq!(perms.ask(input("per_twice", "ses_1", "a.txt", false)).await.unwrap().0, "per_twice");
        let again = perms.ask(input("per_twice", "ses_1", "b.txt", false)).await.unwrap_err();
        assert_eq!(again.to_string(), "Permission request already pending: per_twice");
        assert_eq!(perms.get("per_twice").unwrap().resources, ["a.txt"]);
    }

    // permission.test.ts "rejects sibling requests in the same step and leaves another step's request pending" (2.3.1)
    #[tokio::test]
    async fn rejects_siblings_in_the_same_step_only() {
        let perms = Permissions::new(Arc::new(Ctx::default()));
        let ask = |call: &str, message: &str| {
            let mut asked = input(&format!("per_{call}"), "ses_1", "a.txt", false);
            asked.source = Some(Source { kind: "tool".into(), message_id: message.into(), id: format!("call_{call}") });
            perms.ask(asked)
        };
        ask("first", "msg_one").await.unwrap();
        ask("sibling", "msg_one").await.unwrap();
        ask("other", "msg_two").await.unwrap();
        perms.reply("per_first", Reply::Reject, None).await.unwrap();
        assert_eq!(perms.list().into_iter().map(|r| r.id).collect::<Vec<_>>(), ["per_other"]);
    }

    // permission.test.ts "checks for a deny without asking"
    #[tokio::test]
    async fn checks_for_a_deny_without_asking() {
        let ctx = Arc::new(Ctx::default());
        let perms = Permissions::new(ctx.clone());
        perms.assert_not_denied(input("per_a", "ses_1", "a.txt", false)).await.unwrap();
        assert!(perms.list().is_empty());
        let error = perms.assert_not_denied(input("per_b", "ses_deny", "a.txt", false)).await.unwrap_err();
        assert!(matches!(error, PermissionError::Blocked { ref permission, .. } if permission == "read"));
        assert!(perms.list().is_empty());
    }

    // permission.test.ts "reports whether a request is already allowed without asking" (#60689)
    #[tokio::test]
    async fn reports_whether_a_request_is_already_allowed_without_asking() {
        let ctx = Arc::new(Ctx::default());
        let perms = Permissions::new(ctx.clone());
        assert!(!perms.allows(input("per_a", "ses_1", "a.txt", false)).await);
        assert!(perms.list().is_empty());
        ctx.saved.lock().push(PermissionRule { action: "read".into(), resource: "*".into(), effect: Effect::Allow });
        assert!(perms.allows(input("per_b", "ses_1", "a.txt", false)).await);
        // The evaluate hook still decides: here it keeps asking for `veto.env`.
        assert!(!perms.allows(input("per_c", "ses_1", "veto.env", false)).await);
        assert!(!perms.allows(input("per_d", "ses_deny", "a.txt", false)).await);
        assert!(!perms.allows(input("per_e", "ses_gone", "a.txt", false)).await);
        // Closing prompts leaves the rules in force (2.6.4, #71748).
        perms.close();
        assert!(perms.allows(input("per_f", "ses_1", "a.txt", false)).await);
    }

    /// permission.test.ts "keeps evaluating allow and deny rules after closing prompts" (2.6.4, #71748).
    #[tokio::test]
    async fn keeps_evaluating_allow_and_deny_rules_after_closing_prompts() {
        let ctx = Arc::new(PolicyCtx::default());
        *ctx.rules.lock() = vec![rule("read", "*", Effect::Allow), rule("read", "private", Effect::Deny)];
        let perms = Permissions::new(ctx.clone());
        perms.close();
        perms.assert(input("per_a", "ses_1", "a.txt", false)).await.unwrap();
        assert!(perms.allows(input("per_b", "ses_1", "a.txt", false)).await);
        assert!(!perms.allows(input("per_c", "ses_1", "private", false)).await);
        let error = perms.assert(input("per_d", "ses_1", "private", false)).await.unwrap_err();
        assert!(matches!(error, PermissionError::Blocked { .. }), "{error:?}");
    }

    /// permission.test.ts "cancels pending and new prompts on location shutdown" (2.6.4, #71748): a pending ask and
    /// one made after the close fail with `Permission.CancelledError`, and `ask` reads as a deny.
    #[tokio::test]
    async fn cancels_pending_and_new_prompts_on_location_shutdown() {
        let perms = Arc::new(Permissions::new(Arc::new(Ctx::default())));
        let waiting = {
            let perms = perms.clone();
            tokio::spawn(async move { perms.assert(input("per_wait", "ses_1", "a.txt", false)).await })
        };
        while perms.list().is_empty() {
            tokio::task::yield_now().await;
        }
        perms.close();
        let pending = waiting.await.unwrap().unwrap_err();
        let late = perms.assert(input("per_late", "ses_1", "a.txt", false)).await.unwrap_err();
        for error in [pending, late] {
            assert!(matches!(error, PermissionError::Cancelled), "{error:?}");
            assert_eq!(error.to_string(), "Permission request cancelled because the location shut down.");
        }
        assert!(perms.list().is_empty());
        assert_eq!(perms.ask(input("per_ask", "ses_1", "a.txt", false)).await.unwrap().1, Effect::Deny);
        // A location of its own that closed cancels a new prompt there while the service stays open.
        let open = Permissions::new(Arc::new(Ctx::default()));
        let error = open.assert_at(input("per_closed", "ses_1", "a.txt", false), &|| true).await.unwrap_err();
        assert!(matches!(error, PermissionError::Cancelled));
        assert!(open.list().is_empty());
    }

    #[tokio::test]
    async fn always_recheck_runs_the_evaluate_hook() {
        let ctx = Arc::new(Ctx::default());
        let perms = Arc::new(Permissions::new(ctx.clone()));
        let mut waits = vec![];
        for (id, session, resource, save) in
            [("per_a", "ses_1", "a.env", true), ("per_b", "ses_2", "b.env", false), ("per_c", "ses_1", "veto.env", false), ("per_d", "ses_gone", "d.env", false)]
        {
            if session == "ses_gone" {
                // A pending request whose session disappeared is skipped by the re-check.
                let request = Permissions::request(&input(id, session, resource, save));
                waits.push(perms.create(request, Some("build".into()), None).unwrap());
                continue;
            }
            let p = perms.clone();
            let i = input(id, session, resource, save);
            let handle = tokio::spawn(async move { p.assert(i).await });
            tokio::task::yield_now().await;
            while !perms.list().iter().any(|r| r.id == id) {
                tokio::task::yield_now().await;
            }
            let (tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                let _ = tx.send(handle.await.unwrap());
            });
            waits.push(rx);
        }
        ctx.hooked.lock().clear();
        perms.reply("per_a", Reply::Always, None).await.unwrap();
        let remaining: Vec<String> = perms.list().into_iter().map(|r| r.id).collect();
        assert_eq!(remaining, vec!["per_c", "per_d"]);
        assert_eq!(*ctx.replies.lock(), vec![("per_a".into(), "always".into()), ("per_b".into(), "always".into())]);
        // The hook saw the re-checked requests with their stored metadata (not the missing session's).
        let hooked = ctx.hooked.lock().clone();
        assert_eq!(hooked.len(), 2);
        assert_eq!(hooked[0]["resources"], serde_json::json!(["b.env"]));
        assert_eq!(hooked[0]["metadata"], serde_json::json!({"file": "b.env"}));
        assert_eq!(hooked[0]["effect"], "allow");
        assert_eq!(hooked[1]["resources"], serde_json::json!(["veto.env"]));
        let mut waits = waits.into_iter();
        assert!(waits.next().unwrap().await.unwrap().is_ok());
        assert!(waits.next().unwrap().await.unwrap().is_ok());
    }
}
