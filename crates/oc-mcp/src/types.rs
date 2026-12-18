//! Public data shapes: server status (`packages/schema/src/mcp.ts:69-97`), resources, the
//! tool/prompt shapes `Mcp.Service` returns, tool-call results (`client.ts:399-418`) and events
//! (`packages/schema/src/mcp-event.ts`, `index.ts:24`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `Mcp.Status` — tagged union on `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum Status {
    #[serde(rename = "connected")]
    Connected,
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "disabled")]
    Disabled,
    #[serde(rename = "failed")]
    Failed { error: String },
    #[serde(rename = "needs_auth")]
    NeedsAuth { error: String },
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Pending => "pending",
            Self::Disabled => "disabled",
            Self::Failed { .. } => "failed",
            Self::NeedsAuth { .. } => "needs_auth",
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self::Failed { error: error.into() }
    }

    pub fn needs_auth(error: impl Into<String>) -> Self {
        Self::NeedsAuth { error: error.into() }
    }
}

/// `Mcp.Server` (`ServerInfo`): `{name, status, integrationID?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub status: Status,
    /// Display title from the connected server's `serverInfo.title`; absent while disconnected or when not provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "integrationID", default, skip_serializing_if = "Option::is_none")]
    pub integration_id: Option<String>,
}

/// `Mcp.Resource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub server: String,
    pub name: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `Mcp.ResourceTemplate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceTemplate {
    pub server: String,
    pub name: String,
    #[serde(rename = "uriTemplate")]
    pub uri_template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `Mcp.ResourceCatalog`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCatalog {
    pub resources: Vec<Resource>,
    pub templates: Vec<ResourceTemplate>,
}

/// `Mcp.ResourceContentPart` — tagged union on `type`. `meta` is the part's `_meta` as the server sent it (2.5.1,
/// #68890): MCP Apps keep a view's CSP and permissions there. It is for MCP App hosts, not for the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ResourceContentPart {
    #[serde(rename = "text")]
    Text {
        uri: String,
        text: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Map<String, serde_json::Value>>,
    },
    #[serde(rename = "blob")]
    Blob {
        uri: String,
        blob: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Map<String, serde_json::Value>>,
    },
}

/// `Mcp.ResourceContent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceContent {
    pub server: String,
    pub uri: String,
    pub contents: Vec<ResourceContentPart>,
}

/// An MCP tool definition tagged with the server that owns it (`Mcp.Tool`). `raw` is the
/// definition exactly as the server sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub server: String,
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub output_schema: Option<Value>,
    /// `config.codemode` when set (`toTool`, `index.ts:304-308`).
    pub codemode: Option<bool>,
    pub raw: Map<String, Value>,
}

impl Tool {
    pub(crate) fn from_raw(server: &str, codemode: Option<bool>, raw: Map<String, Value>) -> Option<Self> {
        let name = raw.get("name")?.as_str()?.to_string();
        Some(Self {
            server: server.to_string(),
            name,
            description: raw.get("description").and_then(Value::as_str).map(String::from),
            input_schema: raw.get("inputSchema").cloned(),
            output_schema: raw.get("outputSchema").cloned(),
            codemode,
            raw,
        })
    }

    /// Registry input schema: `inputSchema ?? {type:"object",properties:{}}`.
    pub fn registry_input(&self) -> Value {
        self.input_schema.clone().unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}))
    }

    /// Registry output schema: `outputSchema ?? {}`.
    pub fn registry_output(&self) -> Value {
        self.output_schema.clone().unwrap_or_else(|| Value::Object(Map::new()))
    }

    /// The direct tool id `<namespace>_<tool>`.
    pub fn prefixed_name(&self) -> String {
        crate::naming::tool_name(&self.server, &self.name)
    }
}

/// A prompt argument declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

/// An MCP prompt tagged with its server (`Mcp.Prompt`).
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub server: String,
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub arguments: Vec<PromptArgument>,
    pub raw: Map<String, Value>,
}

impl Prompt {
    pub(crate) fn from_raw(server: &str, raw: Map<String, Value>) -> Option<Self> {
        let name = raw.get("name")?.as_str()?.to_string();
        let arguments = raw
            .get("arguments")
            .and_then(|v| serde_json::from_value::<Vec<PromptArgument>>(v.clone()).ok())
            .unwrap_or_default();
        Some(Self {
            server: server.to_string(),
            name,
            title: raw.get("title").and_then(Value::as_str).map(String::from),
            description: raw.get("description").and_then(Value::as_str).map(String::from),
            arguments,
            raw,
        })
    }
}

