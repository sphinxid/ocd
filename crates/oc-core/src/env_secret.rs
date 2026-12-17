//! Write-only environment secrets (2.5.1 #68325, `core/src/env-secret.ts`, `env-secret/instructions.ts`,
//! `tool/plugin/env-secret.ts`), behind the opt-in `env_secrets` flag (off even with `all`).
//!
//! The store keeps each value in the `env_secret` table (migration 75) as upstream does, in plain text, global or per
//! project (a project's value overrides the global one of the same name). Nothing returns a value: the routes list
//! names, scopes and times only. With the flag on at a location:
//! - the built-in `opencode.tool.env-secret` plugin injects the values into every shell command's environment
//!   (`shell.create.before`), scrubs them from every tool result and failure (`tool.execute.after`) and registers
//!   `request_secret`, which asks the user to add a secret through a form;
//! - the shell service scrubs them from command output (its pages and results);
//! - `core/secrets` tells the model which secrets are set.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use oc_tools::redact::Redactor;
use oc_tools::tool::{DefinitionContext, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult};
use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};

use crate::bus::Bus;
use crate::instructions::{Read, Source};

/// The built-in plugin that injects, scrubs and registers `request_secret`.
pub const PLUGIN_ID: &str = "opencode.tool.env-secret";
pub const FLAG: &str = "env_secrets";
pub const EVENT: &str = "env_secret.updated";
pub const TOOL: &str = "request_secret";

/// Names a secret can't take: they would change how every command runs, or opencode's own settings.
const RESERVED_NAMES: [&str; 15] = [
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "IFS",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "NODE_OPTIONS",
    "BUN_OPTIONS",
    "OPENCODE_SESSION_ID",
    "OPENCODE_PASSWORD",
    "OPENCODE_FLAGS",
    "OPENCODE_CONFIG",
];

/// `EnvSecret.InvalidError`: what a set or remove refused, and the input field at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub message: String,
    pub field: Option<&'static str>,
}

impl Invalid {
    fn new(field: &'static str, message: impl Into<String>) -> Invalid {
        Invalid { message: message.into(), field: Some(field) }
    }
}

/// A store failure: a refused input, or the database.
#[derive(Debug)]
pub enum Error {
    Invalid(Invalid),
    Store(anyhow::Error),
}

impl From<Invalid> for Error {
    fn from(invalid: Invalid) -> Error {
        Error::Invalid(invalid)
    }
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Error {
        Error::Store(error)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Invalid(invalid) => f.write_str(&invalid.message),
            Error::Store(error) => write!(f, "{error}"),
        }
    }
}

/// `EnvSecret.Summary`: a stored secret without its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub project_id: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
}

impl Summary {
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("name".into(), json!(self.name));
        out.insert("scope".into(), json!(self.scope));
        if let Some(project) = &self.project_id {
            out.insert("projectID".into(), json!(project));
        }
        out.insert("timeCreated".into(), json!(self.time_created));
        out.insert("timeUpdated".into(), json!(self.time_updated));
        Value::Object(out)
    }

    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Summary> {
        Ok(Summary {
            id: r.get("id")?,
            name: r.get("name")?,
            scope: r.get("scope")?,
            project_id: r.get("project_id")?,
            time_created: r.get("time_created")?,
            time_updated: r.get("time_updated")?,
        })
    }
}

fn scope_key(scope: &str, project_id: Option<&str>) -> String {
    if scope == "global" { "global".into() } else { format!("project:{}", project_id.unwrap_or("undefined")) }
}

fn validate_scope(scope: &str, project_id: Option<&str>) -> Result<(), Invalid> {
    if scope == "project" && project_id.is_none_or(str::is_empty) {
        return Err(Invalid::new("projectID", "projectID is required for project-scoped secrets"));
    }
    if scope == "global" && project_id.is_some() {
        return Err(Invalid::new("projectID", "projectID must be omitted for global secrets"));
    }
    Ok(())
}

