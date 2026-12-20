//! Client data store: projects server events into session/message/permission/form state and
//! caches per-location catalogs (`client/src/solid/data.ts`). Pure: follow-up reads are returned
//! as [`Effect`]s for the app to execute.

use crate::api::types::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub mod reread;
#[cfg(test)]
mod reread_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Catalog {
    Agents,
    Commands,
    Models,
    Providers,
    References,
    Skills,
    Mcp,
    Integrations,
    Vcs,
    Shells,
    /// `GET /api/experimental/usage/limits` (`data.location.usage`): loaded only where something reads it.
    UsageLimits,
}

/// `streamKey`: `<assistantMessageID>:<kind>:<ordinal>`.
fn stream_key(mid: &str, kind: &str, d: &Value) -> String {
    let ordinal = d.get("ordinal").map(|o| o.to_string()).unwrap_or_else(|| "undefined".into());
    format!("{mid}:{kind}:{ordinal}")
}

/// Follow-up reads requested by event handling.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    SessionSync(String),
    MessagesSync(String),
    PendingSync(String),
    ActiveSync,
    LocationSync,
    Catalog(String, Catalog),
    MessageGet(String, String),
    /// `data.job.sync(rootID)`: list the running jobs of a session tree (started by [`Store::job_sync_start`]).
    JobSync(String),
}

#[derive(Clone, Debug, Default)]
pub struct LocationData {
    pub info: Option<LocationInfo>,
    pub vcs: Option<Value>,
    pub agents: Option<Vec<AgentInfo>>,
    pub commands: Option<Vec<CommandInfo>>,
    pub models: Option<Vec<ModelInfo>>,
    pub providers: Option<Vec<ProviderInfo>>,
    pub references: Option<Vec<ReferenceInfo>>,
    pub skills: Option<Vec<SkillInfo>>,
    pub mcp: Option<Vec<McpServer>>,
    pub integrations: Option<Vec<Value>>,
    pub shells: Vec<ShellInfo>,
    /// The Go allowance and Console budgets of the OpenCode Console workspace the location is signed in
    /// to: `None` until loaded, `Some(None)` when it isn't signed in.
    pub usage_limits: Option<Option<crate::util::usage_limits::Info>>,
}

#[derive(Clone, Debug, Default)]
pub struct Store {
    pub directory: String,
    pub sessions: HashMap<String, SessionInfo>,
    pub family: HashMap<String, Vec<String>>,
    pub active: HashMap<String, bool>,
    pub messages: HashMap<String, Vec<Message>>,
    pub message_cursor: HashMap<String, Option<String>>,
    pub pending: HashMap<String, Vec<InboxItem>>,
    pub permissions: HashMap<String, Vec<PermissionRequest>>,
    pub forms: HashMap<String, Vec<(FormInfo, Option<LocationRef>)>>,
    pub locations: HashMap<String, LocationData>,
    /// Optimistic admissions awaiting their durable echo.
    pub outbox: HashSet<String>,
    /// Loaded resource markers (`session:<id>`, `session.message:<id>`, ...).
    pub loaded: HashSet<String>,
    /// Shells observed per location.
    pub generation: u64,
    /// Location catalogs that were loaded or are loading (`hasLocation`): events refetch only these.
    pub requested: HashSet<(String, Catalog)>,
    /// `store.session.missing`: sessions the server reported deleted or not found.
    pub missing: HashSet<String>,
    /// `deletionEpoch`: bumped by every [`Store::mark_deleted`]; a sync remembers it when it starts.
    pub deletion_epoch: u64,
    /// `deletedAt`: the epoch each deleted session was marked at (at most [`DELETED_SESSION_LIMIT`]), and the
    /// marks oldest first (an entry re-marked later is stale there).
    deleted_at: HashMap<String, u64>,
    deleted_order: std::collections::VecDeque<(String, u64)>,
    /// `store.job`: running background jobs, for the session trees that synced them, in the order they arrived.
    /// Settled jobs are removed.
    pub jobs: Vec<JobInfo>,
    /// `store.jobTree`: job IDs the server listed for each synced tree root (it filters descendants itself), plus IDs
    /// that events added for owners known to be in the tree. Loaded session info only reaches direct children, so
    /// walking parents alone would drop a grandchild's jobs.
    pub job_tree: HashMap<String, HashSet<String>>,
    /// `jobUpdates`: job events that arrive while a tree's list is in flight, applied over its response (the latest
    /// info, or `None` once settled). A tree is in flight while it has an entry.
    job_updates: HashMap<String, Vec<(String, Option<JobInfo>)>>,
    /// Trees invalidated while their list was in flight: they list again once it settles.
    job_stale: HashSet<String>,
    /// `anchored`: sessions whose transcript starts at a known place in the server's (a page read, or the session's
    /// creation). Only these keep their older pages when the newest page is read again; a transcript that events
    /// alone built has no cursor to the messages before it.
    anchored: HashSet<String>,
    /// Text and reasoning parts whose start this client saw (`streaming`, 2.4.5 #68097), keyed
    /// `<message>:<kind>:<ordinal>`. A part already open when its message was read missed its earlier deltas: one
    /// that came back empty waits for its ended event's full text, one that came back with text extends it.
    streaming: HashSet<String>,
    /// `stranded`: inputs by session that an inbox read stopped listing (delivered or cancelled while the event was
    /// missed). Their rows stay where they were admitted until a transcript read places or drops them.
    stranded: HashMap<String, HashSet<String>>,
    /// The cursor each session's older page in flight was taken from ([`Store::take_older_cursor`]). A newer read
    /// that replaces the transcript forgets it, so that page no longer adjoins.
    paging: HashMap<String, String>,
}

/// `DELETED_SESSION_LIMIT`.
pub const DELETED_SESSION_LIMIT: usize = 512;

impl Store {
    pub fn new(directory: &str) -> Store {
        Store { directory: directory.to_string(), ..Default::default() }
    }

    pub fn location(&self, dir: Option<&str>) -> Option<&LocationData> {
        self.locations.get(dir.unwrap_or(&self.directory))
    }

    pub fn location_mut(&mut self, dir: &str) -> &mut LocationData {
        self.locations.entry(dir.to_string()).or_default()
    }

    /// Records that a location catalog is being loaded.
    pub fn mark_requested(&mut self, dir: &str, cat: Catalog) {
        self.requested.insert((dir.to_string(), cat));
    }

    /// `hasLocation`: the catalog was loaded or is loading for this location.
    pub fn catalog_active(&self, dir: &str, cat: Catalog) -> bool {
        if self.requested.contains(&(dir.to_string(), cat)) {
            return true;
        }
        let Some(l) = self.locations.get(dir) else { return false };
        match cat {
            Catalog::Agents => l.agents.is_some(),
            Catalog::Commands => l.commands.is_some(),
            Catalog::Models => l.models.is_some(),
            Catalog::Providers => l.providers.is_some(),
            Catalog::References => l.references.is_some(),
            Catalog::Skills => l.skills.is_some(),
            Catalog::Mcp => l.mcp.is_some(),
            Catalog::Integrations => l.integrations.is_some(),
            Catalog::Vcs => l.vcs.is_some(),
            Catalog::Shells => false,
            Catalog::UsageLimits => l.usage_limits.is_some(),
        }
    }

    /// `refreshLocation`: reload a catalog only where it was loaded or is loading.
    fn refresh_catalog(&self, fx: &mut Vec<Effect>, dir: &str, cat: Catalog) {
        if self.catalog_active(dir, cat) {
            fx.push(Effect::Catalog(dir.to_string(), cat));
        }
    }

    pub fn session(&self, id: &str) -> Option<&SessionInfo> {
        self.sessions.get(id)
    }

    /// Sessions sorted by `time.updated` desc.
    pub fn session_list(&self) -> Vec<&SessionInfo> {
        let mut v: Vec<&SessionInfo> = self.sessions.values().collect();
        v.sort_by(|a, b| b.time.updated.cmp(&a.time.updated).then(a.id.cmp(&b.id)));
        v
    }

    pub fn messages(&self, id: &str) -> &[Message] {
        self.messages.get(id).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn status(&self, id: &str) -> &'static str {
        if self.active.get(id).copied().unwrap_or(false) { "running" } else { "idle" }
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.active.get(id).copied().unwrap_or(false)
    }

    pub fn root(&self, id: &str) -> String {
        let mut current = id.to_string();
        let mut parent = self.sessions.get(id).and_then(|s| s.parent_id.clone());
        let mut seen: HashSet<String> = HashSet::from([id.to_string()]);
        while let Some(p) = parent {
            if !seen.insert(p.clone()) {
                break;
            }
            current = p.clone();
            parent = self.sessions.get(&p).and_then(|s| s.parent_id.clone());
        }
        current
    }

    pub fn family_of(&self, id: &str) -> Vec<String> {
        self.family.get(&self.root(id)).cloned().unwrap_or_default()
    }

    fn register(&mut self, id: &str) {
        if !self.sessions.contains_key(id) {
            return;
        }
        let root = self.root(id);
        if id != root
            && let Some(orphans) = self.family.remove(id)
        {
            let members = self.family.entry(root.clone()).or_default();
            for o in orphans {
                if !members.contains(&o) {
                    members.push(o);
                }
            }
        }
        let fam = self.family.entry(root).or_default();
        if !fam.iter().any(|x| x == id) {
            fam.push(id.to_string());
        }
    }

    /// `clearDeleted`.
    pub fn clear_deleted(&mut self, id: &str) {
        self.deleted_at.remove(id);
        self.missing.remove(id);
    }

    /// `markDeleted`: a `session.deleted` event or a `SessionNotFound` answer. The session leaves the store, and a
    /// sync that started before this drops its answer, so the session can't come back. A session still being
    /// created here (outbox) is left alone.
    pub fn mark_deleted(&mut self, id: &str) {
        if self.outbox.contains(id) {
            return;
        }
        self.deletion_epoch += 1;
        let epoch = self.deletion_epoch;
        self.deleted_at.insert(id.to_string(), epoch);
        self.deleted_order.push_back((id.to_string(), epoch));
        while self.deleted_at.len() > DELETED_SESSION_LIMIT {
            let Some((oldest, at)) = self.deleted_order.pop_front() else { break };
            if self.deleted_at.get(&oldest) == Some(&at) {
                self.deleted_at.remove(&oldest);
                self.missing.remove(&oldest);
            }
        }
        if self.deleted_order.len() > DELETED_SESSION_LIMIT * 4 {
            let live = &self.deleted_at;
            self.deleted_order.retain(|(id, at)| live.get(id) == Some(at));
        }
        self.missing.insert(id.to_string());
        self.remove_session(id);
    }

    /// The session was marked deleted after a sync that started at epoch `started` (`deletedAt > started`).
    pub fn deleted_since(&self, id: &str, started: u64) -> bool {
        self.deleted_at.get(id).copied().unwrap_or(0) > started
    }

    /// `session.missing`.
    pub fn is_missing(&self, id: &str) -> bool {
        self.missing.contains(id)
    }

    pub fn remember(&mut self, info: SessionInfo) {
        let id = info.id.clone();
        self.clear_deleted(&id);
        self.sessions.insert(id.clone(), info);
        self.loaded.insert(format!("session:{id}"));
        self.register(&id);
    }

