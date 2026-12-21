//! `session.*` operations (`packages/server/src/handlers/session.ts` over `core/src/session.ts`).

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use oc_core::bus::without_location as unlocated;
use oc_core::inbox::{self, Scope};
use oc_core::session::{CreateInput, PromptInput, SessionError};
use oc_schema::event::{Delivery, InboxItem, InstructionEntryValue, SessionEvent};
use oc_schema::types::*;
use oc_server::ApiError;
use oc_server::generated as api;
use serde_json::{Map, Value, json};

use crate::engine::Engine;
use crate::store;
use crate::util::{conv, defect, defect_chain, from_json, is_lifecycle_conflict};

/// `Session.NotFoundError` / anything else → API error.
pub fn session_error(e: SessionError) -> ApiError {
    match e {
        SessionError::NotFound(id) => ApiError::session_not_found(id),
        SessionError::PromptConflict(id) => ApiError::conflict(
            format!("Prompt message ID conflicts with an existing durable record: {id}"),
            Some(id),
        ),
        // `Session.ClosedError` → `409 ConflictError` naming the session (2.4.5).
        SessionError::Closed(id) => ApiError::conflict(format!("Session is closed and read-only: {id}"), Some(id)),
        // `Session.FolderNotFoundError` → `400 InvalidRequestError` (2.6.4, #70244).
        e @ SessionError::FolderNotFound(_) => ApiError::invalid_request(e.to_string()),
        SessionError::Other(e) => defect_chain(e),
    }
}

fn delivery(d: Option<api::SessionInboxDelivery>) -> Option<Delivery> {
    d.map(|d| match d {
        api::SessionInboxDelivery::Steer => Delivery::Steer,
        api::SessionInboxDelivery::Queue => Delivery::Queue,
    })
}

/// Decode a projected message row into the API union (`MessageDecodeError` → 500 UnknownError).
pub fn decode_message(row: &store::MessageRow) -> Result<api::SessionMessageInfo, ApiError> {
    let json = row.json().ok_or_else(|| ApiError::unknown(format!("failed to decode session message {}", row.id)))?;
    serde_json::from_value(json).map_err(|e| ApiError::unknown(format!("failed to decode session message {}: {e}", row.id)))
}

/// [`decode_message`] for message reads, which show a running local tool call's latest progress metadata
/// (`LiveToolMetadata.overlay`, 2.4.1) and the text streamed so far into the open text part (`LiveText.overlay`,
/// 2.4.5).
fn decode_live_message(row: &store::MessageRow) -> Result<api::SessionMessageInfo, ApiError> {
    let mut json = row.json().ok_or_else(|| ApiError::unknown(format!("failed to decode session message {}", row.id)))?;
    oc_core::live_tool_metadata::overlay(&mut json);
    oc_core::live_text::overlay(&mut json);
    serde_json::from_value(json).map_err(|e| ApiError::unknown(format!("failed to decode session message {}: {e}", row.id)))
}

/// Encodes a value whose user `files` may keep `media:` refs (`Session.Message.MediaInfo`,
/// `Session.Inbox.MediaUser`): decoded as the plain type with the refs set aside, then each ref file written as a
/// `Prompt.MediaFileAttachment` with its blob's size and dimensions (`SessionBlob.describe`).
fn encode_with_refs<T: serde::de::DeserializeOwned + serde::Serialize>(
    value: Value,
    files_at: &str,
    meta: &store::MediaMeta,
) -> Result<Value, ApiError> {
    let (mut decodable, refs) = match value.pointer(files_at).is_some() {
        true => {
            let parent = files_at.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let mut value = value;
            let holder = if parent.is_empty() { Some(&mut value) } else { value.pointer_mut(parent) };
            let refs = match holder {
                Some(holder) => {
                    let (stripped, refs) = oc_storage::stored::without_refs(holder.take());
                    *holder = stripped;
                    refs
                }
                None => vec![],
            };
            (value, refs)
        }
        false => (value, vec![]),
    };
    let typed: T = serde_json::from_value(std::mem::take(&mut decodable))
        .map_err(|e| ApiError::unknown(format!("failed to decode session message: {e}")))?;
    let mut out = serde_json::to_value(typed).map_err(|e| defect(e.to_string()))?;
    let parent = files_at.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let holder = if parent.is_empty() { Some(&mut out) } else { out.pointer_mut(parent) };
    if let Some(holder) = holder {
        oc_storage::stored::restore_refs(holder, &refs);
        if let Some(files) = holder.get_mut("files").and_then(Value::as_array_mut) {
            oc_storage::stored::describe(files, meta);
        }
    }
    Ok(out)
}

/// A message row read with its refs kept, as `Session.Message.MediaInfo`.
pub fn decode_media_message(row: &store::MessageRow, meta: &store::MediaMeta) -> Result<Value, ApiError> {
    let mut json = row.json().ok_or_else(|| ApiError::unknown(format!("failed to decode session message {}", row.id)))?;
    oc_core::live_tool_metadata::overlay(&mut json);
    oc_core::live_text::overlay(&mut json);
    if row.kind != "user" {
        let typed: api::SessionMessageInfo = serde_json::from_value(json)
            .map_err(|e| ApiError::unknown(format!("failed to decode session message {}: {e}", row.id)))?;
        return serde_json::to_value(typed).map_err(|e| defect(e.to_string()));
    }
    encode_with_refs::<api::SessionMessageInfo>(json, "/files", meta)
}

impl Engine {
    /// `mediaBlob(session)` (`SessionBlob.enabledFor`): whether the session's location stores media as blobs,
    /// booting it when nothing loaded it yet (one that cannot boot keeps media inline).
    pub async fn media_blob_for(&self, session: &SessionInfo) -> bool {
        let directory = &session.location.directory;
        if !self.app.bus.media_blob_known(directory) {
            let _ = self.locations.get(directory).await;
        }
        self.app.bus.media_blob(directory)
    }

    /// `messagesWithRefs`; `None` when the session's location keeps media inline.
    pub async fn message_list_media(&self, req: oc_server::SessionMessageListRequest) -> Result<Option<Vec<Value>>, ApiError> {
        let session = self.session(&req.session_id)?;
        if !self.media_blob_for(&session).await {
            return Ok(None);
        }
        let asc = matches!(req.order, api::SessionMessageListOrder::Asc);
        let kind = req.r#type.and_then(|t| serde_json::to_value(t).ok().and_then(|v| v.as_str().map(str::to_string)));
        let cursor = req.cursor.as_ref().map(|c| (c.id.as_str(), c.direction));
        let (rows, meta) =
            store::messages_with_refs(&self.app.db, &req.session_id, Some(req.limit), asc, kind.as_deref(), cursor).map_err(defect)?;
        rows.iter().map(|r| decode_media_message(r, &meta)).collect::<Result<Vec<_>, _>>().map(Some)
    }

    /// `messageWithRefs`; `None` when the session's location keeps media inline.
    pub async fn message_get_media(&self, id: &str, message_id: &str) -> Result<Option<Value>, ApiError> {
        let session = self.session(id)?;
        if !self.media_blob_for(&session).await {
            return Ok(None);
        }
        match store::message_with_refs(&self.app.db, message_id).map_err(defect)? {
            Some((sid, row, meta)) if sid == id => decode_media_message(&row, &meta).map(Some),
            _ => Err(ApiError::message_not_found(id, message_id)),
        }
    }