/// `EnvSecret.Service`: the store, its update events and a redactor per project.
pub struct EnvSecrets {
    db: oc_storage::Database,
    bus: Bus,
    redactors: Mutex<HashMap<String, Arc<Redactor>>>,
    /// Values rotated or removed while this server runs, by scope key, so retained shell output files stay scrubbed.
    retired: Mutex<HashMap<String, Vec<(String, String)>>>,
}

impl EnvSecrets {
    pub fn new(db: oc_storage::Database, bus: Bus) -> EnvSecrets {
        EnvSecrets { db, bus, redactors: Mutex::new(HashMap::new()), retired: Mutex::new(HashMap::new()) }
    }

    fn remember_retired(&self, key: &str, name: &str, value: &str) {
        let mut retired = self.retired.lock();
        let current = retired.entry(key.to_string()).or_default();
        if !current.iter().any(|(n, v)| n == name && v == value) {
            current.push((name.to_string(), value.to_string()));
        }
    }

    fn invalidate(&self, scope: &str, project_id: Option<&str>) {
        if scope == "global" {
            self.redactors.lock().clear();
        } else if let Some(project) = project_id {
            self.redactors.lock().remove(project);
        }
    }

    /// `list`: the stored secrets' summaries, by name, scope and creation. `scope` filters; a project alone lists the
    /// global secrets and that project's.
    pub fn list(&self, project_id: Option<&str>, scope: Option<&str>) -> anyhow::Result<Vec<Summary>> {
        let (condition, params): (&str, Vec<String>) = match (scope, project_id) {
            (Some("global"), _) => ("WHERE scope = 'global'", vec![]),
            (Some("project"), Some(project)) => ("WHERE scope = 'project' AND project_id = ?", vec![project.to_string()]),
            (Some("project"), None) => ("WHERE scope = 'project'", vec![]),
            (_, Some(project)) => (
                "WHERE (scope = 'global' AND project_id IS NULL) OR (scope = 'project' AND project_id = ?)",
                vec![project.to_string()],
            ),
            _ => ("", vec![]),
        };
        let sql = format!(
            "SELECT id, name, scope, project_id, time_created, time_updated FROM env_secret {condition} ORDER BY name, scope, time_created"
        );
        self.db.with(|c| {
            let mut statement = c.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), Summary::from_row)?.collect();
            rows
        })
    }

    /// `set`: creates or rotates a secret (its ID stays) and publishes `env_secret.updated`. The value is never
    /// logged.
    pub fn set(&self, name: &str, value: &str, scope: &str, project_id: Option<&str>) -> Result<Summary, Error> {
        validate_scope(scope, project_id)?;
        if RESERVED_NAMES.contains(&name) {
            return Err(Invalid::new("name", format!("Environment variable name is reserved: {name}")).into());
        }
        if value.is_empty() || value.contains('\0') {
            return Err(Invalid::new("value", "Secret value is invalid").into());
        }
        if scope == "project"
            && let Some(project) = project_id
        {
            let known = self.db.with(|c| {
                c.query_row("SELECT id FROM project WHERE id = ?", [project], |r| r.get::<_, String>(0)).optional()
            })?;
            if known.is_none() {
                return Err(Invalid::new("projectID", format!("Unknown project: {project}")).into());
            }
        }
        let key = scope_key(scope, project_id);
        let previous: Option<String> = self.db.with(|c| {
            c.query_row("SELECT value FROM env_secret WHERE scope_key = ? AND name = ?", [&key, name], |r| r.get(0)).optional()
        })?;
        if let Some(previous) = previous.filter(|p| p != value) {
            self.remember_retired(&key, name, &previous);
        }
        let now = oc_schema::id::now_ms() as i64;
        let project = if scope == "project" { project_id } else { None };
        let row = self.db.with(|c| {
            c.query_row(
                "INSERT INTO env_secret (id, name, scope, scope_key, project_id, value, time_created, time_updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT (scope_key, name) DO UPDATE SET value = ?6, time_updated = ?7
                 RETURNING id, name, scope, project_id, time_created, time_updated",
                rusqlite::params![oc_schema::id::ascending("sec"), name, scope, key, project, value, now],
                Summary::from_row,
            )
        })?;
        self.invalidate(&row.scope, row.project_id.as_deref());
        tracing::info!(name = %row.name, scope = %row.scope, project_id = ?row.project_id, "env secret stored");
        self.publish(&row.name, &row.scope, row.project_id.as_deref());
        Ok(row)
    }

    /// `remove`: deletes a secret if there is one, and publishes `env_secret.updated` when there was.
    pub fn remove(&self, name: &str, scope: &str, project_id: Option<&str>) -> Result<(), Error> {
        validate_scope(scope, project_id)?;
        let key = scope_key(scope, project_id);
        let deleted: Option<(String, String, Option<String>, String)> = self.db.with(|c| {
            c.query_row(
                "DELETE FROM env_secret WHERE scope_key = ? AND name = ? RETURNING name, scope, project_id, value",
                [&key, name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
        })?;
        let Some((name, scope, project, value)) = deleted else { return Ok(()) };
        self.remember_retired(&key, &name, &value);
        self.invalidate(&scope, project.as_deref());
        tracing::info!(name = %name, scope = %scope, project_id = ?project, "env secret removed");
        self.publish(&name, &scope, project.as_deref());
        Ok(())
    }

    fn publish(&self, name: &str, scope: &str, project_id: Option<&str>) {
        let mut data = json!({ "name": name, "scope": scope });
        if let Some(project) = project_id {
            data["projectID"] = json!(project);
        }
        // A global event: every location hears it.
        self.bus.publish(EVENT, data, None);
    }

    /// `resolve`: the values a project's shell commands get, as name and value pairs: the global secrets, then the
    /// project's, which override a global one of the same name in its place.
    pub fn resolve(&self, project_id: &str) -> anyhow::Result<Vec<(String, String)>> {
        let rows: Vec<(String, String, String)> = self.db.with(|c| {
            let mut statement = c.prepare(
                "SELECT name, scope, value FROM env_secret
                 WHERE (scope = 'global' AND project_id IS NULL) OR (scope = 'project' AND project_id = ?)",
            )?;
            let rows = statement.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect();
            rows
        })?;
        let mut out: Vec<(String, String)> = Vec::new();
        for scope in ["global", "project"] {
            for (name, _, value) in rows.iter().filter(|(_, s, _)| s == scope) {
                match out.iter_mut().find(|(n, _)| n == name) {
                    Some(entry) => entry.1 = value.clone(),
                    None => out.push((name.clone(), value.clone())),
                }
            }
        }
        Ok(out)
    }

    /// `redactor`: the project's cached redactor, covering its active secrets and the values retired while this
    /// server runs.
    pub fn redactor(&self, project_id: &str) -> Arc<Redactor> {
        if let Some(cached) = self.redactors.lock().get(project_id) {
            return cached.clone();
        }
        let active = match self.resolve(project_id) {
            Ok(active) => active,
            Err(error) => {
                tracing::warn!(%error, "env secrets could not be read");
                Vec::new()
            }
        };
        let retired: Vec<(String, String)> = {
            let retired = self.retired.lock();
            let global = retired.get("global").cloned().unwrap_or_default();
            let project = retired.get(&scope_key("project", Some(project_id))).cloned().unwrap_or_default();
            global.into_iter().chain(project).collect()
        };
        let built = Arc::new(Redactor::new(
            active.iter().map(|(n, v)| (n.as_str(), v.as_str())),
            retired.iter().map(|(n, v)| (n.as_str(), v.as_str())),
        ));
        self.redactors.lock().insert(project_id.to_string(), built.clone());
        built
    }
}

// ------------------------------------------------------------------------------------------ the location side

/// Whether `env_secrets` is on at the location with this key (its latest configuration).
pub fn enabled(plugins: &crate::plugins::Plugins, key: &str) -> bool {
    plugins.location(key).is_some_and(|location| oc_config::flag::enabled(&location.entries, FLAG))
}

/// The redactor the shell service scrubs a location's command output with: the project's, while `env_secrets` is on
/// there and any secret is set (`Shell`'s own check, whatever the built-in plugin says).
pub fn shell_redactor(plugins: &crate::plugins::Plugins, key: &str) -> Option<Arc<Redactor>> {
    let location = plugins.location(key)?;
    if !oc_config::flag::enabled(&location.entries, FLAG) {
        return None;
    }
    Some(plugins.env_secrets.redactor(&location.project.id)).filter(|r| r.active())
}

/// [`shell_redactor`] read when a shell job's command ends.
pub fn redaction(plugins: &Arc<crate::plugins::Plugins>, key: &str) -> oc_tools::tools::shell::Redaction {
    let plugins = plugins.clone();
    let key = key.to_string();
    Arc::new(move || shell_redactor(&plugins, &key))
}

/// The redactor `tool.execute.after` scrubs a location's tool results with: as [`shell_redactor`], while the built-in
/// plugin is enabled.
pub fn tool_redactor(plugins: &crate::plugins::Plugins, key: &str) -> Option<Arc<Redactor>> {
    if !plugins.builtin_enabled(key, PLUGIN_ID) {
        return None;
    }
    shell_redactor(plugins, key)
}

/// `shell.create.before` of the built-in plugin: the location's secrets in the command's environment.
pub fn inject(plugins: &crate::plugins::Plugins, key: &str, env: &mut HashMap<String, String>) {
    if !plugins.builtin_enabled(key, PLUGIN_ID) {
        return;
    }
    let Some(location) = plugins.location(key) else { return };
    if !oc_config::flag::enabled(&location.entries, FLAG) {
        return;
    }
    match plugins.env_secrets.resolve(&location.project.id) {
        Ok(resolved) => env.extend(resolved),
        Err(error) => tracing::warn!(%error, "env secrets could not be read"),
    }
}

/// `tool.execute.after` of the built-in plugin: scrubs a result's content, output and metadata, or a failure's message
/// and metadata. A failure that changes loses its cause and content: a defect's message can hold the raw value.
pub fn scrub_result(redactor: &Redactor, result: &mut Result<ToolResult, ToolError>) {
    match result {
        Ok(r) => {
            for item in &mut r.content {
                if let oc_schema::ToolContent::Text { text } = item {
                    *text = redactor.text(text);
                }
            }
            if let Some(output) = &mut r.output {
                *output = redactor.value(output);
            }
            if let Some(metadata) = &mut r.metadata {
                *metadata = metadata.iter().map(|(k, v)| (redactor.text(k), redactor.value(v))).collect();
            }
        }
        Err(e) if e.kind == oc_tools::tool::ToolErrorKind::Failure => {
            let message = redactor.text(&e.message);
            let metadata: Option<oc_schema::Metadata> =
                e.metadata.as_ref().map(|m| m.iter().map(|(k, v)| (redactor.text(k), redactor.value(v))).collect());
            if message != e.message || metadata != e.metadata {
                let mut error = ToolError::new(message);
                error.metadata = metadata;
                *e = error;
            }
        }
        Err(_) => {}
    }
}

// ------------------------------------------------------------------------------------------ instructions

/// `EnvSecretInstructions` (`core/secrets`): the secrets a location's shell commands get, by name and scope (a
/// project's overriding a global one), sorted by name; removed while `env_secrets` is off or none is set.
pub fn instruction_source(plugins: &crate::plugins::Plugins, location: &crate::location::Location) -> Source {
    let entries = if oc_config::flag::enabled(&location.entries, FLAG) {
        match plugins.env_secrets.list(Some(&location.project.id), None) {
            Ok(list) => effective(&list),
            Err(error) => {
                tracing::warn!(%error, "env secrets could not be read");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    source(entries)
}

/// The name and effective scope of each secret, sorted by name.
fn effective(list: &[Summary]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for scope in ["global", "project"] {
        for item in list.iter().filter(|s| s.scope == scope) {
            match out.iter_mut().find(|(n, _)| *n == item.name) {
                Some(entry) => entry.1 = scope.to_string(),
                None => out.push((item.name.clone(), scope.to_string())),
            }
        }
    }
    out.sort_by(|a, b| crate::instructions::locale_compare(&a.0, &b.0));
    out
}

fn format_secrets(entries: &[(String, String)]) -> String {
    let mut lines = vec![
        "<env-secrets>".to_string(),
        "The following environment secrets are configured and injected automatically into shell command process.env (values are hidden and best-effort scrubbed from tool output):".to_string(),
    ];
    lines.extend(entries.iter().map(|(name, scope)| format!("  - {name} ({scope})")));
    lines.push("</env-secrets>".into());
    lines.join("\n")
}

fn source(entries: Vec<(String, String)>) -> Source {
    fn decode(value: &Value) -> Option<Vec<(String, String)>> {
        value
            .as_array()?
            .iter()
            .map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("scope")?.as_str()?.to_string())))
            .collect()
    }
    let read = if entries.is_empty() {
        Read::Removed
    } else {
        Read::Value(Value::Array(entries.iter().map(|(name, scope)| json!({ "name": name, "scope": scope })).collect()))
    };
    Source {
        key: "core/secrets".into(),
        read,
        initial: Box::new(|v| decode(v).map(|e| format_secrets(&e))),
        changed: Box::new(|_, c| {
            decode(c).map(|e| format!("The available environment secrets have been updated:\n{}", format_secrets(&e)))
        }),
        removed: Box::new(|_| Some("No environment secrets are currently configured.".into())),
    }
}

// ------------------------------------------------------------------------------------------ request_secret

const DESCRIPTION: &str = "Request a named environment secret (such as an API key) from the user via a masked, write-only UI prompt.
Use this tool when a command or task requires an environment variable secret (e.g. ELEVENLABS_API_KEY) that is not currently configured.
The user enters the secret directly into OpenCode's local secret store; this tool returns only confirmation that it is set and injected into shell commands (outputs are best-effort scrubbed).";

/// `request_secret` (not in Code Mode): asks the user to add a secret in OpenCode Secrets, through a form the desktop
/// app shows as its secret card, and reports whether it is set. The value never passes through the form.
pub struct RequestSecretTool {
    app: Weak<crate::app::App>,
}

impl RequestSecretTool {
    pub fn new(app: &Arc<crate::app::App>) -> Arc<dyn Tool> {
        Arc::new(RequestSecretTool { app: Arc::downgrade(app) })
    }
}

/// The project's secret if there is one, else the global one.
fn find_effective<'a>(items: &'a [Summary], target: &str) -> Option<&'a Summary> {
    items
        .iter()
        .find(|s| s.name == target && s.scope == "project")
        .or_else(|| items.iter().find(|s| s.name == target && s.scope == "global"))
}