    pub fn remove_session(&mut self, id: &str) {
        self.remove_job_tree(id);
        for item in self.pending.get(id).cloned().unwrap_or_default() {
            self.outbox.remove(&item.id);
        }
        self.sessions.remove(id);
        self.active.remove(id);
        self.messages.remove(id);
        self.message_cursor.remove(id);
        self.forget_reads(id);
        self.pending.remove(id);
        self.permissions.remove(id);
        self.forms.remove(id);
        self.loaded.retain(|k| !k.ends_with(&format!(":{id}")));
        let mut empty = Vec::new();
        for (root, fam) in self.family.iter_mut() {
            fam.retain(|x| x != id);
            if fam.is_empty() {
                empty.push(root.clone());
            }
        }
        for r in empty {
            self.family.remove(&r);
        }
    }

    // ---- background jobs (`data.job`) -------------------------------------------------------------

    /// `withinTree`: whether a session is the ancestor or one of its descendants, by the parents in loaded session
    /// info.
    fn within_tree(&self, session: &str, ancestor: &str) -> bool {
        let mut seen = HashSet::new();
        let mut current = Some(session.to_string());
        while let Some(c) = current {
            if c == ancestor {
                return true;
            }
            if !seen.insert(c.clone()) {
                return false;
            }
            current = self.sessions.get(&c).and_then(|s| s.parent_id.clone());
        }
        false
    }

    /// `jobWithin`: a subagent job's session is the parent of the child it runs, so either can place it in a tree.
    fn job_within(&self, job: &JobInfo, ancestor: &str) -> bool {
        self.within_tree(&job.session_id, ancestor)
            || (job.kind == "subagent" && job.child_session_id.as_deref().is_some_and(|c| self.within_tree(c, ancestor)))
    }

    /// `data.job.list(sessionID)`: running jobs owned by the session or any session below it: a synced tree's listed
    /// members, plus jobs whose owner loaded session info places below it.
    pub fn jobs_for(&self, session: &str) -> Vec<&JobInfo> {
        let members = self.job_tree.get(session);
        self.jobs.iter().filter(|j| members.is_some_and(|m| m.contains(&j.id)) || self.job_within(j, session)).collect()
    }

    /// Start `data.job.sync(rootID)` unless the tree is listed already or its list is in flight (which it joins).
    /// `true`: the caller requests the list and hands the answer to [`Store::apply_job_list`].
    pub fn job_sync_start(&mut self, root: &str) -> bool {
        if self.job_updates.contains_key(root) || self.loaded.contains(&format!("job:{root}")) {
            return false;
        }
        self.job_updates.insert(root.to_string(), vec![]);
        true
    }

    /// `data.job.invalidate(rootID)`: the next sync lists again (after the one in flight, if any).
    pub fn job_invalidate(&mut self, root: &str) {
        self.loaded.remove(&format!("job:{root}"));
        if self.job_updates.contains_key(root) {
            self.job_stale.insert(root.to_string());
        }
    }

    /// The answer to a tree's job list (`None`: the request failed). Events that arrived meanwhile win over it.
    /// `true`: the tree was invalidated while the list was in flight, so it lists again.
    pub fn apply_job_list(&mut self, root: &str, list: Option<Vec<JobInfo>>) -> bool {
        // A tree forgotten meanwhile (its session was deleted) drops the answer.
        let Some(updates) = self.job_updates.remove(root) else { return false };
        let stale = self.job_stale.remove(root);
        let Some(list) = list else { return stale };
        let listed: HashSet<String> = list.iter().map(|j| j.id.clone()).collect();
        let mut next: Vec<JobInfo> = list;
        for (id, info) in updates {
            match info {
                None => next.retain(|j| j.id != id),
                Some(info) => {
                    if listed.contains(&id) || self.job_within(&info, root) {
                        match next.iter_mut().find(|j| j.id == id) {
                            Some(j) => *j = info,
                            None => next.push(info),
                        }
                    }
                }
            }
        }
        let previous = self.job_tree.get(root).cloned().unwrap_or_default();
        let keep: HashSet<&str> = next.iter().map(|j| j.id.as_str()).collect();
        let drop: HashSet<String> = self
            .jobs
            .iter()
            .filter(|j| !keep.contains(j.id.as_str()) && (previous.contains(&j.id) || self.job_within(j, root)))
            .map(|j| j.id.clone())
            .collect();
        self.jobs.retain(|j| !drop.contains(&j.id));
        let members: HashSet<String> = next.iter().map(|j| j.id.clone()).collect();
        for job in next {
            match self.jobs.iter_mut().find(|j| j.id == job.id) {
                Some(j) => *j = job,
                None => self.jobs.push(job),
            }
        }
        self.job_tree.insert(root.to_string(), members);
        if !stale {
            self.loaded.insert(format!("job:{root}"));
        }
        stale
    }

    /// `experimental.job.updated`: a running job joins the trees it is within; a settled one leaves the store.
    fn apply_job(&mut self, info: JobInfo) {
        let running = info.status == "running";
        for updates in self.job_updates.values_mut() {
            let value = running.then(|| info.clone());
            match updates.iter_mut().find(|(id, _)| *id == info.id) {
                Some(entry) => entry.1 = value,
                None => updates.push((info.id.clone(), value)),
            }
        }
        if !running {
            if !self.jobs.iter().any(|j| j.id == info.id) {
                return;
            }
            self.jobs.retain(|j| j.id != info.id);
            for members in self.job_tree.values_mut() {
                members.remove(&info.id);
            }
            return;
        }
        let roots: Vec<String> = self.job_tree.keys().filter(|root| self.job_within(&info, root)).cloned().collect();
        for root in roots {
            self.job_tree.get_mut(&root).map(|m| m.insert(info.id.clone()));
        }
        match self.jobs.iter_mut().find(|j| j.id == info.id) {
            Some(j) => *j = info,
            None => self.jobs.push(info),
        }
    }

    /// `removeJobTree`: a deleted root forgets its tree and the jobs listed for it.
    fn remove_job_tree(&mut self, root: &str) {
        self.job_updates.remove(root);
        self.job_stale.remove(root);
        self.loaded.remove(&format!("job:{root}"));
        let Some(members) = self.job_tree.remove(root) else { return };
        self.jobs.retain(|j| !members.contains(&j.id));
    }

    /// Clear heavy cached data for a session (retention eviction).
    pub fn evict(&mut self, id: &str) {
        let keep_pending: Vec<InboxItem> =
            self.pending.get(id).map(|p| p.iter().filter(|i| self.outbox.contains(&i.id)).cloned().collect()).unwrap_or_default();
        let keep_msgs: Vec<Message> =
            self.messages.get(id).map(|p| p.iter().filter(|i| self.outbox.contains(&i.id)).cloned().collect()).unwrap_or_default();
        self.messages.remove(id);
        self.message_cursor.remove(id);
        self.pending.remove(id);
        self.forget_reads(id);
        self.loaded.remove(&format!("session.message:{id}"));
        self.loaded.remove(&format!("session.pending:{id}"));
        if !keep_msgs.is_empty() {
            self.messages.insert(id.to_string(), keep_msgs);
        }
        if !keep_pending.is_empty() {
            self.pending.insert(id.to_string(), keep_pending);
        }
    }

    // ---- message helpers ---------------------------------------------------

    fn msgs(&mut self, sid: &str) -> &mut Vec<Message> {
        self.messages.entry(sid.to_string()).or_default()
    }

    fn insert_message(&mut self, sid: &str, m: Message) {
        let list = self.msgs(sid);
        if list.iter().any(|x| x.id == m.id) {
            return;
        }
        list.push(m);
    }

    /// Edit an assistant message; whether it was found.
    fn edit_assistant(&mut self, sid: &str, mid: &str, f: impl FnOnce(&mut Message)) -> bool {
        if let Some(list) = self.messages.get_mut(sid)
            && let Some(m) = list.iter_mut().rev().find(|m| m.id == mid)
            && m.kind == "assistant"
        {
            f(m);
            m.touch();
            return true;
        }
        false
    }

    fn edit_tool(&mut self, sid: &str, mid: &str, tid: &str, f: impl FnOnce(&mut ToolPart)) {
        self.edit_assistant(sid, mid, |m| {
            if let Some(Content::Tool(t)) =
                m.content.iter_mut().rev().find(|c| matches!(c, Content::Tool(t) if t.id == tid))
            {
                f(t);
            }
        });
    }

    fn edit_text(&mut self, sid: &str, mid: &str, f: impl FnOnce(&mut String)) {
        self.edit_assistant(sid, mid, |m| {
            if let Some(Content::Text { text, .. }) = m.content.iter_mut().rev().find(|c| matches!(c, Content::Text { .. })) {
                f(text);
            }
        });
    }

    fn edit_reasoning(&mut self, sid: &str, mid: &str, f: impl FnOnce(&mut String, &mut Option<Value>, &mut Option<PartTime>)) {
        self.edit_assistant(sid, mid, |m| {
            if let Some(Content::Reasoning { text, native, time }) = m.content.iter_mut().rev().find(|c| {
                matches!(c, Content::Reasoning { time, .. } if time.as_ref().and_then(|t| t.completed).is_none())
            }) {
                f(text, native, time);
            }
        });
    }

    fn active_assistant(list: &mut [Message]) -> Option<&mut Message> {
        list.iter_mut().rev().find(|m| m.kind == "assistant" && m.time.completed.is_none())
    }

    /// `latestAssistant`: the last assistant message, completed or not.
    fn latest_assistant(list: &mut [Message]) -> Option<&mut Message> {
        list.iter_mut().rev().find(|m| m.kind == "assistant")
    }

    fn remove_pending(&mut self, sid: &str, inbox: &str) {
        if let Some(p) = self.pending.get_mut(sid) {
            p.retain(|i| i.id != inbox);
        }
    }

    pub fn pending_has_input(&self, sid: &str, inbox: &str) -> bool {
        self.pending.get(sid).is_some_and(|p| p.iter().any(|i| i.id == inbox && i.kind != "compaction"))
    }

    fn materialize(&mut self, item: &InboxItem) {
        if item.kind != "user" && item.kind != "synthetic" {
            return;
        }
        let mut obj = item.payload.as_object().cloned().unwrap_or_default();
        obj.insert("id".into(), json!(item.id));
        obj.insert("type".into(), json!(item.kind));
        obj.insert("time".into(), json!({ "created": item.time.created }));
        let Some(row) = Message::from_value(Value::Object(obj)) else { return };
        let list = self.msgs(&item.session_id);
        match list.iter().position(|m| m.id == row.id) {
            Some(i) => list[i] = row,
            None => list.push(row),
        }
    }

    /// Upsert an admitted inbox item into pending and the transcript.
    pub fn admit_local(&mut self, item: InboxItem) {
        let p = self.pending.entry(item.session_id.clone()).or_default();
        match p.iter().position(|e| e.id == item.id) {
            Some(i) => p[i] = item.clone(),
            None => p.push(item.clone()),
        }
        if item.kind == "compaction" {
            return;
        }
        self.materialize(&item);
    }

    /// Remove an inbox item from pending and the visible transcript.
    pub fn retract_local(&mut self, sid: &str, inbox: &str) {
        self.remove_pending(sid, inbox);
        if let Some(list) = self.messages.get_mut(sid) {
            list.retain(|m| m.id != inbox);
        }
    }