    /// `inboxWithRefs`; `None` when the session's location keeps media inline.
    pub async fn inbox_list_media(&self, id: &str) -> Result<Option<Vec<Value>>, ApiError> {
        let session = self.session(id)?;
        if !self.media_blob_for(&session).await {
            return Ok(None);
        }
        let (rows, meta) = inbox::list_with_refs(&self.app.bus, id).map_err(defect)?;
        rows.iter()
            .map(|r| {
                if r.kind != "user" {
                    let typed: api::SessionInboxInfo = from_json(r.to_api())?;
                    return serde_json::to_value(typed).map_err(|e| defect(e.to_string()));
                }
                encode_with_refs::<api::SessionInboxInfo>(r.to_api(), "/payload/files", &meta)
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    pub fn session_api(&self, s: &SessionInfo) -> Result<api::SessionInfo, ApiError> {
        conv(s)
    }

    pub async fn create_session(&self, cwd: &str, body: api::SessionCreateBody) -> Result<api::SessionInfo, ApiError> {
        // Upstream resolves the project of a relative directory and fails with a defect (500
        // `UnknownError` with a ref); `AbsolutePath` carries no check, so it is not a 400.
        if let Some(dir) = body.location.as_ref().map(|l| &l.directory)
            && body.parent_id.is_none()
            && !std::path::Path::new(dir).has_root()
        {
            return Err(ApiError::defect(format!("relative session directory: {dir}")));
        }
        let input = CreateInput {
            id: body.id,
            parent_id: body.parent_id.clone(),
            location: if body.parent_id.is_some() {
                None
            } else {
                Some(LocationRef {
                    directory: body.location.map(|l| l.directory).unwrap_or_else(|| cwd.to_string()),
                    workspace_id: None,
                })
            },
            title: body.title,
            agent: body.agent,
            model: body.model.map(conv).transpose()?,
            metadata: body.metadata.map(conv).transpose()?,
            permissions: body.permissions.map(conv).transpose()?,
        };
        let session = self.app.sessions.create(input).await.map_err(session_error)?;
        // Upstream activates the session's location right away (`project.updated` follows
        // `session.created`); boot it here too so location events keep that order.
        let _ = self.locations.get(&session.location.directory).await;
        self.session_api(&session)
    }

    /// `Session.remove`: interrupt, wait idle, cancel the session's jobs, clear environment, delete, then remove the
    /// children. The parent goes first: an interrupted child settles through the report path, and a report admitted
    /// just before the parent's deletion would wake an execution whose lifecycle write then fails.
    pub fn remove_session<'a>(&'a self, id: &'a str) -> futures::future::BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            self.session(id)?;
            if let Some(c) = self.app.coordinator.get() {
                self.app.stop_execution(id, oc_core::coordinator::Reason::User).await;
                c.await_idle(id).await;
            }
            self.app.jobs.cancel_session(id);
            self.app.model_transport.close(id);
            let children = store::children(&self.app.db, id).map_err(defect)?;
            self.app.environments.lock().remove(id);
            let location = self.session(id)?.location;
            self.app.bus.commit_one(SessionEvent::Deleted { session_id: id.into() }).map_err(|e| defect_chain(e))?;
            // Forms and permission requests left behind are settled at the session's location (#68080).
            self.app.settle_interactions(id, Some(location));
            store::remove_aggregate(&self.app.db, id).map_err(defect)?;
            for child in children {
                self.remove_session(&child).await?;
            }
            Ok(())
        })
    }

    pub async fn update_session(&self, id: &str, body: api::SessionUpdateBody) -> Result<(), ApiError> {
        self.session(id)?;
        if let Some(title) = body.title {
            if title.is_empty() {
                // Regeneration runs in the session's location, which must still exist.
                self.session_scope(id).await?;
                match &self.runner {
                    Some(r) => {
                        if let Err(e) = r.generate_title(id).await {
                            tracing::warn!(session = id, error = %e, "title generation failed");
                        }
                    }
                    None => tracing::debug!(session = id, "title generation requested but no session runner is installed"),
                }
            } else {
                unlocated(|| self.app.sessions.rename(id, &title)).map_err(session_error)?;
            }
        }
        if let Some(m) = body.metadata {
            let metadata = conv(m)?;
            unlocated(|| self.app.sessions.set_metadata(id, metadata)).map_err(session_error)?;
        }
        if let Some(p) = body.permissions {
            let permissions = conv(p)?;
            unlocated(|| self.app.sessions.set_permissions(id, permissions)).map_err(session_error)?;
        }
        if let Some(archived) = body.archived {
            let result = unlocated(|| if archived { self.app.sessions.archive(id) } else { self.app.sessions.unarchive(id) });
            result.map_err(session_error)?;
        }
        Ok(())
    }

    /// `Session.fork`.
    pub fn fork_session(&self, id: &str, before: Option<String>) -> Result<api::SessionInfo, ApiError> {
        let parent = self.session(id)?;
        let db = &self.app.db;
        let boundary: Option<String> = db
            .with(|c| {
                use rusqlite::OptionalExtension;
                match &before {
                    Some(b) => c
                        .query_row(
                            "SELECT id FROM session_message WHERE session_id = ? AND id = ? ORDER BY seq DESC LIMIT 1",
                            [id, b.as_str()],
                            |r| r.get(0),
                        )
                        .optional(),
                    None => c
                        .query_row("SELECT id FROM session_message WHERE session_id = ? ORDER BY seq DESC LIMIT 1", [id], |r| r.get(0))
                        .optional(),
                }
            })
            .map_err(defect)?;
        let Some(boundary) = boundary else {
            return Err(match before {
                Some(b) => ApiError::message_not_found(id, b),
                None => ApiError::invalid_request(format!("Cannot fork empty session: {id}")).with_kind("empty_session"),
            });
        };
        let new_id = oc_schema::id::session();
        let instructions = store::instruction_current(db, &parent.id).map_err(defect)?;
        let entries = store::instruction_entries(db, &parent.id, true)
            .map_err(defect)?
            .into_iter()
            .map(|(key, value, removed)| InstructionEntryValue { key, value, removed })
            .collect();
        // The fork route runs outside any location since 2.2, so `session.forked` carries none.
        unlocated(|| {
            self.app.bus.commit_one(SessionEvent::Forked {
                session_id: new_id.clone(),
                parent_id: parent.id.clone(),
                boundary: ForkBoundary {
                    kind: if before.is_some() { ForkBoundaryType::Before } else { ForkBoundaryType::Through },
                    message_id: boundary,
                },
                instructions,
                instruction_entries: Some(entries),
            })
        })
        .map_err(|e| defect_chain(e))?;
        let s = self.session(&new_id).map_err(|_| defect("forked session missing"))?;
        self.session_api(&s)
    }

