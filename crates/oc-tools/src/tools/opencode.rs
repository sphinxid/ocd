//! `opencode` namespace tools (CodeMode; `core/src/tool/plugin/opencode.ts`).

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::file_access::{self, Kind};
use crate::host::{ModelSummary, WorktreeRemoveError};
use crate::tool::{DefinitionContext, ErrorCause, Namespace, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode};
use crate::util::js;
use crate::validate::{Issue, PathSegment};

pub const NAMESPACE_DESCRIPTION: &str = "Tools for managing OpenCode itself, such as working with sessions and worktrees, searching the available models, and reading MCP resources.";

/// System part the opencode tools plugin pushes on every request where Code Mode offers `opencode.session.move`.
pub const SYSTEM_HINT: &str = "When you create a worktree outside the current working directory and intend to use it as your primary working directory, consider using `execute` to call `tools.opencode.session.move` and make the worktree the session's working directory.";

/// The same hint where `opencode_session_move` is a direct tool (Code Mode off for the agent).
pub const SYSTEM_HINT_DIRECT: &str = "When you create a worktree outside the current working directory and intend to use it as your primary working directory, consider calling `opencode_session_move` to make the worktree the session's working directory.";

/// The hint for a request offering `tools` (2.4.1, #65080): none when it offers neither `execute` nor
/// `opencode_session_move`.
pub fn system_hint(tools: &[&str]) -> Option<&'static str> {
    if tools.contains(&"execute") {
        Some(SYSTEM_HINT)
    } else if tools.contains(&"opencode_session_move") {
        Some(SYSTEM_HINT_DIRECT)
    } else {
        None
    }
}