/// `GetPromptResult` tagged with server and prompt name (`Mcp.PromptResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct PromptResult {
    pub server: String,
    pub name: String,
    pub description: Option<String>,
    /// `PromptMessage[]` as sent by the server (`{role, content}`).
    pub messages: Vec<Value>,
    pub raw: Map<String, Value>,
}

/// `McpClient.CallToolContent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CallToolContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "media")]
    Media {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        /// The embedded resource's URI (`resource.uri`), for blobs of `resource` parts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
}

/// `Mcp.ToolResult`: `{isError, structured?, content, server, tool}`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallToolResult {
    pub is_error: bool,
    pub structured: Option<Value>,
    pub content: Vec<CallToolContent>,
    /// The content blocks as the server sent them, for MCP App views; `content` is what the model gets (2.5.1).
    pub blocks: Vec<Map<String, Value>>,
    /// The result's `_meta`, when it is an object (2.5.1).
    pub meta: Option<Map<String, Value>>,
}

/// The MCP Apps extension, which servers check before attaching views to their tools (`Mcp.APP_EXTENSION`).
pub const APP_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// The type of an MCP App's view, an HTML document (`Mcp.APP_MIME`).
pub const APP_MIME: &str = "text/html;profile=mcp-app";

/// `appView`: the view an MCP Apps tool names in `_meta.ui` and who may call it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppView {
    /// The view's `ui://` URI; `None` for a tool without one.
    pub resource_uri: Option<String>,
    /// `_meta.ui.visibility`; `["model", "app"]` when the tool sets none.
    pub visibility: Vec<Value>,
}

impl AppView {
    /// The model may see and call the tool.
    pub fn for_model(&self) -> bool {
        self.visibility.iter().any(|v| v == "model")
    }

    /// The server's MCP App may call the tool.
    pub fn for_app(&self) -> bool {
        self.visibility.iter().any(|v| v == "app")
    }
}