    /// The `fork` session hook, run in the fork's location once its plugins are active (2.3.0, #63235): the built-in
    /// fork notice plugin admits its notice, then plugins' hooks run. A failure is logged; the fork stays.
    pub async fn fork_hook(&self, id: &str) {
        let result: Result<(), String> = async {
            let (_, loc) = self.session_scope(id).await.map_err(|e| e.to_string())?;
            self.app.plugins.await_activation(&loc.key).await;
            if self.app.plugins.builtin_enabled(&loc.key, oc_core::fork_notice::PLUGIN_ID) {
                oc_core::fork_notice::admit(&self.app.sessions, id).await.map_err(|e| e.to_string())?;
            }
            if self.app.plugins.has_hook(&loc.key, "session.fork", None) {
                self.app.plugins.trigger(&loc.key, "session.fork", json!({ "sessionID": id })).await.map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        .await;
        if let Err(cause) = result {
            tracing::warn!(sessionID = %id, %cause, "fork hook failed");
        }
    }

    /// Prompt preparation (`SessionPrompt.prepare`): attachments and skills.
    pub(crate) async fn prepare_prompt(
        &self,
        loc: &crate::locations::Loc,
        files: Option<Vec<api::PromptInputFileAttachment>>,
        skills: Option<Vec<api::PromptInputSkillAttachment>>,
    ) -> Result<(Option<Vec<FileAttachment>>, Option<Vec<SkillAttachment>>), ApiError> {
        let files = match files {
            Some(files) => {
                let inputs: Vec<oc_core::attachment::Input> = files
                    .into_iter()
                    .map(|f| -> Result<_, ApiError> {
                        Ok(oc_core::attachment::Input {
                            uri: f.uri,
                            source: f.source.map(conv).transpose()?,
                            name: f.name,
                            description: f.description,
                            mention: f.mention.map(conv).transpose()?,
                        })
                    })
                    .collect::<Result<_, _>>()?;
                // `Image.normalize` with the location's `media.image` limits (`ConfigImagePlugin`).
                let settings = oc_config::fold::media_image(&loc.location.entries);
                let limits = oc_tools::tool::ImageLimits {
                    auto_resize: settings.auto_resize,
                    max_width: settings.max_width.min(u32::MAX as u64) as u32,
                    max_height: settings.max_height.min(u32::MAX as u64) as u32,
                    max_base64_bytes: settings.max_base64_bytes,
                };
                let db = self.app.db.clone();
                let out = tokio::task::spawn_blocking(move || {
                    let normalize = |label: &str, data: &str, mime: &str| {
                        oc_tools::image::normalize(label, data, mime, &limits)
                            .map(|n| (n.content, n.mime))
                            .map_err(|e| e.to_string())
                    };
                    let blobs = |hash: &str| db.with(|c| oc_storage::stored::read_blob(c, hash)).ok().flatten();
                    inputs
                        .iter()
                        .map(|i| oc_core::attachment::materialize_with(i, Some(&normalize), Some(&blobs)))
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .map_err(defect)?
                .map_err(|e| ApiError::invalid_request(e.message).with_field("files"))?;
                Some(out)
            }
            None => None,
        };
        let skills = match skills.filter(|s| !s.is_empty()) {
            Some(requested) => {
                let registry = self.skills(loc).await;
                let mut prepared: IndexMap<String, String> = IndexMap::new();
                let mut out = Vec::new();
                for attachment in requested {
                    let mention = attachment.mention.map(conv).transpose()?;
                    if let Some(name) = prepared.get(&attachment.id) {
                        out.push(SkillAttachment { id: attachment.id.clone(), name: name.clone(), text: None, mention });
                        continue;
                    }
                    // Resolves an MCP skill named by its `<server>:<SKILL.md URI>` too, failing with why it couldn't load.
                    let resolved = oc_core::mcp_skills::resolve(&self.app.plugins, &loc.location, &registry, &attachment.id)
                        .await
                        .map_err(|error| ApiError::skill_load(&error.skill, error.to_string()))?;
                    let Some(skill) = resolved else {
                        return Err(ApiError::invalid_request(format!("Skill not found: {}", attachment.id)).with_field("skills"));
                    };
                    prepared.insert(skill.id.clone(), skill.name.clone());
                    let content = oc_core::mcp_skills::skill_instructions(&loc.key, &skill)
                        .await
                        .map_err(|error| ApiError::skill_load(&error.skill, error.to_string()))?;
                    let (id, name, path, extra) = (skill.id.clone(), skill.name.clone(), skill.path.clone(), skill.files.clone());
                    let text = tokio::task::spawn_blocking(move || oc_core::discovery::skill_block(&id, &name, &path, &content, &extra))
                        .await
                        .map_err(defect)?;
                    out.push(SkillAttachment { id: skill.id.clone(), name: skill.name.clone(), text: Some(text), mention });
                }
                Some(out)
            }
            None => None,
        };
        Ok((files, skills))
    }

    pub async fn prompt(&self, id: &str, body: api::SessionPromptBody) -> Result<api::SessionInboxUser, ApiError> {
        let (_, loc) = self.session_scope(id).await?;
        self.require_open(id)?;
        // `SessionPrompt.prepare`: `Plugin.awaitActivation`, then the `session.prompt` hook before
        // attachments are materialised.
        self.app.plugins.await_activation(&loc.key).await;
        // The OpenCode Console plugin's hook: a person's prompt starts the session's watch wake count over.
        oc_core::console_watches::prompted(&loc.key, id);
        // The browser plugin's hook: a subagent's session drops the browser grant it copied from its parent.
        if self.app.plugins.builtin_enabled(&loc.key, oc_core::browser::PLUGIN_ID) {
            self.app.plugins.browsers.prompted(id);
        }
        let mut body = body;
        if self.app.plugins.has_hook(&loc.key, "session.prompt", None) {
            let message_id = body.id.clone().unwrap_or_else(oc_schema::id::message);
            let mut prompt = json!({ "text": body.text });
            if let Some(f) = &body.files {
                prompt["files"] = serde_json::to_value(f).unwrap_or_default();
            }
            if let Some(a) = &body.agents {
                prompt["agents"] = serde_json::to_value(a).unwrap_or_default();
            }
            if let Some(sk) = &body.skills {
                prompt["skills"] = serde_json::to_value(sk).unwrap_or_default();
            }
            let mut event = json!({ "sessionID": id, "messageID": message_id, "prompt": prompt });
            if let Some(m) = &body.metadata {
                event["metadata"] = serde_json::to_value(m).unwrap_or_default();
            }
            event["delivery"] = body.delivery.as_ref().map(|d| serde_json::to_value(d).unwrap_or_default()).unwrap_or(json!("steer"));
            let out = self.app.plugins.trigger(&loc.key, "session.prompt", event).await.map_err(|e| defect(e.to_string()))?;
            let prompt = out.get("prompt").cloned().unwrap_or_default();
            body.id = Some(message_id);
            body.text = prompt.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
            body.files = prompt.get("files").cloned().filter(|v| !v.is_null()).and_then(|v| serde_json::from_value(v).ok());
            body.agents = prompt.get("agents").cloned().filter(|v| !v.is_null()).and_then(|v| serde_json::from_value(v).ok());
            body.skills = prompt.get("skills").cloned().filter(|v| !v.is_null()).and_then(|v| serde_json::from_value(v).ok());
            body.metadata = out.get("metadata").cloned().filter(|v| !v.is_null()).and_then(|v| serde_json::from_value(v).ok());
            body.delivery = out.get("delivery").cloned().and_then(|v| serde_json::from_value(v).ok()).or(body.delivery);
        }
        let (files, skills) = self.prepare_prompt(&loc, body.files, body.skills).await?;
        let input = PromptInput {
            id: body.id.clone(),
            text: body.text,
            files,
            agents: body.agents.map(conv).transpose()?,
            skills,
            metadata: body.metadata.map(conv).transpose()?,
            delivery: delivery(body.delivery),
        };
        let admitted = self.app.sessions.prompt(id, input).await.map_err(|e| match e {
            SessionError::Other(e) if is_lifecycle_conflict(&e) => {
                let mid = body.id.clone().unwrap_or_default();
                ApiError::conflict(format!("Prompt message ID conflicts with an existing durable record: {mid}"), Some(mid))
            }
            other => session_error(other),
        })?;
        if body.resume != Some(false) {
            self.wake(id, Scope::Input);
        }
        from_json(admitted)
    }

    pub async fn synthetic(&self, id: &str, body: api::SessionSyntheticBody) -> Result<api::SessionInboxSynthetic, ApiError> {
        // 2.2.7 (#60801): admitted without booting the session's location.
        self.session(id)?;
        let conflict = |mid: &str| {
            ApiError::conflict(format!("Synthetic input ID conflicts with an existing durable record: {mid}"), Some(mid.to_string()))
        };
        // Outside any Location scope, so the admission's events carry no location.
        let metadata = body.metadata.map(conv).transpose()?;
        let admitted = oc_core::bus::without_location_async(self.app.sessions.synthetic(
            id,
            body.id.clone(),
            body.text,
            body.description,
            metadata,
            delivery(body.delivery),
        ))
        .await
            .map_err(|e| match e {
                SessionError::PromptConflict(mid) => conflict(&mid),
                SessionError::Other(e) if is_lifecycle_conflict(&e) => conflict(body.id.as_deref().unwrap_or_default()),
                other => session_error(other),
            })?;
        if body.resume != Some(false) && self.app.sessions.should_wake_synthetic(id, &admitted) {
            self.wake(id, Scope::Input);
        }
        from_json(admitted)
    }

    pub async fn compact(&self, id: &str, body: api::SessionCompactBody) -> Result<api::SessionInboxCompaction, ApiError> {
        // 2.2.7 (#60801): admitted without booting the session's location.
        let session = self.session(id)?;
        oc_core::session::Sessions::require_open(&session).map_err(session_error)?;
        self.app.sessions.commit_revert(&session).map_err(defect)?;
        let input_id = body.id.unwrap_or_else(oc_schema::id::message);
        let conflict = || {
            ApiError::conflict(
                format!("Compaction input ID conflicts with an existing durable record: {input_id}"),
                Some(input_id.clone()),
            )
        };
        let existing = inbox::list(&self.app.bus, id).map_err(defect)?.into_iter().find(|r| r.id == input_id);
        let row = match existing {
            Some(r) if r.kind == "compaction" => r,
            Some(_) => return Err(conflict()),
            None => {
                let d = delivery(body.delivery).unwrap_or(Delivery::Steer);
                // Outside any Location scope, so the admission's events carry no location.
                oc_core::bus::without_location_async(inbox::admit(
                    &self.app.bus,
                    &self.app.sessions.locks,
                    id,
                    &input_id,
                    "compaction",
                    json!({}),
                    d,
                ))
                .await
                    .map_err(|e| if is_lifecycle_conflict(&e) { conflict() } else { defect_chain(e) })?;
                inbox::list(&self.app.bus, id)
                    .map_err(defect)?
                    .into_iter()
                    .find(|r| r.id == input_id)
                    .ok_or_else(|| defect("admitted compaction missing"))?
            }
        };
        self.wake(id, Scope::Input);
        from_json(row.to_api())
    }

    pub async fn interrupt(&self, id: &str, resume: bool) -> Result<bool, ApiError> {
        // Since 2.2 these session routes look up the session only: they work after its directory is deleted.
        self.session(id)?;
        let Some(c) = self.app.coordinator.get() else { return Ok(false) };
        let interrupted = self.app.stop_execution(id, oc_core::coordinator::Reason::User).await;
        if !resume {
            return Ok(interrupted);
        }
        if let Some(next) = inbox::next_promotable(&self.app.bus, id, Scope::Input).map_err(defect)?
            && (next.delivery == Delivery::Steer || next.kind == "compaction" || next.kind == "move") {
                c.wake(id, Scope::Steer);
            }
        Ok(interrupted)
    }

    pub fn inbox_list(&self, id: &str) -> Result<Vec<api::SessionInboxInfo>, ApiError> {
        self.session(id)?;
        inbox::list(&self.app.bus, id).map_err(defect)?.iter().map(|r| from_json(r.to_api())).collect()
    }

    pub async fn inbox_cancel(&self, id: &str, inbox_id: &str) -> Result<(), ApiError> {
        self.session(id)?;
        match self.app.cancel_inbox(id, inbox_id).await {
            Ok(()) => Ok(()),
            Err(e) if is_lifecycle_conflict(&e) => {
                self.session(id)?;
                Ok(())
            }
            Err(e) => Err(defect_chain(e)),
        }
    }

    pub async fn inbox_update(&self, id: &str, inbox_id: &str, to: api::SessionInboxDelivery) -> Result<(), ApiError> {
        self.session(id)?;
        let d = delivery(Some(to)).unwrap();
        match inbox::set_delivery(&self.app.bus, &self.app.sessions.locks, id, inbox_id, d).await {
            Ok(()) => {}
            Err(e) if is_lifecycle_conflict(&e) => {
                self.session(id)?;
                let name = if d == Delivery::Steer { "steer" } else { "queue" };
                return Err(ApiError::conflict(
                    format!("Pending input cannot change to {name}: {inbox_id}"),
                    Some(inbox_id.to_string()),
                ));
            }
            Err(e) => return Err(defect_chain(e)),
        }
        if d == Delivery::Steer {
            self.wake(id, Scope::Input);
        }
        Ok(())
    }

    /// `Session.move`.
    pub async fn move_session(&self, id: &str, body: api::SessionMoveBody) -> Result<(), ApiError> {
        self.move_session_from(id, body, false).await.map(|_| ())
    }

    /// [`Engine::move_session`]; `running` when the session's own drain moves it (the `opencode.session_move` tool).
    /// The destination's plugins then activate in the background behind that drain: a destination this boots
    /// announces itself once the drain yields, and its directory is returned to finish that boot.
    pub async fn move_session_from(&self, id: &str, body: api::SessionMoveBody, running: bool) -> Result<Option<String>, ApiError> {
        let session = self.session(id)?;
        // Resolved like a tool's path: `~`, `~/` and, on Windows, `~\` expand to the home directory (2.4.3, #66269).
        let directory = oc_tools::file_access::resolve_path(Path::new(&session.location.directory), body.directory.trim(), self.home());
        let dir_s = directory.display().to_string();
        let Ok(meta) = std::fs::metadata(&directory) else {
            return Err(ApiError::invalid_request(format!("Directory does not exist: {dir_s}")));
        };
        if !meta.is_dir() {
            return Err(ApiError::invalid_request(format!("Not a directory: {dir_s}")));
        }
        let project = oc_core::project::resolve_and_persist(&self.app.bus, &directory).await.map_err(defect)?;
        let destination = if running { self.locations.get_activating(&dir_s).await } else { self.locations.get(&dir_s).await };
        if let Err(e) = destination {
            tracing::warn!(directory = dir_s, error = %e, "session move destination unavailable");
            return Err(ApiError::invalid_request(format!("Directory is unavailable: {dir_s}")));
        }
        let subpath = oc_git::paths::relative(&project.directory, &directory).replace('\\', "/");
        let location = LocationRef { directory: dir_s.clone(), workspace_id: None };
        let unavailable = !self.is_active(id) && !std::fs::metadata(&session.location.directory).is_ok_and(|m| m.is_dir());
        // An idle session applies the move directly; only an active execution needs the inbox handoff (#68090).
        let active = self.is_active(id);
        let lock = self.app.sessions.locks.get(id);
        let admitted = {
            let _g = lock.lock().await;
            let latest = self.session(id)?;
            // Recheck activity: an execution can start while the source is probed.
            if (unavailable || !active)
                && latest.location.directory == session.location.directory
                && latest.location.workspace_id == session.location.workspace_id
                && !self.is_active(id)
            {
                // The first turn in the destination reconnects with its provider configuration.
                self.app.model_transport.close(id);
                let mut events: Vec<oc_core::bus::Durable1> = inbox::list(&self.app.bus, id)
                    .map_err(defect)?
                    .into_iter()
                    .filter(|r| r.kind == "move")
                    .map(|r| SessionEvent::InboxCancelled { session_id: id.into(), inbox_id: r.id }.into())
                    .collect();
                events.push(
                    SessionEvent::Moved {
                        session_id: id.into(),
                        location: location.clone(),
                        project_id: project.id.clone(),
                        subpath: Some(subpath),
                    }
                    .into(),
                );
                // `SessionMove` is a global service and the route has no location middleware: no envelope location.
                unlocated(|| self.app.bus.commit(events)).map_err(|e| defect_chain(e))?;
                self.app.settle_moved(id, &latest.location, &location);
                false
            } else {
                let payload = json!({"location": {"directory": dir_s}, "projectID": project.id, "subpath": subpath});
                self.app
                    .bus
                    .commit_one(SessionEvent::InboxEnqueued {
                        session_id: id.into(),
                        inbox_id: oc_schema::id::message(),
                        item: InboxItem { kind: "move".into(), payload, delivery: delivery(body.delivery).unwrap_or(Delivery::Steer) },
                    })
                    .map_err(|e| defect_chain(e))?;
                true
            }
        };
        if admitted {
            self.wake(id, Scope::Input);
        }
        // Its subagents in the same workspace move with it (2.4.3, #66215); one that can't is left where it is.
        let children: Vec<(String, Option<String>)> = self
            .app
            .db
            .with(|c| {
                let mut s = c.prepare(
                    "SELECT id, workspace_id FROM session_v2 WHERE directory = ? AND parent_id = ? ORDER BY time_updated DESC, id DESC",
                )?;
                let rows = s.query_map(rusqlite::params![session.location.directory, id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
                rows
            })
            .map_err(defect)?;
        for (child, workspace) in children {
            if workspace != session.location.workspace_id {
                continue;
            }
            let body = api::SessionMoveBody { directory: dir_s.clone(), delivery: body.delivery.clone() };
            if let Err(error) = Box::pin(self.move_session_from(&child, body, running)).await {
                tracing::warn!(session = child, ?error, "session move did not reach child");
            }
        }
        Ok((running && self.locations.activating(&dir_s)).then_some(dir_s))
    }

    // ---- messages -------------------------------------------------------------------------

    pub fn message_get(&self, id: &str, message_id: &str) -> Result<api::SessionMessageInfo, ApiError> {
        self.session(id)?;
        match store::message(&self.app.db, message_id).map_err(defect)? {
            Some((sid, row)) if sid == id => decode_live_message(&row),
            _ => Err(ApiError::message_not_found(id, message_id)),
        }
    }

    pub fn message_list(&self, req: oc_server::SessionMessageListRequest) -> Result<Vec<api::SessionMessageInfo>, ApiError> {
        self.session(&req.session_id)?;
        let asc = matches!(req.order, api::SessionMessageListOrder::Asc);
        let kind = req.r#type.and_then(|t| serde_json::to_value(t).ok().and_then(|v| v.as_str().map(str::to_string)));
        let cursor = req.cursor.as_ref().map(|c| (c.id.as_str(), c.direction));
        let rows = store::messages(&self.app.db, &req.session_id, Some(req.limit), asc, kind.as_deref(), cursor).map_err(defect)?;
        rows.iter().map(decode_live_message).collect()
    }

    pub fn context(&self, id: &str) -> Result<Vec<api::SessionMessageInfo>, ApiError> {
        self.session(id)?;
        store::context(&self.app.db, id).map_err(defect)?.iter().map(decode_message).collect()
    }

    // ---- context usage (2.4.6, #68429) ---------------------------------------------------------

    /// The active epoch of a session and what its location knows (`withLiveLocation`): a live location gives the
    /// session's own selection, its model's catalog entry and the compaction buffer; otherwise the prompt is
    /// rebuilt from stored values. A location is never booted to answer.
    async fn context_usage_input(&self, id: &str) -> Result<(oc_core::context_usage::Loaded, oc_core::context_usage::Environment), ApiError> {
        let session = self.session(id)?;
        let db = self.app.db.clone();
        let session_id = id.to_string();
        let loaded = tokio::task::spawn_blocking(move || oc_core::context_usage::load(&db, &session_id))
            .await
            .map_err(defect)?
            .map_err(defect_chain)?
            .ok_or_else(|| ApiError::session_not_found(id))?;
        let global = &self.app.global;
        let mut env = oc_core::context_usage::Environment {
            paths: oc_core::context_usage::GlobalPaths {
                home: global.home.display().to_string(),
                config: global.config.display().to_string(),
            },
            ..Default::default()
        };
        let Some(runner) = &self.runner else { return Ok((loaded, env)) };
        if !self.locations.is_live(&session.location.directory) {
            return Ok((loaded, env));
        }
        let Ok(location) = runner.location(&session.location.directory).await else { return Ok((loaded, env)) };
        if let Some(model) = &loaded.model
            && let Ok(catalog) = runner.models.catalog_at(&location.entries, Some(&location.key)).await
            && let Some(info) = catalog.model(&model.provider_id, &model.id)
        {
            env.model = Some((info.name.clone(), info.limit.context, info.limit.input));
            env.family = info.family.clone();
        }
        env.buffer = oc_core::compaction::Settings::from_entries(&location.entries).buffer;
        // `SessionContext.select` only answers for the location the session is in.
        if oc_core::location::canonical_directory(&loaded.directory) == oc_core::location::canonical_directory(&location.key)
            && let Ok(sel) = runner.select(id).await
        {
            let tools = runner.selection_tools(&sel).into_iter().map(|d| (d.name, d.description, d.input_schema)).collect();
            env.live = Some(oc_core::context_usage::LiveSelection {
                agent_id: sel.agent.id.clone(),
                agent_system: sel.agent.system.clone(),
                sources: sel.sources.clone(),
                tools,
            });
        }
        Ok((loaded, env))
    }

    /// `experimental.session.contextUsage`
    pub async fn context_usage(&self, id: &str, top_items: Option<i64>, include_text: bool) -> Result<api::SessionContextUsageInfo, ApiError> {
        let (loaded, env) = self.context_usage_input(id).await?;
        from_json(serde_json::to_value(oc_core::context_usage::usage(&loaded, &env, top_items, include_text)).map_err(defect)?)
    }

    /// `experimental.session.contextRaw`
    pub async fn context_raw(&self, id: &str, include_prompt: bool) -> Result<api::SessionContextUsageRawInfo, ApiError> {
        let (loaded, env) = self.context_usage_input(id).await?;
        from_json(serde_json::to_value(oc_core::context_usage::raw(&loaded, &env, include_prompt)).map_err(defect)?)
    }

    // ---- revert -----------------------------------------------------------------------------

    pub async fn revert_stage(&self, id: &str, message_id: &str, files: Option<bool>) -> Result<api::SessionRevert, ApiError> {
        let (session, loc) = self.session_scope(id).await?;
        if self.is_active(id) {
            return Err(ApiError::session_busy(id));
        }
        tracing::info!(session = id, message = message_id, ?files, "session.revert.stage");
        let snapshots = &loc.snapshots;
        // plan: files touched by assistant steps after the boundary, first start snapshot wins.
        let boundary = store::message_seq(&self.app.db, id, message_id).map_err(defect)?;
        let Some(boundary) = boundary else { return Err(ApiError::message_not_found(id, message_id)) };
        // A metadata-only stage (`files: false`) plans no files and takes no git snapshot (2.6.4, #72170).
        let revert_files = files != Some(false);
        let mut next: IndexMap<String, String> = IndexMap::new();
        for row in if revert_files { store::rows_of_types(&self.app.db, id, &["assistant"]).map_err(defect)? } else { Vec::new() } {
            if row.seq <= boundary {
                continue;
            }
            let data = row.data();
            let Some(start) = data.pointer("/snapshot/start").and_then(Value::as_str) else { continue };
            for file in data.pointer("/snapshot/files").and_then(Value::as_array).into_iter().flatten() {
                if let Some(f) = file.as_str() {
                    next.entry(f.to_string()).or_insert_with(|| start.to_string());
                }
            }
        }
        // `beforeRestore` (2.4.6): the session's background Code Mode REPL scripts are cancelled and its REPL forgotten
        // before any file is captured or restored. Besides the runs the REPL knows went to the background, a running
        // background `codemode` job of this session that is a live REPL run counts too, however it got there (2.5.1,
        // #69185).
        let repl = oc_core::codemode_repl::global();
        let active: std::collections::HashSet<String> = repl.active_runs(id, None).into_iter().collect();
        let mut runs: IndexMap<String, ()> = repl.background_runs(id).into_iter().map(|run| (run, ())).collect();
        for recovery in self.app.jobs.running_background() {
            if let oc_tools::host::JobRecovery::Codemode { session_id, job_id } = recovery
                && session_id == id
                && active.contains(&job_id)
            {
                runs.insert(job_id, ());
            }
        }
        for run in runs.keys() {
            self.app.jobs.cancel(run);
        }
        repl.forget(id);
        let original = match session.revert.as_ref().and_then(|r| r.snapshot.clone()) {
            Some(s) => Some(oc_git::git::TreeId(s)),
            None if revert_files => snapshots.capture().await,
            None => None,
        };
        let mut restore: IndexMap<String, String> = IndexMap::new();
        if let Some(o) = &original {
            for f in session.revert.as_ref().and_then(|r| r.files.as_ref()).into_iter().flatten() {
                restore.insert(f.file.clone(), o.0.clone());
            }
        }
        if revert_files {
            for (f, t) in &next {
                restore.insert(f.clone(), t.clone());
            }
        }
        let snapshot_err = |e: oc_git::SnapshotError| ApiError::unknown(format!("failed to stage session revert ({id}): {e}"));
        if !restore.is_empty() {
            let plan: Vec<(String, oc_git::git::TreeId)> = restore.into_iter().map(|(f, t)| (f, oc_git::git::TreeId(t))).collect();
            snapshots.restore(&plan).await.map_err(snapshot_err)?;
        }
        let diffs = match &original {
            Some(o) if revert_files => {
                let to = snapshots.capture().await.unwrap_or_else(|| o.clone());
                snapshots.diff(o, &to, None, Some(next.keys().cloned().collect())).await.map_err(snapshot_err)?
            }
            _ => vec![],
        };
        let revert = Revert {
            message_id: message_id.to_string(),
            part_id: None,
            snapshot: if revert_files { original.map(|o| o.0) } else { None },
            files: Some(diffs),
        };
        self.app
            .bus
            .commit_one(SessionEvent::RevertStaged { session_id: id.into(), revert: revert.clone() })
            .map_err(|e| defect_chain(e))?;
        conv(&revert)
    }

    pub async fn revert_clear(&self, id: &str) -> Result<(), ApiError> {
        let (session, loc) = self.session_scope(id).await?;
        if self.is_active(id) {
            return Err(ApiError::session_busy(id));
        }
        tracing::info!(session = id, "session.revert.clear");
        if let Some(revert) = &session.revert {
            if let Some(original) = &revert.snapshot {
                let plan: Vec<(String, oc_git::git::TreeId)> = revert
                    .files
                    .iter()
                    .flatten()
                    .map(|f| (f.file.clone(), oc_git::git::TreeId(original.clone())))
                    .collect();
                loc.snapshots
                    .restore(&plan)
                    .await
                    .map_err(|e| ApiError::unknown(format!("failed to clear session revert ({id}): {e}")))?;
            }
            self.app.bus.commit_one(SessionEvent::RevertCleared { session_id: id.into() }).map_err(|e| defect_chain(e))?;
        }
        self.wake(id, Scope::Input);
        Ok(())
    }

    pub async fn revert_commit(&self, id: &str) -> Result<(), ApiError> {
        let session = self.session(id)?;
        if self.is_active(id) {
            return Err(ApiError::session_busy(id));
        }
        tracing::info!(session = id, "session.revert.commit");
        // The route runs outside any location since 2.2 (unlike a commit staged by the next prompt).
        unlocated(|| self.app.sessions.commit_revert(&session)).map_err(|e| defect_chain(e))
    }

    /// `SessionDiff.turn`.
    pub async fn diff(&self, id: &str, from: Option<String>, to: Option<String>, context: Option<i64>) -> Result<Vec<api::FileDiffInfo>, ApiError> {
        let session = self.session(id)?;
        let db = &self.app.db;
        // Only `seq`s and point lookups by id: the `(session_id, type, seq)` index answers these
        // without reading message rows, which can be megabytes each.
        let users = store::seqs_of_type(db, id, "user").map_err(defect)?;
        let markers = store::seqs_of_type(db, id, "idle").map_err(defect)?;
        let resolve = |field: &str, mid: &str| -> Result<(String, i64), ApiError> {
            let (row_id, kind, seq) =
                store::message_ref(db, id, mid).map_err(defect)?.ok_or_else(|| ApiError::message_not_found(id, mid))?;
            if kind != "user" {
                return Err(ApiError::invalid_request(format!("Message {mid} is not a user message")).with_field(field));
            }
            Ok((row_id, seq))
        };
        let anchor = match &from {
            Some(f) => resolve("from", f)?,
            None => match store::last_of_type(db, id, "user").map_err(defect)? {
                Some(user) => user,
                None => return Ok(vec![]),
            },
        };
        let last = match &to {
            Some(t) => resolve("to", t)?,
            None => anchor.clone(),
        };
        if last.1 < anchor.1 {
            return Err(ApiError::invalid_request(format!("Message {} precedes {}", last.0, anchor.0)).with_field("to"));
        }
        // Without any marker, history predates idle markers and a prompt's turn ends at the next prompt.
        let legacy = markers.is_empty();
        let opened = markers.iter().rev().find(|seq| **seq < anchor.1).copied().unwrap_or(-1);
        let start = if legacy { anchor.1 } else { users.iter().find(|seq| **seq > opened).copied().unwrap_or(anchor.1) };
        let end = if legacy {
            users.iter().find(|seq| **seq > last.1).copied()
        } else {
            markers.iter().find(|seq| **seq > last.1).copied()
        };
        let steps = store::diff_steps(db, id, start, end).map_err(defect)?;
        let (Some(first), Some(final_)) = (steps.first(), steps.last()) else { return Ok(vec![]) };
        let Some(from_tree) = steps.iter().find_map(|s| s.start.clone().filter(|tree| !tree.is_empty())) else {
            return Ok(vec![]);
        };
        let switches = store::location_switches(db, id).map_err(defect)?;
        if switches.iter().any(|(seq, _, _)| *seq > first.seq && *seq < final_.seq) {
            return Err(ApiError::invalid_request("Turn range spans a location change").with_field("to"));
        }
        let directory_of = |location: &Option<String>| {
            location
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .and_then(|value| value.get("directory").and_then(Value::as_str).map(str::to_string))
        };
        let before = switches.iter().rev().find(|(seq, _, _)| *seq < first.seq).and_then(|(_, location, _)| directory_of(location));
        let after = switches.iter().find(|(seq, _, _)| *seq > first.seq).and_then(|(_, _, previous)| directory_of(previous));
        let directory = before.or(after).unwrap_or_else(|| session.location.directory.clone());
        let recorded = steps.iter().rev().find_map(|s| s.end.clone().filter(|tree| !tree.is_empty()));
        let loc = self.locations.get(&directory).await?;
        let running = self.is_active(id) && !final_.completed;
        let to_tree = if running { loc.snapshots.capture().await.map(|t| t.0).or(recorded) } else { recorded };
        let Some(to_tree) = to_tree else { return Ok(vec![]) };
        let diffs = loc
            .snapshots
            .diff(
                &oc_git::git::TreeId(from_tree),
                &oc_git::git::TreeId(to_tree),
                Some(context.map(|c| c.max(0) as u64).unwrap_or(oc_git::patch::PATCH_CONTEXT_LINES)),
                None,
            )
            .await
            .map_err(|e| ApiError::unknown(format!("failed to diff session turn ({id}): {e}")))?;
        conv(diffs)
    }

    // ---- instruction entries ---------------------------------------------------------------

    pub async fn instruction_list(&self, id: &str) -> Result<Vec<api::InstructionEntryInfo>, ApiError> {
        self.session(id)?;
        store::instruction_entries(&self.app.db, id, false)
            .map_err(defect)?
            .into_iter()
            .map(|(key, value, _)| from_json(json!({"key": key, "value": value.unwrap_or(Value::Null)})))
            .collect()
    }

    pub async fn instruction_put(&self, id: &str, key: &str, value: Value) -> Result<(), ApiError> {
        self.session(id)?;
        const MAX: i64 = 256 * 1024;
        let actual = value.to_string().len() as i64;
        if actual > MAX {
            return Err(ApiError::instruction_entry_too_large(
                actual,
                MAX,
                format!("Instruction entry value is {actual} bytes; the limit is {MAX} bytes"),
            ));
        }
        store::instruction_put(&self.app.db, id, key, &value).map_err(defect)
    }

    pub async fn instruction_remove(&self, id: &str, key: &str) -> Result<(), ApiError> {
        self.session(id)?;
        store::instruction_remove(&self.app.db, id, key).map_err(defect)
    }

    // ---- skills / commands --------------------------------------------------------------------

    pub async fn activate_skill(&self, id: &str, skill_id: &str, resume: Option<bool>) -> Result<(), ApiError> {
        let (_, loc) = self.session_scope(id).await?;
        self.require_open(id)?;
        let skills = self.skills(&loc).await;
        let Some(skill) = skills.into_iter().find(|s| s.id == skill_id) else {
            return Err(ApiError::skill_not_found(skill_id));
        };
        let text = oc_core::mcp_skills::skill_instructions(&loc.key, &skill).await.map_err(|error| ApiError::skill_load(&error.skill, error.to_string()))?;
        self.app
            .bus
            .commit_one(SessionEvent::SkillActivated { session_id: id.into(), id: skill.id, name: skill.name, text })
            .map_err(|e| defect_chain(e))?;
        if resume != Some(false)
            && let Some(c) = self.app.coordinator.get().cloned() {
                let key = id.to_string();
                tokio::spawn(async move {
                    c.run(&key).await;
                });
            }
        Ok(())
    }

    pub async fn command(&self, id: &str, body: api::SessionCommandBody) -> Result<(), ApiError> {
        let (session, loc) = self.session_scope(id).await?;
        // `SessionCommand.execute`: `Plugin.awaitActivation`, then `Command.execute`.
        self.app.plugins.await_activation(&loc.key).await;
        let commands = self.commands(&loc).await;
        let Some((_, def)) = commands.get(&body.name).filter(|(_, def)| confined_command(&session, def)) else {
            return Err(ApiError::command_not_found(&body.name, format!("Command not found: {}", body.name)));
        };
        if let crate::catalog::CommandDef::Plugin(handle) = def {
            let mut prompt = json!({ "text": body.text });
            if let Some(f) = &body.files {
                prompt["files"] = serde_json::to_value(f).unwrap_or_default();
            }
            if let Some(a) = &body.agents {
                prompt["agents"] = serde_json::to_value(a).unwrap_or_default();
            }
            if let Some(sk) = &body.skills {
                prompt["skills"] = serde_json::to_value(sk).unwrap_or_default();
            }
            let delivery = body.delivery.as_ref().map(|d| serde_json::to_value(d).unwrap_or_default()).unwrap_or(json!("steer"));
            let invocation = json!({ "sessionID": id, "prompt": prompt, "delivery": delivery });
            return self.app.plugins.execute_command(&loc.key, handle, invocation).await.map_err(|message| {
                tracing::error!(command = body.name, error = message, "command execution failed");
                ApiError::command_execution(&body.name, message)
            });
        }
        self.run_command(id, session, loc.clone(), def, body).await
    }

    /// A native command invoked by a plugin through its `rs:command.<name>` handle.
    pub async fn native_command(&self, _directory: &str, name: &str, invocation: Value) -> Result<(), ApiError> {
        let id = invocation.get("sessionID").and_then(Value::as_str).unwrap_or_default().to_string();
        let (session, loc) = self.session_scope(&id).await?;
        let commands = self.native_commands(&loc).await;
        let Some((_, def)) = commands.get(name).filter(|(_, def)| confined_command(&session, def)) else {
            return Err(ApiError::command_not_found(name, format!("Command not found: {name}")));
        };
        let prompt = invocation.get("prompt").cloned().unwrap_or_default();
        let body = api::SessionCommandBody {
            name: name.to_string(),
            text: prompt.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            files: prompt.get("files").cloned().and_then(|v| serde_json::from_value(v).ok()),
            agents: prompt.get("agents").cloned().and_then(|v| serde_json::from_value(v).ok()),
            skills: prompt.get("skills").cloned().and_then(|v| serde_json::from_value(v).ok()),
            delivery: invocation.get("delivery").cloned().and_then(|v| serde_json::from_value(v).ok()),
        };
        self.run_command(&id, session, loc.clone(), def, body).await
    }

    async fn run_command(
        &self,
        id: &str,
        session: oc_schema::types::SessionInfo,
        loc: Arc<crate::locations::Loc>,
        def: &crate::catalog::CommandDef,
        body: api::SessionCommandBody,
    ) -> Result<(), ApiError> {
        let name = body.name.clone();
        let failed = |message: String| {
            tracing::error!(command = name, error = message, "command execution failed");
            ApiError::command_execution(&name, message)
        };
        let project_dir = loc.project_directory().display().to_string();
        let mut agent_switch: Option<String> = None;
        let mut model_switch: Option<ModelRef> = None;
        let text = match def {
            crate::catalog::CommandDef::Plugin(_) => return Err(failed("Plugin commands run in the plugin host".into())),
            crate::catalog::CommandDef::Goal => return self.goal_command(id, body).await.map_err(failed),
            crate::catalog::CommandDef::Automation => oc_core::automation::COMMAND_TEMPLATE.replace("$ARGUMENTS", body.text.trim()),
            crate::catalog::CommandDef::Init => {
                crate::catalog::append(&crate::catalog::PROMPT_INITIALIZE.replace("${path}", &project_dir), &body.text)
            }
            crate::catalog::CommandDef::Review => {
                crate::catalog::append(&crate::catalog::PROMPT_REVIEW.replace("${path}", &project_dir), &body.text)
            }
            crate::catalog::CommandDef::Mcp(prompt) => {
                let command = crate::catalog::mcp_command_name(&prompt.server, &prompt.name);
                if let Some(usage) = oc_mcp::naming::missing_prompt_arguments(&command, &prompt.arguments, &body.text) {
                    return Err(failed(usage));
                }
                // Optional arguments the user left out are omitted, not sent as empty strings.
                let map = oc_mcp::naming::prompt_arguments(&prompt.arguments, &body.text);
                let manager = self.mcp(&loc).await.ok_or_else(|| failed("MCP is not available".into()))?;
                let result = manager.prompt(&prompt.server, &prompt.name, Some(map)).await.map_err(|e| match e {
                    oc_mcp::ManagerError::Other(message) => {
                        failed(oc_mcp::naming::prompt_failed(&prompt.server, &prompt.name, &message))
                    }
                    e => failed(e.to_string()),
                })?;
                let Some(result) = result else {
                    return Err(failed(format!("MCP prompt not found: {}:{}", prompt.server, prompt.name)));
                };
                oc_mcp::naming::prompt_result_text(&result)
            }
            crate::catalog::CommandDef::Config(command) => {
                let agent = command.agent.clone();
                let agents = self.agents(&loc).await;
                let agent_info = agent.as_ref().and_then(|a| agents.items.get(a)).cloned();
                if let Some(a) = &agent
                    && agent_info.is_none() {
                        return Err(failed(format!("Agent not found: {a}")));
                    }
                let model = match &command.model {
                    Some(m) => Some(ModelRef { id: m.model.clone(), provider_id: m.provider_id.clone(), variant: m.variant.clone() }),
                    None => agent_info.as_ref().and_then(|a| a.model.clone()),
                };
                let subagent = command.subagent.or(command.subtask).unwrap_or(false)
                    || agent_info.as_ref().is_some_and(|a| a.mode == oc_core::agent::Mode::Subagent);
                let shell = crate::catalog::template_shell(&loc);
                let cwd = loc.directory().to_path_buf();
                let text = oc_config::template::evaluate(&command.template, &body.text, |source| {
                    let shell = shell.clone();
                    let cwd = cwd.clone();
                    async move {
                        let out = tokio::process::Command::new(&shell)
                            .arg("-c")
                            .arg(&source)
                            .current_dir(&cwd)
                            .stdin(std::process::Stdio::null())
                            .output()
                            .await
                            .map_err(|e| e.to_string())?;
                        let mut bytes = out.stdout;
                        bytes.extend(out.stderr);
                        Ok(String::from_utf8_lossy(&bytes).into_owned())
                    }
                })
                .await
                .map_err(failed)?;
                if subagent {
                    let description = command.description.clone().unwrap_or_else(|| name.clone());
                    return self
                        .subagent_command(&loc, &session, agent, model, description, text, body)
                        .await
                        .map_err(|e| match e {
                            e @ ApiError::Typed { .. } => e,
                            other => failed(other.to_string()),
                        });
                }
                if let Some(a) = agent.filter(|a| session.agent.as_deref() != Some(a)) {
                    agent_switch = Some(a);
                }
                model_switch = model;
                text
            }
        };
        if let Some(a) = agent_switch {
            self.app.sessions.switch_agent(id, &a).map_err(session_error)?;
        }
        if let Some(m) = model_switch {
            self.app.sessions.switch_model(id, m).map_err(session_error)?;
        }
        let prompt = api::SessionPromptBody {
            id: None,
            text,
            files: body.files,
            agents: body.agents,
            skills: body.skills,
            metadata: None,
            delivery: body.delivery,
            resume: None,
        };
        self.prompt(id, prompt).await.map(|_| ()).map_err(|e| match e {
            e @ ApiError::Typed { .. } => e,
            other => failed(other.to_string()),
        })
    }

    /// `Session.background`: moves backgroundable jobs; without a job service nothing is running.
    /// `Session.background`: move blocking jobs into background observation and tell the model.
    pub async fn background(&self, id: &str) -> Result<(), ApiError> {
        self.session(id)?;
        let jobs = self.app.jobs.background_all(id, None);
        if jobs.is_empty() {
            return Ok(());
        }
        // A backgrounded script that is a live REPL run is marked at once, before any waiter handles the move, so a
        // revert cancels it (2.5.1, #69185).
        let repl = oc_core::codemode_repl::global();
        let active: std::collections::HashSet<String> = repl.active_runs(id, None).into_iter().collect();
        for job in &jobs {
            if job.kind == oc_core::codemode_job::KIND && active.contains(&job.id) {
                repl.mark_background(id, &job.id);
            }
        }
        let mut lines = vec![
            "User requested that active blocking work be moved to the background.".to_string(),
            String::new(),
            "Backgrounded work:".to_string(),
        ];
        for job in &jobs {
            let title = job.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| job.id.clone());
            lines.push(format!("- {}: {}", job.kind, title));
        }
        lines.push(String::new());
        lines.push("The backgrounded work is still unfinished. Move on to other work if you can. If there is nothing else useful to do, finish your response. Do not wait, sleep, poll, or report the backgrounded work as complete until a later completion notification is added to the conversation.".to_string());
        // The route runs outside any location since 2.2, so the admitted input's events carry none.
        let admitted = oc_core::bus::without_location_async(self.app.sessions.synthetic(id, None, lines.join("\n"), None, None, None))
            .await
            .map_err(session_error)?;
        if self.app.sessions.should_wake_synthetic(id, &admitted) {
            self.wake(id, Scope::Input);
        }
        Ok(())
    }

    /// The `goal` command (`GoalPlugin` `execute`): admit what it asks for through the session API
    /// (`ctx.session.prompt` / `ctx.session.synthetic`), then write the goal.
    async fn goal_command(&self, id: &str, body: api::SessionCommandBody) -> Result<(), String> {
        let Some(runner) = self.runner.clone() else { return Err("Session runner is not available".into()) };
        let attached = body.files.as_ref().is_some_and(|f| !f.is_empty())
            || body.agents.as_ref().is_some_and(|a| !a.is_empty())
            || body.skills.as_ref().is_some_and(|s| !s.is_empty());
        let error = |e: ApiError| e.to_string();
        let text = body.text.clone();
        let admitting = runner.clone();
        // The goal is written only once its message is admitted, under the goal's lock (2.6.4, #72057).
        runner
            .goal_command_with(id, &text, attached, |admit| async move {
                match admit {
                    oc_core::goal::Admit::None => Ok(()),
                    oc_core::goal::Admit::Prompt { text, metadata } => {
                        let prompt = api::SessionPromptBody {
                            id: None,
                            text,
                            files: body.files,
                            agents: body.agents,
                            skills: body.skills,
                            metadata: Some(from_json(Value::Object(metadata)).map_err(error)?),
                            delivery: body.delivery,
                            resume: None,
                        };
                        self.prompt(id, prompt).await.map(|_| ()).map_err(error)
                    }
                    oc_core::goal::Admit::Synthetic { text, description, metadata, delivery } => {
                        let delivery = if delivery { self::delivery(body.delivery) } else { None };
                        admitting.goal_synthetic(id, text, description, metadata, delivery).await.map_err(|e| e.to_string())
                    }
                }
            })
            .await
    }

    /// Config command run as a subagent: child session + background `SubagentJob`.
    #[allow(clippy::too_many_arguments)]
    async fn subagent_command(
        &self,
        loc: &crate::locations::Loc,
        parent: &SessionInfo,
        agent: Option<String>,
        model: Option<ModelRef>,
        description: String,
        text: String,
        body: api::SessionCommandBody,
    ) -> Result<(), ApiError> {
        let wanted = agent.clone().or(parent.agent.clone());
        let selected = self
            .agents(loc)
            .await
            .select(wanted.as_deref())
            .cloned()
            .ok_or_else(|| ApiError::defect(format!("Agent not found: {}", wanted.unwrap_or_default())))?;
        let child = self
            .app
            .sessions
            .create(CreateInput {
                parent_id: Some(parent.id.clone()),
                title: Some(description.clone()),
                agent: Some(selected.id.clone()),
                model: model.or(selected.model.clone()).or(parent.model.clone()),
                ..Default::default()
            })
            .await
            .map_err(session_error)?;
        let prompt = api::SessionPromptBody {
            id: None,
            text: [oc_config::sources::SUBAGENT_PREFIX, &text].join("\n"),
            files: body.files,
            agents: body.agents,
            skills: body.skills,
            metadata: None,
            delivery: None,
            resume: Some(false),
        };
        self.prompt(&child.id, prompt).await?;
        let recovery = oc_tools::host::JobRecovery::Subagent {
            parent_session_id: parent.id.clone(),
            child_session_id: child.id.clone(),
            agent: selected.id.clone(),
            description,
            outstanding: None,
            after_seq: None,
        };
        oc_core::job::start_subagent(&self.app, recovery, None, false);
        Ok(())
    }

    pub fn set_environment(&self, id: &str, variables: IndexMap<String, String>) -> Result<(), ApiError> {
        self.session(id)?;
        self.app.environments.lock().insert(id.to_string(), variables.into_iter().collect());
        Ok(())
    }
}

/// `{type:"running"}` map of active drains.
pub fn active_map(ids: Vec<String>) -> Map<String, Value> {
    ids.into_iter().map(|id| (id, json!({"type": "running"}))).collect()
}

/// Whether `def` is a command in `session`'s environment: `/automation` is not registered in a workspace environment,
/// since automations target the server location (2.4.5, #67211).
fn confined_command(session: &oc_schema::types::SessionInfo, def: &crate::catalog::CommandDef) -> bool {
    !(session.location.workspace_id.is_some() && matches!(def, crate::catalog::CommandDef::Automation))
}