    /// `pending.status`: where a pending user prompt stands.
    pub fn pending_status(&self, sid: &str, inbox: &str) -> Option<&'static str> {
        let pending = self.pending.get(sid)?;
        let item = pending.iter().find(|e| e.id == inbox && e.kind == "user")?;
        if item.delivery == "queue" {
            return Some("queued");
        }
        let messages = self.messages(sid);
        let boundary = messages.iter().rposition(|m| m.kind == "idle");
        if !self.is_running(sid) {
            return Some(match boundary {
                Some(b) if item.time.created <= messages[b].time.created => "stranded",
                _ => "starting",
            });
        }
        let start = boundary.map(|b| b + 1).unwrap_or(0);
        let steering = messages[start..]
            .iter()
            .any(|m| m.kind == "user" && !pending.iter().any(|o| o.id == m.id));
        Some(if steering { "steering" } else { "starting" })
    }

    // ---- read results ------------------------------------------------------

    /// The session's input IDs (`session.input.list`): pending user and synthetic items; compactions are control
    /// items.
    fn input_ids(&self, sid: &str) -> HashSet<String> {
        self.pending.get(sid).map(|p| p.iter().filter(|i| i.kind != "compaction").map(|i| i.id.clone()).collect()).unwrap_or_default()
    }

    /// The loaded messages that are where the server has them, oldest first (`history` in `message.sync`). An input's
    /// row sits where it was admitted until its delivery moves it, so it is not history.
    pub fn history(&self, sid: &str) -> Vec<&Message> {
        if !self.anchored.contains(sid) {
            return Vec::new();
        }
        let inputs = self.input_ids(sid);
        let stranded = self.stranded.get(sid);
        self.messages(sid)
            .iter()
            .filter(|m| !self.outbox.contains(&m.id) && !inputs.contains(&m.id) && !stranded.is_some_and(|s| s.contains(&m.id)))
            .collect()
    }

    /// What a re-read of the newest page needs to know about the loaded history: its IDs oldest first, each with
    /// whether it is [`unsettled`].
    pub fn history_snapshot(&self, sid: &str) -> Vec<(String, bool)> {
        self.history(sid).into_iter().map(|m| (m.id.clone(), reread::unsettled(m))).collect()
    }

    /// A newest-first page read from the start of the transcript, with no kept messages to refresh.
    pub fn apply_messages(&mut self, sid: &str, fetched: Vec<Message>, next: Option<String>) {
        self.apply_read(sid, fetched, Vec::new(), next);
    }

    /// `message.sync`'s publish: `fetched` newest first (the newest page and any older pages that bridged it to the
    /// loaded history), `refreshed` the kept messages read again, `next` the cursor past the oldest page. The loaded
    /// history stays when the fetched messages start inside it: the messages before that point cannot have been
    /// removed, since a revert removes from its boundary to the end. Kept pages keep the cursor to the page before
    /// them.
    pub fn apply_read(&mut self, sid: &str, mut fetched: Vec<Message>, refreshed: Vec<Message>, next: Option<String>) {
        fetched.reverse();
        let ids: HashSet<String> = fetched.iter().map(|m| m.id.clone()).collect();
        let admitted: HashSet<String> = self
            .pending
            .get(sid)
            .map(|p| p.iter().filter(|i| i.kind == "user" || i.kind == "synthetic").map(|i| i.id.clone()).collect())
            .unwrap_or_default();
        let local: Vec<Message> = self
            .messages(sid)
            .iter()
            .filter(|m| !ids.contains(&m.id) && (self.outbox.contains(&m.id) || admitted.contains(&m.id)))
            .cloned()
            .collect();
        let kept: Option<Vec<Message>> = {
            let history = self.history(sid);
            reread::before(&history, fetched.first().map(|m| m.id.as_str())).map(|kept| {
                // (A server lists each message once; a kept row the read also lists is not doubled.)
                kept.iter()
                    .filter(|m| !ids.contains(&m.id))
                    .map(|m| refreshed.iter().find(|r| r.id == m.id).cloned().unwrap_or_else(|| (*m).clone()))
                    .collect()
            })
        };
        // 2.2.7 (#61679): the transcript only holds delivered input, so a pending row it contains missed its
        // `inbox.delivered` event (and maybe its enqueued echo) while the event stream was down.
        for id in admitted.iter().filter(|id| ids.contains(*id)) {
            self.outbox.remove(id);
            self.remove_pending(sid, id);
        }
        self.anchored.insert(sid.to_string());
        self.stranded.remove(sid);
        let keep_cursor = kept.is_some();
        let mut messages = kept.unwrap_or_default();
        messages.extend(fetched);
        messages.extend(local);
        // A reload can replace a part whose stream this client was following with the server's read (2.4.5).
        let read: HashSet<&str> = messages.iter().map(|m| m.id.as_str()).collect();
        self.streaming.retain(|key| !read.contains(key.split(':').next().unwrap_or("")));
        self.messages.insert(sid.to_string(), messages);
        if !keep_cursor {
            self.message_cursor.insert(sid.to_string(), next);
            // A newer read replaced the transcript an older page in flight continues, so that page no longer adjoins it.
            self.paging.remove(sid);
        }
        self.loaded.insert(format!("session.message:{sid}"));
    }

    /// `loadMore`'s cursor: the cursor to the page before the transcript, taken while that page is read (`None` when
    /// none is left or one is already in flight).
    /// `data.session.message.more`: an older page is left to read, or one is being read.
    pub fn has_older(&self, sid: &str) -> bool {
        self.message_cursor.get(sid).is_some_and(|c| c.is_some()) || self.paging.contains_key(sid)
    }

    pub fn take_older_cursor(&mut self, sid: &str) -> Option<String> {
        let cursor = self.message_cursor.get_mut(sid)?.take()?;
        self.paging.insert(sid.to_string(), cursor.clone());
        Some(cursor)
    }

    /// A page read from `from` failed: its cursor is read again next time, unless a newer read replaced the transcript.
    pub fn restore_older_cursor(&mut self, sid: &str, from: &str) {
        if self.paging.get(sid).map(String::as_str) == Some(from) {
            self.paging.remove(sid);
            self.message_cursor.insert(sid.to_string(), Some(from.to_string()));
        }
    }

    /// `loadMore`'s publish of the page read from `from` (a cursor [`Store::take_older_cursor`] gave). A page whose
    /// transcript a newer read replaced no longer adjoins it and is dropped.
    pub fn prepend_page(&mut self, sid: &str, from: &str, older: Vec<Message>, next: Option<String>) {
        if self.paging.get(sid).map(String::as_str) != Some(from) {
            return;
        }
        self.paging.remove(sid);
        self.prepend_messages(sid, older, next);
    }

    /// Prepend an older page of messages (`loadMore`).
    pub fn prepend_messages(&mut self, sid: &str, mut older: Vec<Message>, next: Option<String>) {
        older.reverse();
        let existing = self.messages.remove(sid).unwrap_or_default();
        let ids: HashSet<String> = existing.iter().map(|m| m.id.clone()).collect();
        older.retain(|m| !ids.contains(&m.id));
        older.extend(existing);
        self.messages.insert(sid.to_string(), older);
        self.message_cursor.insert(sid.to_string(), next);
    }

    /// A session's transcript reads are forgotten (eviction, deletion); an older page in flight no longer adjoins.
    fn forget_reads(&mut self, sid: &str) {
        self.anchored.remove(sid);
        self.stranded.remove(sid);
        self.paging.remove(sid);
    }

    pub fn apply_pending(&mut self, sid: &str, snapshot: Vec<InboxItem>) {
        for i in &snapshot {
            self.outbox.remove(&i.id);
        }
        let inflight: Vec<InboxItem> = self
            .pending
            .get(sid)
            .map(|p| p.iter().filter(|i| self.outbox.contains(&i.id)).cloned().collect())
            .unwrap_or_default();
        let mut merged = snapshot;
        merged.extend(inflight);
        let listed: HashSet<&str> = merged.iter().map(|i| i.id.as_str()).collect();
        let dropped: Vec<String> = self.input_ids(sid).into_iter().filter(|id| !listed.contains(id.as_str())).collect();
        if !dropped.is_empty() {
            self.stranded.entry(sid.to_string()).or_default().extend(dropped);
        }
        self.pending.insert(sid.to_string(), merged.clone());
        for item in merged {
            self.materialize(&item);
        }
        self.loaded.insert(format!("session.pending:{sid}"));
    }

    pub fn apply_active(&mut self, active: &Value) {
        self.active.clear();
        if let Some(o) = active.as_object() {
            for k in o.keys() {
                self.active.insert(k.clone(), true);
            }
        }
    }

    // ---- events ------------------------------------------------------------

    /// Apply one server event. Returns follow-up reads.
    pub fn apply(&mut self, ev: &Event) -> Vec<Effect> {
        self.generation += 1;
        let mut fx = Vec::new();
        let sid = ev.session_id().unwrap_or("").to_string();
        let d = &ev.data;
        let s = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        match ev.kind.as_str() {
            "server.connected" => {
                fx.push(Effect::ActiveSync);
                fx.push(Effect::LocationSync);
                fx.push(Effect::Catalog(self.directory.clone(), Catalog::Vcs));
                // Synced job trees list again, pruning jobs that settled while away.
                let mut roots: Vec<String> = self.job_tree.keys().cloned().collect();
                roots.sort();
                for root in roots {
                    self.job_invalidate(&root);
                    if self.job_sync_start(&root) {
                        fx.push(Effect::JobSync(root));
                    }
                }
            }
            "experimental.job.updated" => {
                if let Some(info) = d.get("info").and_then(|i| serde_json::from_value::<JobInfo>(i.clone()).ok()) {
                    self.apply_job(info);
                }
            }
            "session.created" => {
                self.clear_deleted(&sid);
                self.outbox.remove(&sid);
                fx.push(Effect::SessionSync(sid.clone()));
                self.loaded.insert(format!("session.pending:{sid}"));
                self.loaded.insert(format!("session.message:{sid}"));
                self.anchored.insert(sid.clone());
            }
            "session.deleted" => self.mark_deleted(&sid),
            // Session archiving (2.1): only the archive time changes.
            "session.archived" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.time.archived = Some(ev.created);
                }
            }
            "session.unarchived" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.time.archived = None;
                }
            }
            "session.usage.updated" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.cost = d.get("cost").and_then(|v| v.as_f64()).unwrap_or(info.cost);
                    if let Some(t) = d.get("tokens").and_then(|t| serde_json::from_value(t.clone()).ok()) {
                        info.tokens = t;
                    }
                }
            }
            "session.agent.selected" => {
                let previous = self.sessions.get(&sid).and_then(|s| s.agent.clone());
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.agent = Some(s("agent"));
                }
                let m = Message {
                    id: ev.message_id(),
                    kind: "agent-switched".into(),
                    agent: Some(s("agent")),
                    previous: previous.map(Value::String),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.model.selected" => {
                let model: Option<ModelRef> = d.get("model").and_then(|m| serde_json::from_value(m.clone()).ok());
                // The model it switched from: the event's `previous`, else the session's model so far.
                let previous = d.get("previous").filter(|p| !p.is_null()).cloned().or_else(|| self.sessions.get(&sid).and_then(|s| s.model.as_ref()).map(|m| json!(m)));
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.model = model.clone();
                }
                if !self.messages.contains_key(&sid) {
                    return fx;
                }
                let m = Message {
                    id: ev.message_id(),
                    kind: "model-switched".into(),
                    model,
                    previous,
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
                fx.push(Effect::MessageGet(sid.clone(), ev.message_id()));
            }
            "session.renamed" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.title = Some(s("title"));
                } else {
                    fx.push(Effect::SessionSync(sid.clone()));
                }
            }
            "session.permissions" => {}
            "session.moved" => {
                if let Some(current) = self.sessions.get(&sid).cloned() {
                    let location: LocationRef = d.get("location").and_then(|l| serde_json::from_value(l.clone()).ok()).unwrap_or_default();
                    let previous = json!({
                        "location": current.location,
                        "projectID": current.project_id,
                        "subpath": current.subpath,
                    });
                    let info = self.sessions.get_mut(&sid).unwrap();
                    info.location = location.clone();
                    info.project_id = d.get("projectID").and_then(|p| p.as_str()).unwrap_or("").to_string();
                    info.subpath = d.get("subpath").and_then(|p| p.as_str()).map(|s| s.to_string());
                    let m = Message {
                        id: ev.message_id(),
                        kind: "location-switched".into(),
                        location: Some(location),
                        previous: Some(previous),
                        time: MessageTime { created: ev.created, ..Default::default() },
                        ..Default::default()
                    };
                    self.insert_message(&sid, m);
                }
            }
            "session.inbox.delivered" => {
                let inbox = s("inboxID");
                let admitted = self.pending_has_input(&sid, &inbox);
                self.remove_pending(&sid, &inbox);
                if admitted && let Some(list) = self.messages.get_mut(&sid) && let Some(pos) = list.iter().position(|m| m.id == inbox) {
                    let mut m = list.remove(pos);
                    m.time.created = ev.created;
                    m.touch();
                    list.push(m);
                }
            }
            "session.inbox.delivery.changed" => {
                let inbox = s("inboxID");
                let delivery = s("delivery");
                if let Some(p) = self.pending.get_mut(&sid)
                    && let Some(i) = p.iter_mut().find(|i| i.id == inbox)
                {
                    i.delivery = delivery;
                }
            }
            "session.inbox.cancelled" => {
                let inbox = s("inboxID");
                self.retract_local(&sid, &inbox);
            }
            "session.inbox.enqueued" => {
                let inbox = s("inboxID");
                self.outbox.remove(&inbox);
                let item_v = d.get("item").cloned().unwrap_or(Value::Null);
                let item = InboxItem {
                    id: inbox,
                    session_id: sid.clone(),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    kind: item_v.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    payload: item_v.get("payload").cloned().unwrap_or(json!({})),
                    delivery: item_v.get("delivery").and_then(|v| v.as_str()).unwrap_or("steer").to_string(),
                };
                if item.kind == "compaction" {
                    // Retire speculative compaction rows that coalesced to another id.
                    let speculative: Vec<String> = self
                        .pending
                        .get(&sid)
                        .map(|p| p.iter().filter(|i| i.kind == "compaction" && i.id != item.id && self.outbox.contains(&i.id)).map(|i| i.id.clone()).collect())
                        .unwrap_or_default();
                    for id in speculative {
                        self.outbox.remove(&id);
                        self.remove_pending(&sid, &id);
                    }
                }
                self.admit_local(item);
            }
            "session.instructions.updated" => {
                let Some(text) = d.get("text").and_then(|t| t.as_str()) else { return fx };
                let keys: Vec<String> = d.get("delta").and_then(|v| v.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
                let m = Message {
                    id: ev.message_id(),
                    kind: "system".into(),
                    text: Some(text.to_string()),
                    description: Some(format!("Instructions updated: {}", keys.join(", "))),
                    metadata: ev.metadata.clone(),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.synthetic" => {
                let m = Message {
                    id: ev.message_id(),
                    kind: "synthetic".into(),
                    text: Some(s("text")),
                    description: d.get("description").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    metadata: d.get("metadata").cloned(),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.skill.activated" => {
                let m = Message {
                    id: ev.message_id(),
                    kind: "skill".into(),
                    skill: Some(s("id")),
                    name: Some(s("name")),
                    text: Some(s("text")),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.shell.started" => {
                let shell = d.get("shell").cloned().unwrap_or(Value::Null);
                let background = shell.pointer("/metadata/background") == Some(&Value::Bool(true));
                let mut metadata = ev.metadata.clone();
                if background {
                    let mut o = metadata.and_then(|m| m.as_object().cloned()).unwrap_or_default();
                    o.insert("background".into(), Value::Bool(true));
                    metadata = Some(Value::Object(o));
                }
                let m = Message {
                    id: ev.message_id(),
                    kind: "shell".into(),
                    shell_id: shell.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    command: shell.get("command").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    status: shell.get("status").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    exit: shell.get("exit").and_then(|v| v.as_i64()),
                    metadata,
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.shell.ended" => {
                let shell = d.get("shell").cloned().unwrap_or(Value::Null);
                let shell_id = shell.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if let Some(list) = self.messages.get_mut(&sid)
                    && let Some(m) = list.iter_mut().rev().find(|m| m.kind == "shell" && m.shell_id.as_deref() == Some(&shell_id))
                {
                    m.status = shell.get("status").and_then(|v| v.as_str()).map(|s| s.to_string());
                    m.exit = shell.get("exit").and_then(|v| v.as_i64());
                    m.output = d.get("output").and_then(|o| serde_json::from_value(o.clone()).ok());
                    m.time.completed = Some(ev.created);
                    m.touch();
                }
            }
            "session.step.started" => {
                let mid = s("assistantMessageID");
                let agent = s("agent");
                let model: Option<ModelRef> = d.get("model").and_then(|m| serde_json::from_value(m.clone()).ok());
                let started = d.get("started").and_then(|v| v.as_i64()).unwrap_or(ev.created);
                let list = self.msgs(&sid);
                if let Some(existing) = list.iter_mut().find(|m| m.id == mid && m.kind == "assistant") {
                    existing.agent = Some(agent);
                    existing.model = model;
                    existing.retry = None;
                    existing.error = None;
                    existing.finish = None;
                    existing.time.created = started;
                    existing.time.first_token = None;
                    existing.time.streamed = None;
                    existing.time.completed = None;
                    existing.touch();
                    return fx;
                }
                if let Some(cur) = Self::active_assistant(list) {
                    cur.time.completed = Some(ev.created);
                    cur.touch();
                }
                // A failed stream can leave retry state on an assistant that already completed (2.4.5, #68113).
                if let Some(latest) = Self::latest_assistant(list)
                    && latest.retry.take().is_some()
                {
                    latest.touch();
                }
                if !list.iter().any(|m| m.id == mid) {
                    list.push(Message {
                        id: mid,
                        kind: "assistant".into(),
                        agent: Some(agent),
                        model,
                        metadata: ev.metadata.clone(),
                        time: MessageTime { created: started, ..Default::default() },
                        ..Default::default()
                    });
                }
            }
            "session.step.first-token" => {
                let c = ev.created;
                self.edit_assistant(&sid, &s("assistantMessageID"), |m| m.time.first_token = Some(c));
            }
            "session.step.streamed" => {
                let c = ev.created;
                self.edit_assistant(&sid, &s("assistantMessageID"), |m| m.time.streamed = Some(c));
            }
            "session.step.ended" => {
                let c = ev.created;
                let d2 = d.clone();
                self.edit_assistant(&sid, &s("assistantMessageID"), move |m| {
                    m.time.completed = Some(c);
                    m.finish = d2.get("finish").and_then(|v| v.as_str()).map(|s| s.to_string());
                    m.cost = d2.get("cost").and_then(|v| v.as_f64());
                    m.tokens = d2.get("tokens").and_then(|t| serde_json::from_value(t.clone()).ok());
                });
            }
            "session.step.failed" => {
                // A budget refusal means the cached usage limits are out of date, which is what the refusal sends people to.
                if let Some(loc) = &ev.location
                    && matches!(d.pointer("/error/type").and_then(|t| t.as_str()), Some("provider.budget-limit" | "provider.model-budget-limit"))
                {
                    self.refresh_catalog(&mut fx, &loc.directory, Catalog::UsageLimits);
                }
                let c = ev.created;
                let d2 = d.clone();
                self.edit_assistant(&sid, &s("assistantMessageID"), move |m| {
                    m.time.completed = Some(c);
                    m.finish = Some(d2.get("finish").and_then(|v| v.as_str()).unwrap_or("error").to_string());
                    m.error = d2.get("error").and_then(|e| serde_json::from_value(e.clone()).ok());
                    m.retry = None;
                    if let (Some(cost), Some(tokens)) = (d2.get("cost").and_then(|v| v.as_f64()), d2.get("tokens")) {
                        m.cost = Some(cost);
                        m.tokens = serde_json::from_value(tokens.clone()).ok();
                    }
                });
            }
            "session.text.started" => {
                let mid = s("assistantMessageID");
                let key = stream_key(&mid, "text", d);
                if self.edit_assistant(&sid, &mid, |m| m.content.push(Content::Text { text: String::new(), native: None })) {
                    self.streaming.insert(key);
                }
            }
            "session.text.delta" => {
                let delta = s("delta");
                let mid = s("assistantMessageID");
                let followed = self.streaming.contains(&stream_key(&mid, "text", d));
                self.edit_text(&sid, &mid, |t| {
                    if followed || !t.is_empty() {
                        t.push_str(&delta)
                    }
                });
            }
            "session.text.ended" => {
                let text = s("text");
                let mid = s("assistantMessageID");
                self.streaming.remove(&stream_key(&mid, "text", d));
                self.edit_text(&sid, &mid, |t| *t = text);
            }
            "session.tool.input.started" => {
                let (id, name, c) = (s("id"), s("name"), ev.created);
                self.edit_assistant(&sid, &s("assistantMessageID"), |m| {
                    m.content.push(Content::Tool(ToolPart {
                        id,
                        name,
                        executed: None,
                        state: ToolState { status: "streaming".into(), input: Value::String(String::new()), ..Default::default() },
                        time: ToolTime { created: c, ..Default::default() },
                    }))
                });
            }
            "session.tool.input.delta" => {
                let delta = s("delta");
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), |t| {
                    if t.state.status == "streaming" {
                        match &mut t.state.input {
                            Value::String(cur) => cur.push_str(&delta),
                            other => *other = Value::String(delta),
                        }
                    }
                });
            }
            "session.tool.input.ended" => {
                let text = s("text");
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), |t| {
                    if t.state.status == "streaming" {
                        t.state.input = Value::String(text);
                    }
                });
            }
            "session.tool.called" => {
                let c = ev.created;
                let input = d.get("input").cloned().unwrap_or(json!({}));
                let executed = d.get("executed").and_then(|v| v.as_bool());
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), move |t| {
                    t.time.ran = Some(c);
                    t.executed = executed;
                    t.state = ToolState { status: "running".into(), input, metadata: Some(json!({})), ..Default::default() };
                });
            }
            "session.tool.progress" => {
                let meta = d.get("metadata").cloned();
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), move |t| {
                    if t.state.status == "running" {
                        t.state.metadata = meta;
                    }
                });
            }
            "session.tool.success" => {
                let c = ev.created;
                let d2 = d.clone();
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), move |t| {
                    if t.state.status != "running" {
                        return;
                    }
                    t.state = ToolState {
                        status: "completed".into(),
                        input: t.state.input.clone(),
                        metadata: d2.get("metadata").cloned(),
                        content: d2.get("content").and_then(|c| serde_json::from_value(c.clone()).ok()),
                        error: None,
                    };
                    let executed = d2.get("executed").and_then(|v| v.as_bool()).unwrap_or(false);
                    t.executed = Some(executed || t.executed == Some(true));
                    t.time.completed = Some(c);
                });
            }
            "session.tool.failed" => {
                let c = ev.created;
                let d2 = d.clone();
                self.edit_tool(&sid, &s("assistantMessageID"), &s("id"), move |t| {
                    if t.state.status != "streaming" && t.state.status != "running" {
                        return;
                    }
                    let input = if t.state.input.is_string() { json!({}) } else { t.state.input.clone() };
                    t.state = ToolState {
                        status: "error".into(),
                        input,
                        metadata: d2.get("metadata").cloned(),
                        content: d2.get("content").and_then(|c| serde_json::from_value(c.clone()).ok()),
                        error: d2.get("error").and_then(|e| serde_json::from_value(e.clone()).ok()),
                    };
                    let executed = d2.get("executed").and_then(|v| v.as_bool()).unwrap_or(false);
                    t.executed = Some(executed || t.executed == Some(true));
                    t.time.completed = Some(c);
                });
            }
            "session.reasoning.started" => {
                let c = ev.created;
                let native = d.get("native").cloned();
                let mid = s("assistantMessageID");
                let key = stream_key(&mid, "reasoning", d);
                let edited = self.edit_assistant(&sid, &mid, move |m| {
                    m.content.push(Content::Reasoning {
                        text: String::new(),
                        native,
                        time: Some(PartTime { created: c, completed: None }),
                    })
                });
                if edited {
                    self.streaming.insert(key);
                }
            }
            "session.reasoning.delta" => {
                let delta = s("delta");
                let mid = s("assistantMessageID");
                let followed = self.streaming.contains(&stream_key(&mid, "reasoning", d));
                self.edit_reasoning(&sid, &mid, |t, _, _| {
                    if followed || !t.is_empty() {
                        t.push_str(&delta)
                    }
                });
            }
            "session.reasoning.ended" => {
                let (text, c) = (s("text"), ev.created);
                let n = d.get("native").cloned();
                let mid = s("assistantMessageID");
                self.streaming.remove(&stream_key(&mid, "reasoning", d));
                self.edit_reasoning(&sid, &mid, move |t, native, time| {
                    *t = text;
                    let created = time.as_ref().map(|t| t.created).unwrap_or(c);
                    *time = Some(PartTime { created, completed: Some(c) });
                    if n.is_some() {
                        *native = n;
                    }
                });
            }
            "session.retry.scheduled" => {
                let r = Retry {
                    attempt: d.get("attempt").and_then(|v| v.as_i64()).unwrap_or(0),
                    at: d.get("at").and_then(|v| v.as_i64()).unwrap_or(0),
                    error: d.get("error").and_then(|e| serde_json::from_value(e.clone()).ok()).unwrap_or_default(),
                };
                self.edit_assistant(&sid, &s("assistantMessageID"), move |m| m.retry = Some(r));
            }
            "session.execution.started" => {
                self.active.insert(sid.clone(), true);
            }
            "session.compaction.started" => {
                let input = d.get("inputID").and_then(|v| v.as_str()).map(|s| s.to_string());
                if let Some(i) = &input {
                    self.remove_pending(&sid, i);
                }
                let m = Message {
                    id: input.unwrap_or_else(|| ev.message_id()),
                    kind: "compaction".into(),
                    status: Some("running".into()),
                    reason: d.get("reason").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    summary: Some(String::new()),
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
            }
            "session.execution.succeeded" | "session.execution.failed" | "session.execution.interrupted" => {
                self.active.insert(sid.clone(), false);
                if let Some(list) = self.messages.get_mut(&sid)
                    && let Some(latest) = Self::latest_assistant(list)
                    && latest.retry.take().is_some()
                {
                    latest.touch();
                }
                if ev.kind == "session.execution.interrupted" && s("reason") == "shutdown" {
                    return fx;
                }
                let outcome = match ev.kind.as_str() {
                    "session.execution.succeeded" => "succeeded",
                    "session.execution.failed" => "failed",
                    _ => "interrupted",
                };
                let m = Message {
                    id: ev.message_id(),
                    kind: "idle".into(),
                    outcome: Some(outcome.into()),
                    error: if outcome == "failed" { d.get("error").and_then(|e| serde_json::from_value(e.clone()).ok()) } else { None },
                    time: MessageTime { created: ev.created, ..Default::default() },
                    ..Default::default()
                };
                self.insert_message(&sid, m);
                let stuck = self.messages(&sid).iter().any(|m| {
                    m.kind == "assistant"
                        && m.content.iter().any(|c| matches!(c, Content::Tool(t) if t.state.status == "streaming" || t.state.status == "running"))
                });
                if stuck {
                    fx.push(Effect::MessagesSync(sid.clone()));
                }
                if self.sessions.contains_key(&sid) {
                    fx.push(Effect::SessionSync(sid.clone()));
                }
            }
            "session.viewed" => {
                if self.sessions.contains_key(&sid) {
                    fx.push(Effect::SessionSync(sid.clone()));
                }
            }
            "session.revert.staged" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.revert = d.get("revert").and_then(|r| serde_json::from_value(r.clone()).ok());
                }
            }
            "session.revert.cleared" => {
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.revert = None;
                }
            }
            "session.revert.committed" => {
                let to = s("to");
                if let Some(info) = self.sessions.get_mut(&sid) {
                    info.revert = None;
                }
                // The projector also deletes inbox items enqueued at or after the boundary without a cancel event.
                // Prompt IDs minted by `ascending()` sort in admission order, so this hides those at once; other IDs
                // (automation prompts are `msg_aut_*`) do not, in either direction, so the inbox is read again to
                // settle what is left (2.5.1, #68219).
                if let Some(p) = self.pending.get_mut(&sid)
                    && !p.is_empty()
                {
                    p.retain(|i| i.id < to);
                    fx.push(Effect::PendingSync(sid.clone()));
                }
                // IDs don't follow the transcript: a queued or steered prompt keeps the ID it was admitted with and
                // moves to the end on delivery, and automation prompts are `msg_aut_*`. So cut at the boundary's place.
                if let Some(list) = self.messages.get_mut(&sid)
                    && let Some(pos) = list.iter().position(|m| m.id == to)
                {
                    list.truncate(pos);
                    return fx;
                }
                // The boundary is older than the loaded history, so all of it was reverted: keep only inputs and read
                // again.
                if self.messages.get(&sid).is_none_or(|l| l.is_empty()) {
                    return fx;
                }
                self.anchored.remove(&sid);
                let inputs = self.input_ids(&sid);
                let outbox = &self.outbox;
                if let Some(list) = self.messages.get_mut(&sid) {
                    list.retain(|m| outbox.contains(&m.id) || inputs.contains(&m.id));
                }
                fx.push(Effect::MessagesSync(sid.clone()));
            }
            "session.compaction.delta" => {
                let text = s("text");
                if let Some(list) = self.messages.get_mut(&sid)
                    && let Some(m) = list.iter_mut().rev().find(|m| m.kind == "compaction" && m.status.as_deref() == Some("running"))
                {
                    m.summary.get_or_insert_default().push_str(&text);
                    m.touch();
                }
            }
            "session.compaction.ended" => {
                let list = self.msgs(&sid);
                let summary = d.get("text").and_then(|v| v.as_str()).map(|s| s.to_string());
                let tokens: Option<TokenUsage> = d.get("tokens").and_then(|t| serde_json::from_value(t.clone()).ok());
                let reason = d.get("reason").and_then(|v| v.as_str()).map(|s| s.to_string());
                let native = d.get("native").cloned();
                if let Some(m) = list.iter_mut().rev().find(|m| m.kind == "compaction" && m.status.as_deref() == Some("running")) {
                    m.status = Some("completed".into());
                    m.summary = summary;
                    m.tokens = tokens;
                    m.reason = reason;
                    m.native = native;
                    m.cost = d.get("cost").and_then(|v| v.as_f64());
                    m.touch();
                } else {
                    list.push(Message {
                        id: ev.message_id(),
                        kind: "compaction".into(),
                        status: Some("completed".into()),
                        summary,
                        tokens,
                        reason,
                        native,
                        time: MessageTime { created: ev.created, ..Default::default() },
                        ..Default::default()
                    });
                }
            }
            "session.compaction.failed" => {
                let input = d.get("inputID").and_then(|v| v.as_str()).map(|s| s.to_string());
                if let Some(i) = &input {
                    self.remove_pending(&sid, i);
                }
                let error: SessionError = d.get("error").and_then(|e| serde_json::from_value(e.clone()).ok()).unwrap_or(SessionError {
                    kind: "compaction.failed".into(),
                    message: "Compaction failed before recording an error".into(),
                    ..Default::default()
                });
                let reason = d.get("reason").and_then(|v| v.as_str()).unwrap_or("manual").to_string();
                let created = ev.created;
                let mid = ev.message_id();
                let list = self.msgs(&sid);
                if let Some(m) = list.iter_mut().rev().find(|m| m.kind == "compaction" && m.status.as_deref() == Some("running")) {
                    m.status = Some("failed".into());
                    m.error = Some(error);
                    m.reason = Some(reason);
                    m.touch();
                } else {
                    list.push(Message {
                        id: input.unwrap_or(mid),
                        kind: "compaction".into(),
                        status: Some("failed".into()),
                        error: Some(error),
                        reason: Some(reason),
                        time: MessageTime { created, ..Default::default() },
                        ..Default::default()
                    });
                }
            }
            "permission.asked" => {
                if let Ok(req) = serde_json::from_value::<PermissionRequest>(d.clone()) {
                    let list = self.permissions.entry(req.session_id.clone()).or_default();
                    if !list.iter().any(|r| r.id == req.id) {
                        list.push(req);
                    }
                }
            }
            "permission.replied" => {
                let rid = s("requestID");
                if let Some(list) = self.permissions.get_mut(&sid) {
                    list.retain(|r| r.id != rid);
                }
            }
            "form.replied" | "form.cancelled" => {
                let fid = s("id");
                self.remove_form(&sid, &fid);
            }
            "form.created" => {
                if let Some(form) = d.get("form").and_then(|f| serde_json::from_value::<FormInfo>(f.clone()).ok()) {
                    let loc = if form.session_id == "global" { ev.location.clone() } else { None };
                    let list = self.forms.entry(form.session_id.clone()).or_default();
                    if !list.iter().any(|(f, _)| f.id == form.id) {
                        list.push((form, loc));
                    }
                }
            }
            "project.updated" => {}
            _ => {}
        }
        // A catalog change published outside a Location's context (a plugin's deferred registration) carries no
        // location, and the catalog publishes no further event once it settles. It may belong to any Location here.
        if ev.location.is_none() {
            let cat = match ev.kind.as_str() {
                "provider.updated" => Some(Catalog::Providers),
                "model.updated" => Some(Catalog::Models),
                "agent.updated" => Some(Catalog::Agents),
                "command.updated" => Some(Catalog::Commands),
                "skill.updated" => Some(Catalog::Skills),
                _ => None,
            };
            if let Some(c) = cat {
                let mut dirs: Vec<String> = self.locations.keys().cloned().collect();
                dirs.sort();
                for dir in dirs {
                    self.refresh_catalog(&mut fx, &dir, c);
                }
            }
        }
        // Location-scoped catalog invalidations.
        if let Some(loc) = &ev.location {
            let dir = loc.directory.clone();
            // Catalogs reload only where they were loaded or are loading (`refreshLocation`).
            let cat = match ev.kind.as_str() {
                "provider.updated" => Some(Catalog::Providers),
                "model.updated" => Some(Catalog::Models),
                "agent.updated" => Some(Catalog::Agents),
                "command.updated" => Some(Catalog::Commands),
                "skill.updated" => Some(Catalog::Skills),
                "reference.updated" => Some(Catalog::References),
                "mcp.status.changed" => Some(Catalog::Mcp),
                // The event names only the current branch. Reload the rest: the default branch and provider can
                // change with it, and a read served before the location's VCS provider loaded has neither.
                "vcs.branch.updated" => Some(Catalog::Vcs),
                _ => None,
            };
            if let Some(c) = cat {
                self.refresh_catalog(&mut fx, &dir, c);
            }
            match ev.kind.as_str() {
                "integration.updated" => {
                    self.refresh_catalog(&mut fx, &dir, Catalog::UsageLimits);
                    let catalogs = [Catalog::Integrations, Catalog::Models, Catalog::Providers];
                    if catalogs.iter().any(|c| self.catalog_active(&dir, *c)) {
                        for c in catalogs {
                            fx.push(Effect::Catalog(dir.clone(), c));
                        }
                    }
                }
                "shell.created" => {
                    if let Some(info) = d.get("info").and_then(|i| serde_json::from_value::<ShellInfo>(i.clone()).ok()) {
                        let ld = self.location_mut(&dir);
                        ld.shells.retain(|s| s.id != info.id);
                        ld.shells.push(info);
                    }
                }
                "shell.exited" | "shell.deleted" => {
                    let id = s("id");
                    if let Some(ld) = self.locations.get_mut(&dir) {
                        ld.shells.retain(|s| s.id != id);
                    }
                }
                _ => {}
            }
        }
        // `credential.updated` reloads every location's integrations; `credential.switched` moves the
        // active credential to the front of its integration's connections and reloads the catalogs.
        if matches!(ev.kind.as_str(), "credential.updated" | "credential.switched") {
            let dirs: Vec<String> = self.locations.keys().cloned().collect();
            let integration = d.get("integrationID").and_then(|v| v.as_str()).map(|s| s.to_string());
            let credential = d.get("credentialID").and_then(|v| v.as_str()).map(|s| s.to_string());
            for dir in dirs {
                self.refresh_catalog(&mut fx, &dir, Catalog::UsageLimits);
                if ev.kind == "credential.updated" {
                    self.refresh_catalog(&mut fx, &dir, Catalog::Integrations);
                    continue;
                }
                if let Some(list) = self.location_mut(&dir).integrations.as_mut() {
                    for i in list.iter_mut().filter(|i| i.get("id").and_then(|x| x.as_str()) == integration.as_deref()) {
                        let Some(connections) = i.get_mut("connections").and_then(|c| c.as_array_mut()) else { continue };
                        let at = connections.iter().position(|c| {
                            c.get("type").and_then(|t| t.as_str()) == Some("credential") && c.get("id").and_then(|x| x.as_str()) == credential.as_deref()
                        });
                        if let Some(at) = at {
                            let active = connections.remove(at);
                            connections.insert(0, active);
                        }
                    }
                }
                if [Catalog::Integrations, Catalog::Models, Catalog::Providers].iter().any(|c| self.catalog_active(&dir, *c)) {
                    fx.push(Effect::Catalog(dir.clone(), Catalog::Models));
                    fx.push(Effect::Catalog(dir, Catalog::Providers));
                }
            }
        }
        fx
    }

    pub fn remove_form(&mut self, sid: &str, fid: &str) {
        if let Some(list) = self.forms.get_mut(sid) {
            list.retain(|(f, _)| f.id != fid);
        }
    }

    /// Pending permission requests for a session family (first = shown).
    pub fn permissions_for(&self, sid: &str) -> Vec<&PermissionRequest> {
        self.permissions.get(sid).map(|v| v.iter().collect()).unwrap_or_default()
    }

    pub fn forms_for(&self, sid: &str) -> Vec<&FormInfo> {
        self.forms.get(sid).map(|v| v.iter().map(|(f, _)| f).collect()).unwrap_or_default()
    }

    /// Global (MCP elicitation) forms plus home-route forms for the default location.
    pub fn global_forms(&self) -> Vec<(&FormInfo, Option<&LocationRef>)> {
        self.forms.get("global").map(|v| v.iter().map(|(f, l)| (f, l.as_ref())).collect()).unwrap_or_default()
    }

    /// Optimistic prompt admission (`data.session.prompt`).
    pub fn admit_prompt(&mut self, sid: &str, id: &str, text: &str, agents: Value, delivery: &str) {
        self.admit_prompt_files(sid, id, text, agents, &[], delivery);
    }

    /// [`Store::admit_prompt`] with the prompt's attachments: inline `data:` base64 files render at
    /// once (`optimisticFiles`); file URIs wait for the server's echo.
    pub fn admit_prompt_files(&mut self, sid: &str, id: &str, text: &str, agents: Value, files: &[Value], delivery: &str) {
        if self.messages(sid).iter().any(|m| m.id == id) {
            return;
        }
        self.outbox.insert(id.to_string());
        let mut payload = json!({ "text": text });
        if agents.as_array().is_some_and(|a| !a.is_empty()) {
            payload["agents"] = agents;
        }
        let inline: Vec<Value> = files.iter().filter_map(optimistic_file).collect();
        if !inline.is_empty() {
            payload["files"] = json!(inline);
        }
        self.admit_local(InboxItem {
            id: id.to_string(),
            session_id: sid.to_string(),
            time: MessageTime { created: crate::util::locale::now_ms(), ..Default::default() },
            kind: "user".into(),
            payload,
            delivery: delivery.to_string(),
        });
    }

    /// Roll back an unacknowledged optimistic admission.
    pub fn rollback_prompt(&mut self, sid: &str, id: &str) {
        if self.outbox.remove(id) {
            self.retract_local(sid, id);
        }
    }

    /// Optimistic session creation.
    pub fn admit_session(&mut self, id: &str, location: LocationRef, agent: Option<String>, model: Option<ModelRef>) {
        self.clear_deleted(id);
        if self.sessions.contains_key(id) {
            return;
        }
        let now = crate::util::locale::now_ms();
        let project = self.location(Some(&location.directory)).and_then(|l| l.info.as_ref()).map(|i| i.project.id.clone()).unwrap_or_default();
        self.outbox.insert(id.to_string());
        self.remember(SessionInfo {
            id: id.to_string(),
            project_id: project,
            agent,
            model,
            time: SessionTime { created: now, updated: now, ..Default::default() },
            location,
            ..Default::default()
        });
        self.loaded.insert(format!("session.family:{id}"));
        self.loaded.insert(format!("session.pending:{id}"));
        self.loaded.insert(format!("session.message:{id}"));
        self.anchored.insert(id.to_string());
    }
}

