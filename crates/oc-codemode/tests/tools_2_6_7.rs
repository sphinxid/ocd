//! 2.6.7's Code Mode fixes: an empty enum renders `never` (`signature.test.ts` "renders an empty enum as never",
//! #74435), and an UnknownTool diagnostic never suggests the name it rejects (`tool-paths.test.ts` "a
//! display-prefixed walk points to the extra tools segment", #74479).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::{json_schema_to_typescript, ToolSchema};
use serde_json::json;

#[test]
fn renders_an_empty_enum_as_never() {
    assert_eq!(json_schema_to_typescript(&json!({ "enum": [] }), false), "never");
    assert_eq!(
        json_schema_to_typescript(
            &json!({
                "type": "object",
                "properties": { "x": { "enum": [] }, "label": { "type": "string" } },
                "required": ["x", "label"],
            }),
            false,
        ),
        "{ x: never; label: string }"
    );
}

fn echo(path: &str, description: &str) -> ToolDef {
    ToolDef {
        path: path.into(),
        description: description.into(),
        input: ToolSchema::Json(json!({ "type": "object", "properties": {} })),
        freeform: false,
        output: Some(ToolSchema::Json(json!({ "type": "string" }))),
    }
}

struct Shop;

impl Host for Shop {
    fn call(&self, path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let value = if path == "shop.show" { "shown" } else { "listed" };
        Box::pin(async move { Ok(Some(json!(value))) })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_display_prefixed_walk_points_to_the_extra_tools_segment() {
    let tools = vec![ToolEntry::Tool(echo("shop.show", "Show")), ToolEntry::Tool(echo("shop.list", "List"))];
    let runtime = CodeMode::new(tools, Arc::new(Shop), Vec::new(), ExecutionLimits::default()).unwrap();
    let result = runtime
        .execute(
            r#"let fn = tools
       for (const segment of "tools.shop.show".split(".")) fn = fn[segment]
       return await fn({})"#,
        )
        .await
        .to_json();
    assert_eq!(result["ok"], json!(false), "{result}");
    assert_eq!(result["error"]["kind"], json!("UnknownTool"), "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Error: Unknown tool 'tools.tools.shop.show'. Did you mean tools.shop.show?\n"),
        "{message}"
    );
    assert_eq!(result["error"]["suggestions"], json!(["Use search to find available tools."]), "{result}");
    // A near miss that differs from its suggestion keeps the plain name.
    let result = runtime.execute("return await tools.shop.shows({})").await.to_json();
    assert_eq!(
        result["error"]["message"],
        json!("Error: Unknown tool 'shop.shows'. Did you mean tools.shop.show?\n    at <program>:1:14"),
        "{result}"
    );
}