pub fn namespace() -> Namespace {
    Namespace { name: "opencode".into(), description: NAMESPACE_DESCRIPTION.into() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind2 {
    SessionRename,
    SessionMove,
    WorktreeCreate,
    WorktreeList,
    WorktreeRemove,
    Models,
}

pub struct OpenCodeTool {
    kind: Kind2,
}

pub fn tools() -> Vec<Arc<dyn Tool>> {
    [Kind2::SessionRename, Kind2::SessionMove, Kind2::WorktreeCreate, Kind2::WorktreeList, Kind2::WorktreeRemove, Kind2::Models]
        .into_iter()
        .map(|kind| Arc::new(OpenCodeTool { kind }) as Arc<dyn Tool>)
        .collect()
}

impl OpenCodeTool {
    fn info(&self) -> (&'static str, &'static str, &'static str, bool) {
        match self.kind {
            Kind2::SessionRename => (
                "rename",
                "Rename a session, or omit sessionID to rename the current session. Use a short, specific title that summarizes the work being done.",
                include_str!("../../schemas/opencode_session_rename.json"),
                false,
            ),
            Kind2::SessionMove => (
                "move",
                "Move a session to another directory, or omit sessionID to move the current session. The current session moves at the next safe boundary; do not run destination-dependent tools in the same execute call.",
                include_str!("../../schemas/opencode_session_move.json"),
                true,
            ),
            Kind2::WorktreeCreate => (
                "worktree_create",
                "Create a named worktree. Returns its directory.",
                include_str!("../../schemas/opencode_worktree_create.json"),
                true,
            ),
            Kind2::WorktreeList => {
                ("worktree_list", "List a repository's worktrees.", include_str!("../../schemas/opencode_worktree_list.json"), true)
            }
            Kind2::WorktreeRemove => (
                "worktree_remove",
                "Remove a worktree. The repository location selects configuration; directory identifies the worktree to remove.",
                include_str!("../../schemas/opencode_worktree_remove.json"),
                true,
            ),
            Kind2::Models => (
                "models",
                "Search the models available to use. Use this to turn a model name the user mentions into an exact reference for a tool that takes a model. Check your own provider first. Prefer the standard offering unless the user explicitly requests another tier. Use the listed pricing to compare costs when available; missing pricing does not mean free.",
                include_str!("../../schemas/opencode_models.json"),
                false,
            ),
        }
    }
}

/// `removeFailure(directory, error)`.
pub fn remove_failure(directory: &str, error: &WorktreeRemoveError) -> String {
    match error {
        WorktreeRemoveError::DirectoryUnavailable => {
            format!("Unable to remove worktree {directory}: the directory does not exist or is not a directory.")
        }
        WorktreeRemoveError::InvalidDirectory => format!(
            "Unable to remove {directory}: it is not a worktree of this project. Use worktree_list to see the project's worktrees."
        ),
        WorktreeRemoveError::StrategyUnavailable { strategy } => {
            format!("Unable to remove worktree {directory}: its worktree strategy {strategy} is not available.")
        }
        WorktreeRemoveError::ForceRequired => format!("Unable to remove worktree {directory}: it has modified or untracked files."),
        WorktreeRemoveError::Other(_) => format!("Unable to remove worktree {directory}."),
    }
}

/// `models` filtering/sorting/paging.
pub fn models_page(
    models: Vec<ModelSummary>,
    names: &[(String, String)],
    own: Option<&str>,
    query: Option<&str>,
    provider: Option<&str>,
    all: bool,
    offset: usize,
    limit: usize,
) -> Value {
    let name_of = |id: &str| names.iter().find(|(p, _)| p == id).map(|(_, n)| n.clone());
    let terms: Vec<String> = query.map(|q| q.to_lowercase().split_whitespace().map(String::from).collect()).unwrap_or_default();
    let provider = provider.map(str::to_lowercase);
    let mut matching: Vec<ModelSummary> = models
        .into_iter()
        .filter(|m| {
            provider.as_ref().is_none_or(|p| {
                m.provider_id.to_lowercase() == *p || name_of(&m.provider_id).is_some_and(|n| n.to_lowercase() == *p)
            })
        })
        .filter(|m| {
            let text = format!("{}/{} {}", m.provider_id, m.id, m.name).to_lowercase();
            terms.iter().all(|t| text.contains(t))
        })
        .collect();
    matching.sort_by(|l, r| {
        let lo = own == Some(l.provider_id.as_str());
        let ro = own == Some(r.provider_id.as_str());
        ro.cmp(&lo)
            .then_with(|| js::locale_compare(&l.provider_id, &r.provider_id))
            .then_with(|| r.released.partial_cmp(&l.released).unwrap_or(std::cmp::Ordering::Equal))
    });
    // When browsing, hide older versions only: a family's same-day siblings, like free and paid offerings,
    // stay listed. A search lists every match, so a version the user names is never hidden.
    if !all && terms.is_empty() {
        let newest = |m: &ModelSummary| {
            matching.iter().find(|o| o.provider_id == m.provider_id && o.family == m.family).map(|o| o.released)
        };
        let keep: Vec<bool> = matching.iter().map(|m| m.family.is_none() || newest(m) == Some(m.released)).collect();
        let mut keep = keep.into_iter();
        matching.retain(|_| keep.next().unwrap_or(true));
    }
    let total = matching.len();
    let page: Vec<&ModelSummary> = matching.iter().skip(offset).take(limit).collect();
    let mut provider_ids: Vec<String> = Vec::new();
    for m in &page {
        if !provider_ids.contains(&m.provider_id) {
            provider_ids.push(m.provider_id.clone());
        }
    }
    let providers: Vec<Value> = provider_ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "name": name_of(id).unwrap_or_else(|| id.clone()),
                "models": page.iter().filter(|m| &m.provider_id == id).map(|m| json!({
                    "id": format!("{}/{}", m.provider_id, m.id),
                    "name": m.name,
                    "released": m.released,
                    "variants": m.variants,
                    "cost": m.cost,
                    "status": m.status,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    // The page counts before the large provider list (2.4.1). Numbers as JSON.stringify writes them: whole values
    // such as release times have no fraction.
    crate::repair::js_numbers(json!({
        "total": total,
        "next": if offset + limit < total { json!(offset + limit) } else { Value::Null },
        "providers": providers,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    title: Option<String>,
    directory: Option<String>,
    name: Option<String>,
    force: Option<bool>,
    query: Option<String>,
    provider: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    all: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
}

fn err(message: String, cause: String) -> ToolError {
    ToolError::with_cause(message, ErrorCause::Error(cause))
}

#[async_trait]
impl Tool for OpenCodeTool {
    fn name(&self) -> &str {
        self.info().0
    }

    fn options(&self) -> ToolOptions {
        let (_, _, _, pinned) = self.info();
        // `rename` and `move` live in `opencode.session` (2.4.1; registry IDs unchanged).
        let namespace = if matches!(self.kind, Kind2::SessionRename | Kind2::SessionMove) { "opencode.session" } else { "opencode" };
        ToolOptions {
            namespace: Some(namespace.into()),
            permission: (self.kind == Kind2::WorktreeRemove).then(|| "edit".into()),
            codemode: true,
            pinned,
            // Listing worktrees and models is safe to repeat (2.4.5).
            idempotent: matches!(self.kind, Kind2::WorktreeList | Kind2::Models),
        }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        let (name, description, schema, _) = self.info();
        let namespace = self.options().namespace.unwrap_or_default().replace('.', "_");
        super::definition(&format!("{namespace}_{name}"), description, schema)
    }

    fn validate(&self, input: &Value) -> Vec<Issue> {
        let schema = self.definition(&DefinitionContext::default()).input_schema;
        let mut issues = crate::validate::validate(&schema, input, crate::validate::Flavor::Effect);
        if self.kind == Kind2::WorktreeCreate && issues.is_empty() {
            if let Some(name) = input.get("name").and_then(Value::as_str) {
                if js::trim(name).is_empty() {
                    issues.push(Issue::new(vec![PathSegment::Key("name".into())], "Expected a value with a length of at least 1"));
                }
            }
        }
        issues
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let args: Args = decode(input)?;
        let host = &ctx.host;
        match self.kind {
            Kind2::SessionRename => {
                let session = args.session_id.unwrap_or_else(|| ctx.session_id.clone());
                let title = js::trim(args.title.as_deref().unwrap_or("")).to_string();
                if title.is_empty() {
                    return Err(ToolError::new("Session title must not be empty"));
                }
                host.session_rename(&session, &title).await.map_err(|m| err(format!("Unable to rename session {session}"), m))?;
                Ok(ToolResult::text(format!("Renamed session {session} to {title}.")).with_output(json!({"sessionID": session, "title": title})))
            }
            Kind2::SessionMove => {
                let session = args.session_id.unwrap_or_else(|| ctx.session_id.clone());
                let input = args.directory.unwrap_or_default();
                let leaf = format!("Unable to move session to {input}");
                let summary = host.session_get(&session).await.map_err(|m| err(leaf.clone(), m))?;
                // `~` and relative paths resolve against the moved session's own location.
                let resolved = file_access::resolve_path(std::path::Path::new(&summary.directory), js::trim(&input), &ctx.global.home);
                let directory = resolved.to_string_lossy().into_owned();
                // The destination becomes the session's internal directory, so leaving the project needs the same
                // approval as reaching outside it. The project's own worktrees don't.
                let target = file_access::resolve(&ctx, &directory, Some(Kind::Directory));
                let worktrees = match target.external_directory {
                    Some(_) => host.worktree_list(&ctx.project_id).await.map_err(|m| err(leaf.clone(), m))?,
                    None => json!([]),
                };
                let in_worktree = worktrees.as_array().into_iter().flatten().any(|worktree| {
                    worktree.get("directory").and_then(Value::as_str).is_some_and(|dir| crate::util::contains(std::path::Path::new(dir), &resolved))
                });
                if !in_worktree {
                    file_access::authorize_external(&ctx, &[&target], None).await.map_err(super::perm(leaf.clone()))?;
                }
                host.session_move(&session, &directory).await.map_err(|m| err(leaf, m))?;
                Ok(ToolResult::text(format!("Moved session {session} to {directory}.")).with_output(json!({"sessionID": session, "directory": directory})))
            }
            Kind2::WorktreeCreate => {
                let name = js::trim(args.name.as_deref().unwrap_or("")).to_string();
                let output = host.worktree_create(&ctx.project_id, &name).await.map_err(|m| err(format!("Unable to create worktree {name}"), m))?;
                let directory = output.get("directory").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(ToolResult::text(format!("Created worktree in {directory}.")).with_output(output))
            }
            Kind2::WorktreeList => {
                // Worktrees added or removed outside opencode show up as they are now (2.6.4, #71322).
                host.worktree_refresh(&ctx.project_id).await.map_err(|m| err("Unable to list worktrees".into(), m))?;
                let worktrees = host.worktree_list(&ctx.project_id).await.map_err(|m| err("Unable to list worktrees".into(), m))?;
                Ok(ToolResult { output: Some(json!({"worktrees": worktrees})), content: Vec::new(), metadata: None })
            }
            Kind2::WorktreeRemove => {
                let directory = args.directory.unwrap_or_default();
                let leaf = format!("Unable to remove worktree {directory}");
                let target = file_access::resolve(&ctx, &directory, Some(Kind::Directory));
                super::assert(&ctx, "edit", vec![target.resource.clone()], Some(vec!["*".into()]), None).await.map_err(super::perm(leaf))?;
                let absolute = target.absolute.to_string_lossy().into_owned();
                host.worktree_remove(&ctx.project_id, &absolute, args.force.unwrap_or(false))
                    .await
                    .map_err(|e| ToolError::new(remove_failure(&absolute, &e)))?;
                Ok(ToolResult::text(format!("Removed worktree {absolute}.")).with_output(json!({"directory": absolute, "removed": true})))
            }
            Kind2::Models => {
                let fail = |m: String| err("Unable to list models".into(), m);
                let own = host.session_get(&ctx.session_id).await.map_err(fail)?.model.map(|m| m.provider_id);
                let names: Vec<(String, String)> = host.providers_list().await.map_err(fail)?.into_iter().map(|p| (p.id, p.name)).collect();
                let kind = args.kind.clone().unwrap_or_else(|| "chat".into());
                let models = host.models_list(&[kind]).await.map_err(fail)?;
                let output = models_page(
                    models,
                    &names,
                    own.as_deref(),
                    args.query.as_deref(),
                    args.provider.as_deref(),
                    args.all == Some(true),
                    args.offset.unwrap_or(0),
                    args.limit.unwrap_or(20),
                );
                Ok(ToolResult { output: Some(output), content: Vec::new(), metadata: None })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(p: &str, id: &str, family: Option<&str>, released: f64) -> ModelSummary {
        ModelSummary {
            provider_id: p.into(),
            id: id.into(),
            name: id.to_uppercase(),
            family: family.map(String::from),
            released,
            variants: vec![],
            cost: json!([]),
            status: "active".into(),
            input: vec![],
        }
    }

    #[test]
    fn definitions_and_names() {
        let tools = tools();
        let names: Vec<String> = tools.iter().map(|t| t.definition(&DefinitionContext::default()).name).collect();
        assert_eq!(names[0], "opencode_session_rename");
        assert_eq!(tools[4].options().permission.as_deref(), Some("edit"));
        assert!(tools[1].options().pinned);
        assert!(!tools[5].options().pinned);
    }

    // 2.4.6 (#68644): `type: "decision"` lists decision models, for the classify tool.
    #[tokio::test]
    async fn models_lists_decision_models() {
        use crate::host::{PermissionError, PermissionRequest, ProviderSummary, SessionSummary, ToolHost};
        struct Host(parking_lot::Mutex<Vec<Vec<String>>>);
        #[async_trait::async_trait]
        impl ToolHost for Host {
            async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
                Ok(())
            }
            async fn session_get(&self, session_id: &str) -> Result<SessionSummary, String> {
                Ok(SessionSummary { id: session_id.into(), parent_id: None, agent: None, model: None, directory: String::new() })
            }
            async fn providers_list(&self) -> Result<Vec<ProviderSummary>, String> {
                Ok(vec![ProviderSummary { id: "test".into(), name: "Test".into() }])
            }
            async fn models_list(&self, types: &[String]) -> Result<Vec<ModelSummary>, String> {
                self.0.lock().push(types.to_vec());
                Ok(vec![model("test", "judge", None, 0.0)])
            }
        }
        let tool = OpenCodeTool { kind: Kind2::Models };
        let schema = tool.definition(&DefinitionContext::default()).input_schema;
        assert_eq!(schema["properties"]["type"]["enum"], json!(["chat", "image", "video", "decision"]));
        assert!(schema["properties"]["type"]["description"].as_str().unwrap().ends_with(
            "\n\"decision\": a classifier that answers questions with probabilities, for the classify tool. It can't chat or call tools."
        ));
        assert!(tool.validate(&json!({ "type": "decision" })).is_empty());
        assert_eq!(tool.validate(&json!({ "type": "audio" }))[0].message, "Expected \"chat\" | \"image\" | \"video\" | \"decision\"");
        let host = Arc::new(Host(Default::default()));
        let dir = std::env::temp_dir();
        let ctx = ToolContext {
            codemode: true,
            parent_call_id: None,
            calls: None,
            session_id: "ses_test".into(),
            message_id: "msg_test".into(),
            call_id: "call_1".into(),
            agent: "build".into(),
            directory: dir.clone(),
            worktree: dir,
            project_id: "prj".into(),
            workspace_id: None,
            global: Arc::new(oc_util::Global::resolve()),
            cancel: tokio_util::sync::CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: Arc::new(crate::tool::ToolConfig::default()),
            host: host.clone(),
        };
        let result = tool.execute(json!({ "type": "decision" }), ctx).await.unwrap();
        assert_eq!(*host.0.lock(), vec![vec!["decision".to_string()]]);
        assert_eq!(result.output.unwrap()["providers"][0]["models"][0]["id"], json!("test/judge"));
    }

    #[test]
    fn worktree_create_trims() {
        let tool = OpenCodeTool { kind: Kind2::WorktreeCreate };
        let issues = tool.validate(&json!({"name": "  "}));
        assert_eq!(issues[0].message, "Expected a value with a length of at least 1");
        assert!(tool.validate(&json!({"name": " a "})).is_empty());
    }

    #[test]
    fn models_listing() {
        let models = vec![
            model("openai", "gpt-5", Some("gpt"), 3.0),
            model("openai", "gpt-4", Some("gpt"), 1.0),
            model("anthropic", "claude", Some("claude"), 2.0),
            model("zed", "z1", None, 0.0),
        ];
        let names = vec![("openai".to_string(), "OpenAI".to_string())];
        let out = models_page(models.clone(), &names, Some("openai"), None, None, false, 0, 20);
        assert_eq!(out["total"], json!(3));
        assert_eq!(out["providers"][0]["id"], json!("openai"));
        assert_eq!(out["providers"][0]["name"], json!("OpenAI"));
        assert_eq!(out["providers"][0]["models"][0]["id"], json!("openai/gpt-5"));
        assert_eq!(out["providers"][1]["id"], json!("anthropic"));
        assert_eq!(out["next"], Value::Null);
        let out = models_page(models.clone(), &names, None, Some("GPT"), Some("openai"), true, 0, 1);
        assert_eq!(out["total"], json!(2));
        assert_eq!(out["next"], json!(1));
    }

    // "groups available models by provider with paging" (tool-opencode.test.ts).
    #[test]
    fn models_groups_by_provider_with_paging() {
        let named = |p: &str, id: &str, name: &str, family: Option<&str>, released: f64| ModelSummary {
            name: name.into(),
            ..model(p, id, family, released)
        };
        let mut alpha = named("test", "alpha", "Alpha", None, 300.0);
        alpha.variants = vec!["fast".into()];
        alpha.status = "beta".into();
        let models = vec![
            alpha,
            named("other", "beta", "Beta", None, 200.0),
            named("other", "gamma", "Gamma Flash", Some("gamma"), 100.0),
            // Same family and release day as gamma, like a free and a paid offering of one model.
            named("other", "gamma-free", "Gamma Flash Free", Some("gamma"), 100.0),
            named("other", "gamma-old", "Gamma Flash Old", Some("gamma"), 50.0),
        ];
        let names = vec![("other".to_string(), "Other Provider".to_string())];
        let run = |query: Option<&str>, provider: Option<&str>, all: bool, offset: usize, limit: usize| {
            models_page(models.clone(), &names, Some("test"), query, provider, all, offset, limit)
        };
        let ids = |out: &Value| -> Vec<Vec<String>> {
            out["providers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect())
                .collect()
        };
        let out = run(None, None, false, 0, 20);
        assert_eq!(out["total"], json!(4));
        assert_eq!(out["providers"][0]["name"], json!("test"));
        assert_eq!(out["providers"][1]["name"], json!("Other Provider"));
        assert_eq!(ids(&out), vec![vec!["test/alpha"], vec!["other/beta", "other/gamma", "other/gamma-free"]]);
        assert_eq!(out["next"], Value::Null);
        let out = run(None, None, false, 0, 2);
        assert_eq!((ids(&out), out["total"].clone(), out["next"].clone()), (vec![vec!["test/alpha".to_string()], vec!["other/beta".to_string()]], json!(4), json!(2)));
        let out = run(None, None, false, 2, 2);
        assert_eq!((ids(&out), out["next"].clone()), (vec![vec!["other/gamma".to_string(), "other/gamma-free".to_string()]], Value::Null));
        assert_eq!(run(None, Some("other provider"), false, 0, 20)["total"], json!(3));
        assert_eq!(run(None, Some("test"), false, 0, 20)["total"], json!(1));
        // Every word of the query must appear somewhere in the reference or display name, ignoring case.
        let out = run(Some("GAMMA"), None, false, 0, 20);
        assert_eq!((ids(&out), out["total"].clone()), (vec![vec!["other/gamma".to_string(), "other/gamma-free".to_string(), "other/gamma-old".to_string()]], json!(3)));
        assert_eq!(run(Some("test/"), None, false, 0, 20)["total"], json!(1));
        assert_eq!(run(Some("other flash"), None, false, 0, 20)["total"], json!(3));
        assert_eq!(run(Some("gamma beta"), None, false, 0, 20), json!({"providers": [], "total": 0, "next": null}));
        // Browsing hides older versions of a family unless `all` is set; same-day siblings stay. Searches list every match.
        let out = run(None, None, true, 0, 20);
        assert_eq!(out["total"], json!(5));
        assert_eq!(ids(&out)[1], vec!["other/beta", "other/gamma", "other/gamma-free", "other/gamma-old"]);
        let out = run(Some("old"), None, false, 0, 20);
        assert_eq!(ids(&out), vec![vec!["other/gamma-old"]]);
        assert_eq!(run(Some("alpha"), Some("other"), false, 0, 20), json!({"providers": [], "total": 0, "next": null}));
    }

    #[test]
    fn remove_messages() {
        assert_eq!(remove_failure("/w", &WorktreeRemoveError::ForceRequired), "Unable to remove worktree /w: it has modified or untracked files.");
        assert_eq!(remove_failure("/w", &WorktreeRemoveError::Other("x".into())), "Unable to remove worktree /w.");
    }
}