impl Tool {
    /// `appView(tool)` (`tool/mcp.ts`): `_meta.ui.resourceUri`, or the extension's deprecated `_meta["ui/resourceUri"]`
    /// that servers still send, when it is a `ui://` URI; and `_meta.ui.visibility` when it is an array.
    pub fn app_view(&self) -> AppView {
        let meta = self.raw.get("_meta").and_then(Value::as_object);
        let ui = meta.and_then(|m| m.get("ui")).and_then(Value::as_object);
        let uri = match ui.and_then(|ui| ui.get("resourceUri")) {
            Some(Value::String(uri)) => Some(uri.as_str()),
            _ => meta.and_then(|m| m.get("ui/resourceUri")).and_then(Value::as_str),
        };
        AppView {
            resource_uri: uri.filter(|uri| uri.starts_with("ui://")).map(String::from),
            visibility: match ui.and_then(|ui| ui.get("visibility")) {
                Some(Value::Array(visibility)) => visibility.clone(),
                _ => vec![Value::from("model"), Value::from("app")],
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub server: String,
    pub tool: String,
    pub is_error: bool,
    pub structured: Option<Value>,
    pub content: Vec<CallToolContent>,
    /// The content blocks as the server sent them, for MCP App views (2.5.1).
    pub blocks: Vec<Map<String, Value>>,
    /// The result's `_meta`, when it is an object (2.5.1).
    pub meta: Option<Map<String, Value>>,
}

/// `toCallToolResult` (`client.ts:399-418`).
pub fn to_call_tool_result(result: &Value) -> CallToolResult {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| parts.iter().flat_map(map_content_part).collect())
        .unwrap_or_default();
    CallToolResult {
        is_error: result.get("isError") == Some(&Value::Bool(true)),
        structured: result.get("structuredContent").cloned(),
        content,
        blocks: result
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| parts.iter().filter_map(|part| part.as_object().cloned()).collect())
            .unwrap_or_default(),
        meta: result.get("_meta").and_then(Value::as_object).cloned(),
    }
}

fn map_content_part(part: &Value) -> Vec<CallToolContent> {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    match part.get("type").and_then(Value::as_str) {
        Some("text") => vec![CallToolContent::Text { text: s(part, "text").unwrap_or_default() }],
        Some("image") | Some("audio") => vec![CallToolContent::Media {
            data: s(part, "data").unwrap_or_default(),
            mime_type: s(part, "mimeType").unwrap_or_default(),
            uri: None,
        }],
        Some("resource_link") => vec![CallToolContent::Text { text: s(part, "uri").unwrap_or_default() }],
        Some("resource") => {
            let resource = part.get("resource").cloned().unwrap_or(Value::Null);
            if let Some(text) = resource.get("text").and_then(Value::as_str) {
                return vec![CallToolContent::Text { text: text.to_string() }];
            }
            if let (Some(blob), Some(mime)) =
                (resource.get("blob").and_then(Value::as_str), resource.get("mimeType").and_then(Value::as_str))
            {
                return vec![CallToolContent::Media {
                    data: blob.to_string(),
                    mime_type: mime.to_string(),
                    uri: s(&resource, "uri"),
                }];
            }
            vec![CallToolContent::Text { text: s(&resource, "uri").unwrap_or_default() }]
        }
        _ => vec![],
    }
}

/// Client identity sent in `initialize` (`Implementation`). Upstream default is
/// `{name:"opencode", version:"unknown"}`; the server overrides the version with the app version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

impl Default for ClientInfo {
    fn default() -> Self {
        Self { name: "opencode".into(), version: "unknown".into() }
    }
}

/// Ephemeral bus events published by the registry; payload `{server}`, except the experimental MCP Events ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpEvent {
    /// `mcp.tools.changed`
    ToolsChanged { server: String },
    /// `mcp.resources.changed`
    ResourcesChanged { server: String },
    /// `mcp.status.changed`
    StatusChanged { server: String },
    /// `mcp.prompts.changed` (core-local)
    PromptsChanged { server: String },
    /// `mcp.skills.changed` (internal): the skills a server lists, or the ones it kept while down, changed.
    SkillsChanged { server: String },
    /// `experimental.mcp.event` (public): one event of a followed subscription, `{id, server, name, eventId,
    /// timestamp, data, cursor, truncated?}`.
    ExperimentalEvent { data: Value },
    /// `experimental.mcp.subscription.changed` (internal): a subscription's status changed, or it was added or removed.
    ExperimentalSubscriptionChanged { id: String },
}