/// `optimisticFiles`: an inline `data:<mime>;base64,` attachment as a projected file.
fn optimistic_file(file: &Value) -> Option<Value> {
    let uri = file.get("uri")?.as_str()?;
    let rest = uri.strip_prefix("data:")?;
    let (header, data) = rest.split_once(',')?;
    let mut parts = header.split(';');
    let mime = parts.next().filter(|m| !m.is_empty()).unwrap_or("application/octet-stream");
    if !parts.any(|p| p.eq_ignore_ascii_case("base64")) {
        return None;
    }
    let mut item = json!({ "data": data, "mime": mime, "source": { "type": "inline" } });
    for k in ["name", "description", "mention"] {
        if let Some(v) = file.get(k).filter(|v| !v.is_null()) {
            item[k] = v.clone();
        }
    }
    Some(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, data: Value) -> Event {
        Event { id: format!("evt_{}", crate::util::id_body(false)), created: 1000, kind: kind.into(), data, ..Default::default() }
    }

    /// The assistant a mid-stream read returns: its open parts come back empty.
    fn midstream_read() -> Vec<Message> {
        serde_json::from_value(json!([{
            "id": "msg_assistant", "type": "assistant", "agent": "build", "model": { "providerID": "provider", "id": "model" },
            "time": { "created": 1 },
            "content": [{ "type": "reasoning", "text": "", "time": { "created": 1 } }, { "type": "text", "text": "" }],
        }]))
        .unwrap()
    }

    fn midstream(kind: &str, data: Value) -> Event {
        let mut d = json!({ "sessionID": "ses_midstream", "assistantMessageID": "msg_assistant", "ordinal": 0 });
        d.as_object_mut().unwrap().extend(data.as_object().unwrap().clone());
        ev(kind, d)
    }

    fn part_texts(s: &Store) -> Vec<String> {
        s.messages("ses_midstream")[0]
            .content
            .iter()
            .map(|c| match c {
                Content::Text { text, .. } | Content::Reasoning { text, .. } => text.clone(),
                _ => String::new(),
            })
            .collect()
    }

    // solid-data.test.ts (2.4.5, #68097): "a text or reasoning part already open when its message was read waits for
    // its full text"
    #[test]
    fn a_part_open_when_its_message_was_read_waits_for_its_full_text() {
        let mut s = Store::new("/project");
        s.apply_messages("ses_midstream", midstream_read(), None);
        s.apply(&midstream("session.reasoning.delta", json!({ "delta": "nking" })));
        s.apply(&midstream("session.text.delta", json!({ "delta": "lo" })));
        // Only the tail of each part arrived here, so neither shows it.
        assert_eq!(part_texts(&s), ["", ""]);
        s.apply(&midstream("session.reasoning.ended", json!({ "text": "Thinking" })));
        s.apply(&midstream("session.text.ended", json!({ "text": "Hello" })));
        assert_eq!(part_texts(&s), ["Thinking", "Hello"]);
        // A part this client saw start streams as usual.
        s.apply(&midstream("session.text.started", json!({ "ordinal": 1 })));
        s.apply(&midstream("session.text.delta", json!({ "ordinal": 1, "delta": "Hi" })));
        assert_eq!(part_texts(&s), ["Thinking", "Hello", "Hi"]);
    }

    // solid-data.test.ts (2.4.5): "a start seen before its message was read does not mark the loaded part as
    // streaming"; a reload forgets the parts it replaced. A part read back with text keeps extending.
    #[test]
    fn a_start_seen_before_the_read_does_not_mark_the_loaded_part_as_streaming() {
        let mut s = Store::new("/project");
        s.apply(&midstream("session.text.started", json!({ "ordinal": 0 })));
        s.apply(&midstream("session.text.delta", json!({ "delta": "Hel" })));
        s.apply_messages("ses_midstream", midstream_read(), None);
        s.apply(&midstream("session.text.delta", json!({ "delta": "lo" })));
        assert_eq!(part_texts(&s), ["", ""]);
        s.apply(&midstream("session.text.ended", json!({ "text": "Hello" })));
        assert_eq!(part_texts(&s), ["", "Hello"]);
        // A reload replaces the open part with the server's empty read, so its key must not survive.
        s.apply(&midstream("session.text.started", json!({ "ordinal": 1 })));
        s.apply(&midstream("session.text.delta", json!({ "ordinal": 1, "delta": "Hi" })));
        assert_eq!(part_texts(&s), ["", "Hello", "Hi"]);
        s.apply_messages("ses_midstream", midstream_read(), None);
        assert_eq!(part_texts(&s), ["", ""]);
        s.apply(&midstream("session.text.delta", json!({ "ordinal": 1, "delta": "lo" })));
        assert_eq!(part_texts(&s), ["", ""]);
        s.apply(&midstream("session.text.ended", json!({ "ordinal": 1, "text": "Hello" })));
        assert_eq!(part_texts(&s), ["", "Hello"]);
        // The server's read overlays the text streamed so far (2.4.5's live text), so later deltas extend it.
        let mut read = midstream_read();
        if let Content::Text { text, .. } = &mut read[0].content[1] {
            *text = "Hel".into();
        }
        s.apply_messages("ses_midstream", read, None);
        s.apply(&midstream("session.text.delta", json!({ "delta": "lo" })));
        assert_eq!(part_texts(&s), ["", "Hello"]);
    }

    // solid-data.test.ts (2.4.5, #68113): "clears retry from a completed assistant when a user interrupt leaves the
    // backoff"; the next step's start clears it too.
    #[test]
    fn retry_is_cleared_from_a_completed_assistant() {
        let retried = |s: &Store| s.messages("ses_refresh").iter().find(|m| m.id == "msg_retry_after_output").and_then(|m| m.retry.clone()).is_some();
        let setup = || {
            let mut s = Store::new("/project");
            let ids = json!({ "sessionID": "ses_refresh", "assistantMessageID": "msg_retry_after_output" });
            let with = |extra: Value| {
                let mut d = ids.clone();
                d.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                d
            };
            s.apply(&ev("session.step.started", with(json!({ "agent": "build", "model": { "providerID": "provider", "id": "model" }, "started": 1 }))));
            s.apply(&ev("session.step.failed", with(json!({ "error": { "type": "provider.transport", "message": "Disconnected" } }))));
            s.apply(&ev("session.retry.scheduled", with(json!({ "attempt": 2, "at": 2000, "error": { "type": "provider.transport", "message": "Disconnected" } }))));
            s
        };
        let mut s = setup();
        assert!(retried(&s));
        s.apply(&ev("session.execution.interrupted", json!({ "sessionID": "ses_refresh", "reason": "user" })));
        assert!(!retried(&s));
        let mut s = setup();
        s.apply(&ev("session.step.started", json!({ "sessionID": "ses_refresh", "assistantMessageID": "msg_next", "agent": "build", "model": { "providerID": "provider", "id": "model" }, "started": 3 })));
        assert!(!retried(&s));
    }

    #[test]
    fn streaming_assistant() {
        let mut s = Store::new("/tmp");
        s.apply(&ev("session.step.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","agent":"build","model":{"id":"m","providerID":"p"},"started":5})));
        // 2.3.0: the first output token is recorded on the message, and cleared when the step restarts.
        s.apply(&Event { created: 1500, ..ev("session.step.first-token", json!({"sessionID":"ses_1","assistantMessageID":"msg_a"})) });
        assert_eq!(s.messages("ses_1")[0].time.first_token, Some(1500));
        s.apply(&ev("session.step.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","agent":"build","model":{"id":"m","providerID":"p"},"started":5})));
        assert_eq!(s.messages("ses_1")[0].time.first_token, None);
        s.apply(&ev("session.text.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","ordinal":0})));
        s.apply(&ev("session.text.delta", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","ordinal":0,"delta":"Hel"})));
        s.apply(&ev("session.text.delta", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","ordinal":0,"delta":"lo"})));
        let m = &s.messages("ses_1")[0];
        assert!(matches!(&m.content[0], Content::Text { text, .. } if text == "Hello"));
        s.apply(&ev("session.tool.input.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","id":"t1","name":"read"})));
        s.apply(&ev("session.tool.input.delta", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","id":"t1","delta":"{\"pa"})));
        s.apply(&ev("session.tool.called", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","id":"t1","input":{"path":"a.ts"},"executed":true})));
        s.apply(&ev("session.tool.success", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","id":"t1","content":[{"type":"text","text":"x"}],"executed":true})));
        let m = &s.messages("ses_1")[0];
        let Content::Tool(t) = &m.content[1] else { panic!() };
        assert_eq!(t.state.status, "completed");
        assert_eq!(t.state.input["path"], "a.ts");
        s.apply(&ev("session.step.ended", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","finish":"stop","cost":0.1,"tokens":{"input":1,"output":2,"reasoning":0,"cache":{"read":0,"write":0}}})));
        assert_eq!(s.messages("ses_1")[0].finish.as_deref(), Some("stop"));
        s.apply(&ev("session.execution.started", json!({"sessionID":"ses_1"})));
        assert!(s.is_running("ses_1"));
        s.apply(&ev("session.execution.succeeded", json!({"sessionID":"ses_1"})));
        assert!(!s.is_running("ses_1"));
        assert_eq!(s.messages("ses_1").last().unwrap().kind, "idle");
    }

    /// v2.1 events carry provider data as `native`; a provider compaction's window is `native.messages`.
    #[test]
    fn native_data_and_provider_compaction() {
        let mut s = Store::new("/tmp");
        s.apply(&ev("session.step.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","agent":"build","model":{"id":"m","providerID":"p"},"started":5})));
        s.apply(&ev("session.reasoning.started", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","ordinal":0,"native":{"id":"r"}})));
        s.apply(&ev("session.reasoning.ended", json!({"sessionID":"ses_1","assistantMessageID":"msg_a","ordinal":0,"text":"t","native":{"sig":"s"}})));
        assert!(matches!(&s.messages("ses_1")[0].content[0], Content::Reasoning { native: Some(n), .. } if n == &json!({"sig":"s"})));
        s.apply(&ev("session.compaction.started", json!({"sessionID":"ses_1","reason":"manual"})));
        s.apply(&ev("session.compaction.ended", json!({"sessionID":"ses_1","reason":"manual","text":"","native":{"messages":[]}})));
        let m = s.messages("ses_1").iter().rev().find(|m| m.kind == "compaction").unwrap();
        assert_eq!(m.status.as_deref(), Some("completed"));
        assert_eq!(m.native, Some(json!({"messages":[]})));
    }

    #[test]
    fn inbox_flow() {
        let mut s = Store::new("/tmp");
        s.admit_prompt("ses_1", "msg_1", "hi", json!([]), "steer");
        assert_eq!(s.messages("ses_1").len(), 1);
        assert!(s.outbox.contains("msg_1"));
        s.apply(&ev("session.inbox.enqueued", json!({"sessionID":"ses_1","inboxID":"msg_1","item":{"type":"user","payload":{"text":"hi"},"delivery":"steer"}})));
        assert!(!s.outbox.contains("msg_1"));
        assert_eq!(s.pending_status("ses_1", "msg_1"), Some("starting"));
        s.apply(&ev("session.inbox.delivered", json!({"sessionID":"ses_1","inboxID":"msg_1"})));
        assert!(s.pending["ses_1"].is_empty());
        assert_eq!(s.messages("ses_1").len(), 1);
        s.admit_prompt("ses_1", "msg_2", "again", json!([]), "queue");
        s.rollback_prompt("ses_1", "msg_2");
        assert_eq!(s.messages("ses_1").len(), 1);
    }

    #[test]
    fn permissions_forms() {
        let mut s = Store::new("/tmp");
        s.apply(&ev("permission.asked", json!({"id":"per_1","sessionID":"ses_1","action":"edit","resources":["a"]})));
        s.apply(&ev("permission.asked", json!({"id":"per_1","sessionID":"ses_1","action":"edit","resources":["a"]})));
        assert_eq!(s.permissions_for("ses_1").len(), 1);
        s.apply(&ev("permission.replied", json!({"requestID":"per_1","sessionID":"ses_1","reply":"once"})));
        assert!(s.permissions_for("ses_1").is_empty());
        let mut e = ev("form.created", json!({"form":{"id":"frm_1","sessionID":"ses_1","title":"Q","fields":[{"key":"a","type":"boolean"}]}}));
        e.location = Some(LocationRef { directory: "/tmp".into(), workspace_id: None });
        s.apply(&e);
        assert_eq!(s.forms_for("ses_1").len(), 1);
        s.apply(&ev("form.replied", json!({"id":"frm_1","sessionID":"ses_1","answer":{}})));
        assert!(s.forms_for("ses_1").is_empty());
    }

    #[test]
    fn revert_commit_truncates() {
        let mut s = Store::new("/tmp");
        s.apply_messages(
            "ses_1",
            vec![
                Message { id: "msg_3".into(), kind: "user".into(), ..Default::default() },
                Message { id: "msg_2".into(), kind: "user".into(), ..Default::default() },
                Message { id: "msg_1".into(), kind: "user".into(), ..Default::default() },
            ],
            None,
        );
        assert_eq!(s.messages("ses_1")[0].id, "msg_1");
        s.apply(&ev("session.revert.committed", json!({"sessionID":"ses_1","to":"msg_2"})));
        assert_eq!(s.messages("ses_1").len(), 1);
    }

    /// `solid-data.test.ts`'s transcript: messages in this order, as the server pages them (newest first).
    fn revert_transcript(ids: &[&str]) -> Store {
        let mut s = Store::new("/tmp");
        let list: Vec<Message> = ids.iter().rev().map(|id| Message { id: id.to_string(), kind: "user".into(), ..Default::default() }).collect();
        s.apply_messages("ses_refresh", list, None);
        s
    }

    fn ids(s: &Store) -> Vec<String> {
        s.messages("ses_refresh").iter().map(|m| m.id.clone()).collect()
    }

    fn commit(s: &mut Store, to: &str) -> Vec<Effect> {
        s.apply(&ev("session.revert.committed", json!({"sessionID":"ses_refresh","to":to})))
    }

    /// 2.5.1 (#68219) "a committed revert at a queued prompt keeps the replies delivered before it": msg_003 was queued
    /// during the first turn, so it keeps an ID older than msg_004, the reply delivered ahead of it.
    #[test]
    fn a_committed_revert_at_a_queued_prompt_keeps_the_replies_delivered_before_it() {
        let mut s = revert_transcript(&["msg_001", "msg_002", "msg_004", "msg_003", "msg_005"]);
        assert_eq!(ids(&s), ["msg_001", "msg_002", "msg_004", "msg_003", "msg_005"]);
        assert!(commit(&mut s, "msg_003").is_empty());
        assert_eq!(ids(&s), ["msg_001", "msg_002", "msg_004"]);
    }

    /// "a committed revert removes the messages from its boundary, not from an automation message before it".
    #[test]
    fn a_committed_revert_removes_from_its_boundary_not_from_an_automation_message_before_it() {
        let mut s = revert_transcript(&["msg_001", "msg_aut_1_1", "msg_003", "msg_004", "msg_005"]);
        commit(&mut s, "msg_004");
        assert_eq!(ids(&s), ["msg_001", "msg_aut_1_1", "msg_003"]);
    }

    /// "a committed revert at an automation message reads the inbox again for prompts queued after it": an `ascending()`
    /// ID minted after the automation prompt sorts below it, so only the inbox read settles it.
    #[test]
    fn a_committed_revert_at_an_automation_message_reads_the_inbox_again() {
        let mut s = revert_transcript(&["msg_001", "msg_aut_1_1"]);
        s.apply(&ev("session.inbox.enqueued", json!({"sessionID":"ses_refresh","inboxID":"msg_002","item":{"type":"user","delivery":"queue","payload":{"text":"Queued"}}})));
        assert_eq!(s.input_ids("ses_refresh"), HashSet::from(["msg_002".to_string()]));
        let fx = commit(&mut s, "msg_aut_1_1");
        assert_eq!(ids(&s), ["msg_001"]);
        assert!(matches!(fx.as_slice(), [Effect::PendingSync(sid)] if sid == "ses_refresh"), "{fx:?}");
        // The projector deleted the queued prompt, which the inbox no longer lists.
        s.apply_pending("ses_refresh", vec![]);
        assert!(s.input_ids("ses_refresh").is_empty());
        assert_eq!(ids(&s), ["msg_001"]);
        // Nothing pending: the inbox isn't read again.
        assert!(commit(&mut s, "msg_001").is_empty());
        assert!(ids(&s).is_empty());
    }

    /// "a committed revert older than the loaded history reads the transcript again": only inputs and the outbox stay,
    /// and the next read replaces the history.
    #[test]
    fn a_committed_revert_older_than_the_loaded_history_reads_the_transcript_again() {
        let names: Vec<String> = (11..=30).map(|i| format!("msg_{i:03}")).collect();
        let mut s = revert_transcript(&names.iter().map(|s| s.as_str()).collect::<Vec<_>>());
        s.admit_prompt("ses_refresh", "msg_031", "sending", json!([]), "steer");
        let fx = commit(&mut s, "msg_005");
        assert!(matches!(fx.as_slice(), [Effect::PendingSync(_), Effect::MessagesSync(sid)] if sid == "ses_refresh"), "{fx:?}");
        assert_eq!(ids(&s), ["msg_031"]);
        assert!(s.history("ses_refresh").is_empty());
        let page: Vec<Message> = (1..=4).rev().map(|i| Message { id: format!("msg_{i:03}"), kind: "user".into(), ..Default::default() }).collect();
        s.apply_messages("ses_refresh", page, None);
        assert_eq!(ids(&s), ["msg_001", "msg_002", "msg_003", "msg_004", "msg_031"]);
        // An unloaded session has nothing to cut.
        let mut empty = Store::new("/tmp");
        assert!(empty.apply(&ev("session.revert.committed", json!({"sessionID":"ses_none","to":"msg_1"}))).is_empty());
    }

    #[test]
    fn family_index() {
        let mut s = Store::new("/tmp");
        s.remember(SessionInfo { id: "ses_c".into(), parent_id: Some("ses_p".into()), ..Default::default() });
        assert_eq!(s.family_of("ses_c"), vec!["ses_c".to_string()]);
        s.remember(SessionInfo { id: "ses_p".into(), ..Default::default() });
        let mut fam = s.family_of("ses_c");
        fam.sort();
        assert_eq!(fam, vec!["ses_c".to_string(), "ses_p".to_string()]);
        s.apply(&ev("session.deleted", json!({"sessionID":"ses_c"})));
        assert_eq!(s.family_of("ses_p"), vec!["ses_p".to_string()]);
    }

    /// #60459 (`data.ts` `markDeleted` / `clearDeleted`): deleted sessions are remembered, capped at 512.
    #[test]
    fn deleted_sessions_stay_evicted_until_created_again() {
        let mut s = Store::new("/tmp");
        s.remember(SessionInfo { id: "ses_a".into(), ..Default::default() });
        s.messages.insert("ses_a".into(), vec![Message { id: "msg_1".into(), kind: "user".into(), ..Default::default() }]);
        let started = s.deletion_epoch;
        s.apply(&ev("session.deleted", json!({"sessionID":"ses_a"})));
        assert!(s.sessions.get("ses_a").is_none() && s.messages("ses_a").is_empty());
        assert!(s.is_missing("ses_a"));
        // A sync that started before the deletion drops its answer; one that started after keeps it.
        assert!(s.deleted_since("ses_a", started));
        assert!(!s.deleted_since("ses_a", s.deletion_epoch));
        // `session.created`, `remember` and a local create clear the mark.
        s.apply(&ev("session.created", json!({"sessionID":"ses_a"})));
        assert!(!s.is_missing("ses_a") && !s.deleted_since("ses_a", started));
        s.mark_deleted("ses_a");
        s.remember(SessionInfo { id: "ses_a".into(), ..Default::default() });
        assert!(!s.is_missing("ses_a"));
        s.mark_deleted("ses_a");
        s.admit_session("ses_a", LocationRef { directory: "/tmp".into(), workspace_id: None }, None, None);
        assert!(!s.is_missing("ses_a"));
        // A session still being created here is left alone.
        s.mark_deleted("ses_a");
        assert!(s.sessions.contains_key("ses_a") && !s.is_missing("ses_a"));
    }

    #[test]
    fn deleted_sessions_are_capped_oldest_first() {
        let mut s = Store::new("/tmp");
        for i in 0..DELETED_SESSION_LIMIT + 3 {
            s.mark_deleted(&format!("ses_{i}"));
        }
        // Re-marking moves a session to the newest end.
        s.mark_deleted("ses_3");
        s.mark_deleted("ses_x");
        assert_eq!(s.missing.len(), DELETED_SESSION_LIMIT);
        for gone in ["ses_0", "ses_1", "ses_2", "ses_4"] {
            assert!(!s.is_missing(gone), "{gone}");
        }
        assert!(s.is_missing("ses_3") && s.is_missing("ses_5") && s.is_missing("ses_x"));
    }

    // ---- `solid-job.test.ts` (2.4.1, #64956) ------------------------------------------------------------------------

    fn job(id: &str, status: &str, session: &str) -> JobInfo {
        JobInfo { id: id.into(), kind: "codemode".into(), session_id: session.into(), status: status.into(), ..Default::default() }
    }

    fn job_update(s: &mut Store, info: &JobInfo) -> Vec<Effect> {
        s.apply(&ev("experimental.job.updated", json!({ "info": serde_json::to_value(info).unwrap() })))
    }

    fn job_ids(s: &Store) -> Vec<String> {
        s.jobs_for("ses_root").into_iter().map(|j| j.id.clone()).collect()
    }

    #[test]
    fn lists_a_trees_running_jobs_and_follows_job_events() {
        let mut s = Store::new("/project");
        job_update(&mut s, &job("job_stale", "running", "ses_root"));
        assert!(s.job_sync_start("ses_root"));
        // A second sync joins the one in flight.
        assert!(!s.job_sync_start("ses_root"));
        assert!(!s.apply_job_list("ses_root", Some(vec![job("job_listed", "running", "ses_root"), job("job_grandchild", "running", "ses_grandchild")])));
        // The grandchild's session isn't loaded: the server listed it for the tree.
        assert_eq!(job_ids(&s), ["job_listed", "job_grandchild"]);
        assert!(!s.job_sync_start("ses_root"));

        job_update(&mut s, &job("job_live", "running", "ses_root"));
        assert_eq!(job_ids(&s), ["job_listed", "job_grandchild", "job_live"]);
        job_update(&mut s, &job("job_grandchild", "completed", "ses_grandchild"));
        job_update(&mut s, &job("job_listed", "cancelled", "ses_root"));
        assert_eq!(job_ids(&s), ["job_live"]);
    }

    /// 2.4.1 lists video jobs (`Job.Video`) with the others: the store follows them like any background job.
    #[test]
    fn follows_video_jobs() {
        let mut s = Store::new("/project");
        let video = |status: &str| {
            json!({ "kind": "video", "id": "video_0123456789abABCDEFGHIJKLMN", "sessionID": "ses_root", "status": status,
                    "title": "a kite", "time": { "started": 1 }, "path": "/w/kite.mp4" })
        };
        s.apply(&ev("experimental.job.updated", json!({ "info": video("running") })));
        assert_eq!(job_ids(&s), ["video_0123456789abABCDEFGHIJKLMN"]);
        assert_eq!(s.jobs_for("ses_root")[0].kind, "video");
        s.apply(&ev("experimental.job.updated", json!({ "info": video("completed") })));
        assert!(job_ids(&s).is_empty());
    }

    #[test]
    fn applies_job_events_that_arrive_while_the_list_is_in_flight() {
        let mut s = Store::new("/project");
        assert!(s.job_sync_start("ses_root"));
        job_update(&mut s, &job("job_started", "running", "ses_root"));
        job_update(&mut s, &job("job_settled", "completed", "ses_root"));
        s.apply_job_list("ses_root", Some(vec![job("job_settled", "running", "ses_root")]));
        assert_eq!(job_ids(&s), ["job_started"]);
    }

    #[test]
    fn re_lists_on_reconnect_and_forgets_a_deleted_tree() {
        let mut s = Store::new("/project");
        assert!(s.job_sync_start("ses_root"));
        s.apply_job_list("ses_root", Some(vec![job("job_a", "running", "ses_root"), job("job_b", "running", "ses_root")]));
        assert_eq!(job_ids(&s), ["job_a", "job_b"]);

        let fx = s.apply(&ev("server.connected", json!({})));
        assert!(fx.contains(&Effect::JobSync("ses_root".into())));
        // The reconnect's list is in flight, so another sync joins it.
        assert!(!s.job_sync_start("ses_root"));
        assert!(!s.apply_job_list("ses_root", Some(vec![job("job_b", "running", "ses_root")])));
        assert_eq!(job_ids(&s), ["job_b"]);

        s.apply(&ev("session.deleted", json!({ "sessionID": "ses_root" })));
        assert!(job_ids(&s).is_empty());
        let fx = s.apply(&ev("server.connected", json!({})));
        assert!(!fx.iter().any(|e| matches!(e, Effect::JobSync(_))));
    }

    #[test]
    fn a_tree_invalidated_while_listing_lists_again_and_a_failed_list_changes_nothing() {
        let mut s = Store::new("/project");
        assert!(s.job_sync_start("ses_root"));
        s.apply_job_list("ses_root", Some(vec![job("job_a", "running", "ses_root")]));
        s.job_invalidate("ses_root");
        assert!(s.job_sync_start("ses_root"));
        // A reconnect lands while the list is in flight: once it settles, the tree lists again.
        s.job_invalidate("ses_root");
        assert!(s.apply_job_list("ses_root", Some(vec![])));
        assert!(job_ids(&s).is_empty());
        assert!(s.job_sync_start("ses_root"));
        assert!(!s.apply_job_list("ses_root", None));
        // A failed list can be tried again.
        assert!(s.job_sync_start("ses_root"));
        // A tree deleted while its list is in flight drops the answer.
        s.mark_deleted("ses_root");
        assert!(!s.apply_job_list("ses_root", Some(vec![job("job_late", "running", "ses_root")])));
        assert!(s.jobs.is_empty() && s.job_tree.is_empty());
    }

    #[test]
    fn job_events_place_jobs_by_loaded_parents_and_subagent_children() {
        let mut s = Store::new("/project");
        s.remember(SessionInfo { id: "ses_root".into(), ..Default::default() });
        s.remember(SessionInfo { id: "ses_child".into(), parent_id: Some("ses_root".into()), ..Default::default() });
        assert!(s.job_sync_start("ses_root"));
        s.apply_job_list("ses_root", Some(vec![]));
        job_update(&mut s, &job("job_child", "running", "ses_child"));
        job_update(&mut s, &job("job_other", "running", "ses_other"));
        let sub = JobInfo { kind: "subagent".into(), child_session_id: Some("ses_child".into()), ..job("job_sub", "running", "ses_elsewhere") };
        job_update(&mut s, &sub);
        assert_eq!(job_ids(&s), ["job_child", "job_sub"]);
        assert!(s.job_tree["ses_root"].contains("job_child") && !s.job_tree["ses_root"].contains("job_other"));
        assert_eq!(s.jobs_for("ses_other").len(), 1);
    }
}