/// The form's text for clients without the inline secret card (the TUI, ACP, SDKs): where to add the value.
fn fallback_message(name: &str, reason: Option<&str>) -> String {
    let add = format!(
        "Add {name} in OpenCode Secrets: in the desktop app, open Settings › Secrets or type /secret {name} in the composer. Don't paste the value here."
    );
    match reason {
        Some(reason) => format!("{reason}\n\n{add}"),
        None => add,
    }
}

/// `request_secret`'s input, with the name's pattern.
fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 128,
                "pattern": "^[A-Z_][A-Z0-9_]*$",
                "description": "Environment variable name to request (uppercase POSIX identifier, e.g. ELEVENLABS_API_KEY)",
            },
            "reason": {
                "type": "string",
                "description": "Short explanation shown to the user describing why this secret is needed",
            },
            "scope": {
                "type": "string",
                "enum": ["global", "project"],
                "description": "Suggested scope for storing the secret: project (default) or global",
            },
        },
        "required": ["name"],
        "additionalProperties": false,
    })
}

fn metadata(pairs: Vec<(&str, Value)>) -> oc_schema::Metadata {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

#[async_trait]
impl Tool for RequestSecretTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        // The name's pattern is checked (see `validate`) but, as in 2.5.1, not part of the schemas the model sees.
        let mut input = input_schema();
        input["properties"]["name"].as_object_mut().map(|name| name.remove("pattern"));
        let mut definition = ToolDefinition::new(TOOL, DESCRIPTION, input);
        definition.output_schema = Some(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "POSIX-style uppercase environment variable name (e.g. ELEVENLABS_API_KEY).",
                },
                "status": { "type": "string", "enum": ["already_set", "set"] },
                "scope": { "type": "string", "enum": ["global", "project"] },
            },
            "required": ["name", "status", "scope"],
            "additionalProperties": false,
        }));
        definition
    }

    fn validate(&self, input: &Value) -> Vec<oc_tools::validate::Issue> {
        oc_tools::validate::validate(&input_schema(), input, oc_tools::validate::Flavor::Effect)
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let Some(app) = self.app.upgrade() else { return Err(ToolError::new("Environment secrets are not available")) };
        let name = input["name"].as_str().unwrap_or_default().to_string();
        // An empty reason is left out, as JavaScript's falsy check does.
        let reason = input.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()).map(str::to_string);
        ctx.host
            .ask_permission(ctx.permission(TOOL, vec![name.clone()], Some(vec!["*".into()]), None))
            .await
            .map_err(|e| e.into_tool_error(format!("Permission denied: {TOOL}")))?;
        let secrets = &app.plugins.env_secrets;
        let listed = |secrets: &EnvSecrets| secrets.list(Some(&ctx.project_id), None).map_err(|e| ToolError::new(e.to_string()));
        if let Some(existing) = find_effective(&listed(secrets)?, &name) {
            return Ok(ToolResult::text(format!(
                "{} is already set ({} scope) and available in shell commands.",
                existing.name, existing.scope
            ))
            .with_output(json!({ "name": existing.name, "status": "already_set", "scope": existing.scope }))
            .with_metadata(metadata(vec![
                ("name", json!(existing.name)),
                ("scope", json!(existing.scope)),
                ("status", json!("already_set")),
            ])));
        }

        let default_scope = input.get("scope").and_then(Value::as_str).unwrap_or("project").to_string();
        let mut form_metadata = Map::new();
        form_metadata.insert("kind".into(), json!("env-secret"));
        form_metadata.insert("message".into(), json!(fallback_message(&name, reason.as_deref())));
        form_metadata.insert("name".into(), json!(name));
        if let Some(reason) = &reason {
            form_metadata.insert("reason".into(), json!(reason));
        }
        form_metadata.insert("defaultScope".into(), json!(default_scope));
        form_metadata.insert("projectID".into(), json!(ctx.project_id));
        form_metadata.insert("tool".into(), json!({ "messageID": ctx.message_id, "id": ctx.call_id }));
        let form = json!({
            "sessionID": ctx.session_id,
            "title": format!("Provide {name}"),
            "metadata": form_metadata,
            "fields": [
                {
                    "key": "status",
                    "title": "Status",
                    "description": format!("Choose Done once {name} is added in OpenCode Secrets."),
                    "type": "string",
                    "required": true,
                    "custom": false,
                    "options": [
                        { "value": "saved", "label": "Done, it is added" },
                        { "value": "skipped", "label": "Not now" },
                    ],
                },
                {
                    "key": "scope",
                    "title": "Scope",
                    "type": "string",
                    "required": false,
                    "custom": false,
                    "default": default_scope,
                    "options": [
                        { "value": "project", "label": "Project" },
                        { "value": "global", "label": "Global" },
                    ],
                },
            ],
        });
        let state = app.forms.ask(&form).await.map_err(|e| ToolError::new(e.to_string()))?;
        let answer = match state {
            crate::form::State::Answered(answer) => answer,
            crate::form::State::Cancelled(message) => {
                return Err(ToolError::new(message.unwrap_or_else(|| {
                    format!("The secret request for {name} was cancelled before a value was provided.")
                }))
                .with_metadata(metadata(vec![("name", json!(name)), ("cancelled", json!(true))])));
            }
            crate::form::State::Pending => {
                return Err(ToolError::new(format!(
                    "The secret request for {name} was cancelled before a value was provided."
                ))
                .with_metadata(metadata(vec![("name", json!(name)), ("cancelled", json!(true))])));
            }
        };
        if answer.get("status").and_then(Value::as_str) == Some("skipped") {
            return Err(ToolError::new(format!("The user chose not to provide {name} now."))
                .with_metadata(metadata(vec![("name", json!(name)), ("skipped", json!(true))])));
        }
        // Read the store again: the answer only says the user is done, not that the value was saved.
        let listed = listed(secrets)?;
        let Some(saved) = find_effective(&listed, &name) else {
            return Err(ToolError::new(format!(
                "{name} is still not set. The user has to add it in OpenCode Secrets (the desktop app's Settings › Secrets, or /secret {name} in its composer) before shell commands can use it."
            )));
        };
        Ok(ToolResult::text(format!("{} is now set ({} scope) and available in shell commands.", saved.name, saved.scope))
            .with_output(json!({ "name": saved.name, "status": "set", "scope": saved.scope }))
            .with_metadata(metadata(vec![("name", json!(saved.name)), ("scope", json!(saved.scope)), ("status", json!("set"))])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_render_initial_changed_and_removed() {
        let s = source(vec![("A_KEY".into(), "global".into()), ("B_KEY".into(), "project".into())]);
        let Read::Value(value) = &s.read else { panic!("value") };
        assert_eq!(value, &json!([{ "name": "A_KEY", "scope": "global" }, { "name": "B_KEY", "scope": "project" }]));
        assert_eq!(
            (s.initial)(value).unwrap(),
            "<env-secrets>\nThe following environment secrets are configured and injected automatically into shell command process.env (values are hidden and best-effort scrubbed from tool output):\n  - A_KEY (global)\n  - B_KEY (project)\n</env-secrets>"
        );
        assert!((s.changed)(value, value).unwrap().starts_with("The available environment secrets have been updated:\n<env-secrets>\n"));
        assert_eq!((s.removed)(value).unwrap(), "No environment secrets are currently configured.");
        assert!(matches!(source(vec![]).read, Read::Removed));
    }

    #[test]
    fn a_project_secret_overrides_the_global_one_of_its_name() {
        let summary = |name: &str, scope: &str| Summary {
            id: format!("sec_{name}{scope}"),
            name: name.into(),
            scope: scope.into(),
            project_id: (scope == "project").then(|| "p".into()),
            time_created: 1,
            time_updated: 1,
        };
        let list = [summary("Z_KEY", "global"), summary("A_KEY", "global"), summary("A_KEY", "project")];
        assert_eq!(effective(&list), vec![("A_KEY".into(), "project".into()), ("Z_KEY".into(), "global".into())]);
        assert_eq!(find_effective(&list, "A_KEY").unwrap().scope, "project");
        assert_eq!(find_effective(&list, "Z_KEY").unwrap().scope, "global");
        assert!(find_effective(&list, "B_KEY").is_none());
    }

    #[test]
    fn the_fallback_message_says_where_to_add_the_value() {
        assert_eq!(
            fallback_message("K", Some("Needed")),
            "Needed\n\nAdd K in OpenCode Secrets: in the desktop app, open Settings › Secrets or type /secret K in the composer. Don't paste the value here."
        );
        assert!(fallback_message("K", None).starts_with("Add K in OpenCode Secrets"));
    }
}
