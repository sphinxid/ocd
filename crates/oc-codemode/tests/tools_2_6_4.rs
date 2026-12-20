//! 2.6.4's tool resolution: unlisted tools (`tool-paths.test.ts` "unlisted tools", #69434), which a host offers
//! outside the catalog, and a session cell's tool-call budget (`codemode.test.ts` "a session cell reusing a runId gets
//! a fresh tool-call budget", #70219).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError, Unlisted};
use oc_codemode::session::{CellOptions, SessionOptions};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::ToolSchema;
use serde_json::json;

fn echo(path: &str, description: &str) -> ToolDef {
    ToolDef {
        path: path.into(),
        description: description.into(),
        input: ToolSchema::Json(json!({ "type": "object", "properties": {} })),
        freeform: false,
        output: Some(ToolSchema::Json(json!({ "type": "string" }))),
    }
}

/// Answers `shop.show` with "shown", an unlisted tool with "ok", and offers `secret` only when `offered` says so.
struct Shop {
    offered: bool,
}

impl Host for Shop {
    fn call(&self, path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let value = match path {
            "shop.show" => "shown",
            "secret" => "no",
            _ => "ok",
        };
        Box::pin(async move { Ok(Some(json!(value))) })
    }

    fn unlisted(&self, path: &str) -> Option<Unlisted> {
        match path {
            "acme.echo" | "acme_echo" => Some(Unlisted { tool: echo(path, "Aliased"), offered: true }),
            "secret" => Some(Unlisted { tool: echo(path, "Secret"), offered: self.offered }),
            _ => None,
        }
    }
}

fn runtime(offered: bool, limits: ExecutionLimits) -> CodeMode {
    let tools = vec![ToolEntry::Tool(echo("shop.show", "Show"))];
    CodeMode::new(tools, Arc::new(Shop { offered }), Vec::new(), limits).unwrap()
}

async fn run(runtime: &CodeMode, code: &str) -> Json {
    runtime.execute(code).await.to_json()
}

// tool-paths.test.ts "hidden from discovery and logs each alias path".
#[tokio::test(flavor = "current_thread")]
async fn unlisted_tools_are_hidden_from_discovery() {
    let runtime = runtime(true, ExecutionLimits::default());
    let found = run(&runtime, r#"return [Object.keys(tools), search("acme").items]"#).await;
    assert_eq!(found["value"], json!([["shop"], []]), "{found}");
    let called = run(&runtime, "return [await tools.acme.echo({}), await tools.acme_echo({})]").await;
    assert_eq!(called["value"], json!(["ok", "ok"]), "{called}");
    assert_eq!(called["toolCalls"], json!([{ "name": "acme.echo" }, { "name": "acme_echo" }]), "{called}");
}

// tool-paths.test.ts "unoffered call fails as unknown without debiting maxToolCalls".
#[tokio::test(flavor = "current_thread")]
async fn an_unoffered_call_is_unknown_and_costs_nothing() {
    let limits = ExecutionLimits { max_tool_calls: Some(1.0), ..ExecutionLimits::default() };
    let unoffered = runtime(false, limits);
    let result = run(&unoffered, "return [await tools.secret({}).catch((e) => e.message), await tools.shop.show({})]").await;
    assert_eq!(result["value"], json!(["Unknown tool 'secret'.", "shown"]), "{result}");
    assert_eq!(result["toolCalls"], json!([{ "name": "shop.show" }]), "{result}");
    // Offered, it counts.
    let offered = runtime(true, limits);
    let result = run(&offered, "return [await tools.secret({}), await tools.shop.show({}).catch((e) => e.message)]").await;
    assert_eq!(result["value"][0], json!("no"), "{result}");
    assert_ne!(result["value"][1], json!("shown"), "{result}");
}

// codemode.test.ts "a session cell reusing a runId gets a fresh tool-call budget" (#70219).
#[tokio::test(flavor = "current_thread")]
async fn a_session_cell_reusing_a_run_id_gets_a_fresh_budget() {
    let limits = ExecutionLimits { max_tool_calls: Some(2.0), ..ExecutionLimits::default() };
    let runtime = runtime(true, limits);
    let session = runtime.session(SessionOptions::default());
    let code = "return (await tools.shop.show({})) + (await tools.shop.show({}))";
    // Each cell drops its calls from the session's shared history, so the same runId starts over at zero.
    for _ in 0..3 {
        let result = session.eval(code, CellOptions { run_id: Some("same".into()), ..CellOptions::default() }).await.to_json();
        assert_eq!((result["ok"].clone(), result["value"].clone()), (json!(true), json!("shownshown")), "{result}");
    }
}
