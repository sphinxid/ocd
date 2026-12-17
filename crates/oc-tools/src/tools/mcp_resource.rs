//! MCP resource tools (`core/src/tool/plugin/mcp-resource.ts`, namespace `opencode`).

use std::sync::Arc;

use async_trait::async_trait;
use oc_schema::ToolContent;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode, meta};

pub const LIST_DESCRIPTION: &str = "List documents, records, and other data exposed by MCP servers. Use this when the user refers to something that is not a local file, such as a URI with a custom scheme, then load a match with read_mcp_resource. Each entry names the server to read it from. Templates are resources addressed by a parameter such as a record ID; fill in the uriTemplate placeholders before reading.";
pub const READ_DESCRIPTION: &str = "Read one MCP resource by server and URI. Not for local files. Always return the full contents rather than slicing or filtering them; oversized output is truncated automatically and the full content is saved to a file you can read. Images and PDFs are shown to you directly.";

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(ListMcpResources), Arc::new(ReadMcpResource)]
}

pub struct ListMcpResources;
pub struct ReadMcpResource;

#[derive(Deserialize)]
struct ListInput {
    server: Option<String>,
}

#[derive(Deserialize)]
struct ReadInput {
    server: String,
    uri: String,
}

#[async_trait]
impl Tool for ListMcpResources {
    fn name(&self) -> &str {
        "list_mcp_resources"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { idempotent: true, ..ToolOptions::codemode("opencode") }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("opencode_list_mcp_resources", LIST_DESCRIPTION, include_str!("../../schemas/opencode_list_mcp_resources.json"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: ListInput = decode(input)?;
        let fail = |m: String| ToolError::with_cause(m.clone(), ErrorCause::Error(m));
        let servers = match &input.server {
            Some(s) => vec![s.clone()],
            None => ctx.host.mcp_servers().await.map_err(fail)?,
        };
        let request = ctx.permission("opencode_list_mcp_resources", servers.clone(), Some(servers), Some(meta(vec![])));
        if let Err(error) = ctx.host.ask_permission(request).await {
            return Err(match error {
                crate::host::PermissionError::Corrected { feedback } => ToolError::with_cause("", ErrorCause::PermissionRejected(feedback)),
                crate::host::PermissionError::Blocked { message } => ToolError::with_cause(message.clone(), ErrorCause::PermissionRejected(message)),
                other => other.into_tool_error(""),
            });
        }
        let output = match &input.server {
            None => ctx.host.mcp_resource_catalog().await,
            Some(server) => ctx.host.mcp_resources(server).await,
        }
        .map_err(fail)?;
        Ok(ToolResult { output: Some(without_app_views(output)), content: Vec::new(), metadata: None })
    }
}

#[async_trait]
impl Tool for ReadMcpResource {
    fn name(&self) -> &str {
        "read_mcp_resource"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions { idempotent: true, ..ToolOptions::codemode("opencode") }
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("opencode_read_mcp_resource", READ_DESCRIPTION, include_str!("../../schemas/opencode_read_mcp_resource.json"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: ReadInput = decode(input)?;
        let resource = format!("{}:{}", input.server, input.uri);
        let fail = |m: String| ToolError::with_cause(format!("Unable to read MCP resource {resource}: {m}"), ErrorCause::Error(m));
        let request = ctx.permission(
            "opencode_read_mcp_resource",
            vec![resource.clone()],
            Some(vec![format!("{}:*", input.server)]),
            Some(meta(vec![("server", json!(input.server)), ("uri", json!(input.uri))])),
        );
        if let Err(error) = ctx.host.ask_permission(request).await {
            let message = match &error {
                crate::host::PermissionError::Corrected { feedback } => feedback.clone(),
                crate::host::PermissionError::Blocked { message } => message.clone(),
                crate::host::PermissionError::Other { message } => message.clone(),
                _ => String::new(),
            };
            return Err(error.into_tool_error(format!("Unable to read MCP resource {resource}: {message}")));
        }
        let Some(output) = ctx.host.mcp_read_resource(&input.server, &input.uri).await.map_err(fail)? else {
            return Err(ToolError::new(format!("MCP server \"{}\" is not connected or does not expose resources", input.server)));
        };
        let content: Vec<ToolContent> = output
            .get("contents")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| {
                        let mime = crate::mime::essence(part.get("mimeType").and_then(Value::as_str)?);
                        let blob = part.get("blob").and_then(Value::as_str)?;
                        if part.get("type").and_then(Value::as_str) != Some("blob") || !crate::tools::read::MEDIA_MIMES.contains(&mime.as_str()) {
                            return None;
                        }
                        // The bare type (2.4.6, #69008), as tool file results send it.
                        Some(ToolContent::File { uri: format!("data:{mime};base64,{blob}"), mime, name: None })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ToolResult { output: Some(without_part_meta(output)), content, metadata: None })
    }
}

/// MCP App views (`ui://`) are UI for the client to render, not content for the model (#69443, whatever the flag).
fn without_app_views(mut catalog: Value) -> Value {
    for (list, key) in [("resources", "uri"), ("templates", "uriTemplate")] {
        if let Some(entries) = catalog.get_mut(list).and_then(Value::as_array_mut) {
            entries.retain(|entry| !entry.get(key).and_then(Value::as_str).is_some_and(|uri| uri.starts_with("ui://")));
        }
    }
    catalog
}

/// A part's `_meta` is for MCP App hosts, such as a view's CSP, not for the model (#68890).
fn without_part_meta(mut resource: Value) -> Value {
    if let Some(parts) = resource.get_mut("contents").and_then(Value::as_array_mut) {
        for part in parts {
            if let Some(part) = part.as_object_mut() {
                part.remove("_meta");
            }
        }
    }
    resource
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::host::{PermissionError, PermissionRequest, ToolHost};
    use crate::tool::ToolConfig;

    /// The fixture of upstream's `mcp/tool.test.ts` with `apps: true`: a readme, a logo, the `docs://{path}`
    /// template and the `ui://fixture/chart` view, whose part carries the view's CSP in `_meta`.
    #[derive(Default)]
    struct Host;

    fn catalog() -> Value {
        json!({
            "resources": [
                {"server": "fixture", "name": "Readme", "uri": "docs://readme"},
                {"server": "fixture", "name": "Chart", "uri": "ui://fixture/chart"}
            ],
            "templates": [
                {"server": "fixture", "name": "File", "uriTemplate": "docs://{path}"},
                {"server": "fixture", "name": "View", "uriTemplate": "ui://fixture/{view}"}
            ]
        })
    }

    #[async_trait]
    impl ToolHost for Host {
        async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
            Ok(())
        }

        async fn mcp_servers(&self) -> Result<Vec<String>, String> {
            Ok(vec!["fixture".into()])
        }

        async fn mcp_resource_catalog(&self) -> Result<Value, String> {
            Ok(catalog())
        }

        async fn mcp_resources(&self, _server: &str) -> Result<Value, String> {
            Ok(catalog())
        }

        async fn mcp_read_resource(&self, server: &str, uri: &str) -> Result<Option<Value>, String> {
            let meta = json!({"ui": {"csp": {"connectDomains": ["https://api.example.com"]}, "prefersBorder": false}});
            Ok(Some(json!({"server": server, "uri": uri, "contents": [
                {"type": "text", "uri": uri, "text": "hello", "mimeType": "text/plain", "_meta": meta},
                {"type": "blob", "uri": uri, "blob": "aGVsbG8=", "mimeType": "image/png", "_meta": meta}
            ]})))
        }
    }

    fn context(dir: &Path) -> ToolContext {
        let mut global = oc_util::Global::resolve();
        global.data = dir.join(".data");
        global.bin = dir.join(".bin");
        global.home = dir.join(".home");
        ToolContext {
            codemode: false,
            parent_call_id: None,
            calls: None,
            session_id: "ses_mcp_tool".into(),
            message_id: "msg_mcp".into(),
            call_id: "call_mcp".into(),
            agent: "build".into(),
            directory: dir.to_path_buf(),
            worktree: dir.to_path_buf(),
            project_id: "prj".into(),
            workspace_id: None,
            global: Arc::new(global),
            cancel: tokio_util::sync::CancellationToken::new(),
            stop: Default::default(),
            progress: Arc::new(|_| {}),
            config: Arc::new(ToolConfig::default()),
            host: Arc::new(Host),
        }
    }

    /// `mcp/tool.test.ts`: the fixture's MCP App view (`ui://`) is left out of the list (#69443), with or without a
    /// server named, and so is a `ui://` template.
    #[tokio::test]
    async fn leaves_mcp_app_views_out_of_the_resource_list() {
        let dir = tempfile::tempdir().unwrap();
        for input in [json!({"server": "fixture"}), json!({})] {
            let listed = ListMcpResources.execute(input, context(dir.path())).await.unwrap().output.unwrap();
            assert_eq!(
                listed,
                json!({
                    "resources": [{"server": "fixture", "name": "Readme", "uri": "docs://readme"}],
                    "templates": [{"server": "fixture", "name": "File", "uriTemplate": "docs://{path}"}]
                })
            );
        }
    }

    /// The model never sees a part's `_meta` (#68890); the media part is still attached.
    #[tokio::test]
    async fn strips_part_meta_from_what_the_model_reads() {
        let dir = tempfile::tempdir().unwrap();
        let result = ReadMcpResource
            .execute(json!({"server": "fixture", "uri": "docs://readme"}), context(dir.path()))
            .await
            .unwrap();
        assert_eq!(
            result.output.unwrap(),
            json!({"server": "fixture", "uri": "docs://readme", "contents": [
                {"type": "text", "uri": "docs://readme", "text": "hello", "mimeType": "text/plain"},
                {"type": "blob", "uri": "docs://readme", "blob": "aGVsbG8=", "mimeType": "image/png"}
            ]})
        );
        assert_eq!(
            result.content,
            vec![ToolContent::File { uri: "data:image/png;base64,aGVsbG8=".into(), mime: "image/png".into(), name: None }]
        );
    }
}