impl McpEvent {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::ToolsChanged { .. } => "mcp.tools.changed",
            Self::ResourcesChanged { .. } => "mcp.resources.changed",
            Self::StatusChanged { .. } => "mcp.status.changed",
            Self::PromptsChanged { .. } => "mcp.prompts.changed",
            Self::SkillsChanged { .. } => "mcp.skills.changed",
            Self::ExperimentalEvent { .. } => "experimental.mcp.event",
            Self::ExperimentalSubscriptionChanged { .. } => "experimental.mcp.subscription.changed",
        }
    }

    /// The server the event is about (empty for a subscription change).
    pub fn server(&self) -> &str {
        match self {
            Self::ToolsChanged { server }
            | Self::ResourcesChanged { server }
            | Self::StatusChanged { server }
            | Self::PromptsChanged { server }
            | Self::SkillsChanged { server } => server,
            Self::ExperimentalEvent { data } => data.get("server").and_then(Value::as_str).unwrap_or_default(),
            Self::ExperimentalSubscriptionChanged { .. } => "",
        }
    }

    /// The bus payload: `{"server": "<name>"}`, the event itself, or `{"id"}`.
    pub fn payload(&self) -> Value {
        match self {
            Self::ExperimentalEvent { data } => data.clone(),
            Self::ExperimentalSubscriptionChanged { id } => serde_json::json!({ "id": id }),
            _ => serde_json::json!({ "server": self.server() }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_shapes() {
        assert_eq!(serde_json::to_value(Status::Connected).unwrap(), json!({"status":"connected"}));
        assert_eq!(serde_json::to_value(Status::failed("x")).unwrap(), json!({"status":"failed","error":"x"}));
        assert_eq!(
            serde_json::to_value(ServerInfo { name: "a".into(), status: Status::needs_auth("y"), title: None, integration_id: Some("mcp_1".into()) })
                .unwrap(),
            json!({"name":"a","status":{"status":"needs_auth","error":"y"},"integrationID":"mcp_1"})
        );
    }

    /// `appView` (2.5.1 `tool/mcp.ts`): the view's `ui://` URI from `_meta.ui.resourceUri` or the deprecated
    /// `_meta["ui/resourceUri"]`, and who may call the tool.
    #[test]
    fn app_views() {
        let view = |meta: Value| {
            let mut raw = json!({"name": "chart", "inputSchema": {"type": "object"}});
            if !meta.is_null() {
                raw["_meta"] = meta;
            }
            Tool::from_raw("charts", None, raw.as_object().cloned().unwrap()).unwrap().app_view()
        };
        let everyone = vec![json!("model"), json!("app")];
        assert_eq!(view(Value::Null), AppView { resource_uri: None, visibility: everyone.clone() });
        let chart = view(json!({"ui": {"resourceUri": "ui://charts/chart"}}));
        assert_eq!(chart, AppView { resource_uri: Some("ui://charts/chart".into()), visibility: everyone.clone() });
        assert!(chart.for_model() && chart.for_app());
        let refresh = view(json!({"ui": {"resourceUri": "ui://charts/chart", "visibility": ["app"]}}));
        assert!(!refresh.for_model() && refresh.for_app());
        assert_eq!(view(json!({"ui/resourceUri": "ui://charts/old"})).resource_uri.as_deref(), Some("ui://charts/old"));
        // `ui.resourceUri` wins when it is a string, even one that isn't a view.
        assert_eq!(view(json!({"ui": {"resourceUri": "https://x"}, "ui/resourceUri": "ui://charts/old"})).resource_uri, None);
        assert_eq!(view(json!({"ui": {"resourceUri": 1}, "ui/resourceUri": "ui://charts/old"})).resource_uri.as_deref(), Some("ui://charts/old"));
        // A visibility that isn't an array is everyone's; an empty one is no one's.
        assert_eq!(view(json!({"ui": {"visibility": "app"}})).visibility, everyone);
        let none = view(json!({"ui": {"visibility": []}}));
        assert!(!none.for_model() && !none.for_app());
    }

    #[test]
    fn tool_result_mapping() {
        let result = to_call_tool_result(&json!({
            "isError": true,
            "structuredContent": {"a": 1},
            "content": [
                {"type": "text", "text": "hi"},
                {"type": "image", "data": "AAA", "mimeType": "image/png"},
                {"type": "audio", "data": "BBB", "mimeType": "audio/wav"},
                {"type": "resource_link", "uri": "file:///x", "name": "x"},
                {"type": "resource", "resource": {"uri": "a://t", "text": "embedded"}},
                {"type": "resource", "resource": {"uri": "a://b", "blob": "CCC", "mimeType": "application/pdf"}},
                {"type": "resource", "resource": {"uri": "a://c", "blob": "DDD"}},
                {"type": "unknown"}
            ]
        }));
        assert!(result.is_error);
        assert_eq!(result.structured, Some(json!({"a": 1})));
        assert_eq!(
            serde_json::to_value(&result.content).unwrap(),
            json!([
                {"type":"text","text":"hi"},
                {"type":"media","data":"AAA","mimeType":"image/png"},
                {"type":"media","data":"BBB","mimeType":"audio/wav"},
                {"type":"text","text":"file:///x"},
                {"type":"text","text":"embedded"},
                {"type":"media","data":"CCC","mimeType":"application/pdf","uri":"a://b"},
                {"type":"text","text":"a://c"}
            ])
        );
        assert!(!to_call_tool_result(&json!({"content": [], "isError": "true"})).is_error);
        // The view's copy keeps every block as sent, and the result keeps an object `_meta` (2.5.1).
        assert_eq!(result.blocks.len(), 8);
        assert_eq!(result.blocks[3], json!({"type": "resource_link", "uri": "file:///x", "name": "x"}).as_object().cloned().unwrap());
        assert_eq!(result.meta, None);
        let meta = to_call_tool_result(&json!({"content": [], "_meta": {"rendered": "chart"}}));
        assert_eq!(meta.meta, json!({"rendered": "chart"}).as_object().cloned());
        assert_eq!(to_call_tool_result(&json!({"content": [], "_meta": [1]})).meta, None);
    }
}
