//! Typed arrays and ArrayBuffers at the boundaries (2.6.4, psychoscript 0.20.0): upstream `extensions.test.ts`'
//! "typed arrays cross as copies in both directions" and "ArrayBuffers cross as copies in both directions", and
//! `codemode.test.ts`' "CodeMode typed arrays".

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{GlobalsExtension, Host, HostCall, HostValue, NoTools, ToolCallError, host_fn};
use oc_codemode::object::ElementKind;
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use serde_json::{Value as Json, json};

fn runtime(globals: Vec<(String, HostValue)>) -> CodeMode {
    let extension = GlobalsExtension { name: "bin".into(), globals, modules: Vec::new() };
    CodeMode::new(Vec::new(), Arc::new(NoTools), vec![Arc::new(extension)], ExecutionLimits::default()).unwrap()
}

/// The class a host function sees an argument as.
fn class_of(value: &HostValue) -> String {
    match value {
        HostValue::Bytes(_) => "Uint8Array".into(),
        HostValue::Buffer(_) => "Buffer".into(),
        HostValue::Typed(kind, _) => kind.name().into(),
        HostValue::ArrayBuffer(_) => "ArrayBuffer".into(),
        other => format!("{other:?}"),
    }
}

#[tokio::test]
async fn typed_arrays_cross_as_copies_in_both_directions() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let target = runtime(vec![
        ("stored".into(), host_fn("stored", 0, |_| HostCall::Ready(Ok(HostValue::Bytes(vec![1, 2, 3]))))),
        (
            "wide".into(),
            host_fn("wide", 0, |_| HostCall::Ready(Ok(HostValue::Typed(ElementKind::Uint16, vec![7, 0, 8, 0])))),
        ),
        (
            "first".into(),
            host_fn("first", 1, move |args| {
                let value = args.into_iter().next().unwrap_or(HostValue::Undefined);
                let name = class_of(&value);
                kept.lock().unwrap().push(value);
                HostCall::Ready(Ok(HostValue::String(name)))
            }),
        ),
    ]);
    let code = "const b = stored(); b[0] = 42; const w = wide(); w[0] = 12; const mine = new Uint8Array([5])
         const name = first(mine); const wname = first(w)
         return [[...b], [...stored()], b instanceof Uint8Array, name, mine[0], [...w], [...wide()], w instanceof Uint16Array, wname]";
    let result = target.execute(code).await.to_json();
    assert_eq!(
        result["value"],
        json!([[42, 2, 3], [1, 2, 3], true, "Uint8Array", 5, [12, 8], [7, 8], true, "Uint16Array"]),
        "{result}"
    );
    // The host got copies: the program's later writes never reach them.
    let seen = seen.lock().unwrap();
    assert!(matches!(&seen[0], HostValue::Bytes(b) if b == &[5]), "{:?}", seen[0]);
    assert!(matches!(&seen[1], HostValue::Typed(ElementKind::Uint16, b) if b == &[12, 0, 8, 0]), "{:?}", seen[1]);
    let result = target.execute("wide()").await.to_json();
    assert_eq!(result["error"]["kind"], "InvalidDataValue", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("A Uint16Array cannot cross to the host as data"), "{message}");
}

#[tokio::test]
async fn array_buffers_cross_as_copies_in_both_directions() {
    let held = Arc::new(Mutex::new(Vec::new()));
    let kept = held.clone();
    let target = runtime(vec![(
        "keep".into(),
        host_fn("keep", 1, move |args| {
            let value = args.into_iter().next().unwrap_or(HostValue::Undefined);
            kept.lock().unwrap().push(value.clone());
            HostCall::Ready(Ok(value))
        }),
    )]);
    let code = "const buf = keep(new Uint8Array([1, 2]).buffer)
         new DataView(buf).setUint8(0, 9)
         return [buf instanceof ArrayBuffer, ...new Uint8Array(buf)]";
    let result = target.execute(code).await.to_json();
    assert_eq!(result["value"], json!([true, 9, 2]), "{result}");
    assert!(matches!(&held.lock().unwrap()[0], HostValue::ArrayBuffer(b) if b == &[1, 2]));

    // Before 2.6.4 (`arrayBuffers: "bytes"`), the host got and gave back a Uint8Array.
    held.lock().unwrap().clear();
    let code = "const b = keep(new Uint8Array([1, 2]).buffer); return [b instanceof ArrayBuffer, b instanceof Uint8Array, ...b]";
    let result = target.with_preserved_array_buffers(false).execute(code).await.to_json();
    assert_eq!(result["value"], json!([false, true, 1, 2]), "{result}");
    assert!(matches!(&held.lock().unwrap()[0], HostValue::Bytes(b) if b == &[1, 2]));
}

#[tokio::test]
async fn exposes_all_standard_typed_array_views_over_shared_array_buffers() {
    let code = "
          const buf = new ArrayBuffer(16)
          const u32 = new Uint32Array(buf, 0, 2)
          const i32 = new Int32Array(buf, 0, 2)
          const u16 = new Uint16Array(buf, 0, 4)
          const f64 = new Float64Array(buf, 8, 1)
          const bi = new BigInt64Array([10n, -20n])
          u32[0] = 0x00020001
          i32[1] = -7
          f64[0] = 3.5
          return [u16[0], u16[1], u32[1], i32[1], f64[0], String(bi)]
        ";
    let result = runtime(Vec::new()).execute(code).await.to_json();
    assert_eq!(result["value"], json!([1, 2, 0xfffffff9u32, -7, 3.5, "10,-20"]), "{result}");
}

struct Echo;

impl Host for Echo {
    fn call(&self, _path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        Box::pin(async move { Ok(input) })
    }
}

#[tokio::test]
async fn refuses_passing_array_buffers_and_typed_arrays_to_tools() {
    let echo = ToolDef::new("echo", "Echo input", json!({ "type": "object", "properties": { "v": {} } }));
    let runtime =
        CodeMode::new(vec![ToolEntry::Tool(echo)], Arc::new(Echo), Vec::new(), ExecutionLimits::default()).unwrap();
    for (expr, expected) in [
        ("new ArrayBuffer(2)", "An ArrayBuffer cannot cross to a tool"),
        ("new Uint8Array([1, 2])", "A Uint8Array cannot cross to a tool"),
        ("new Float32Array([1, 2])", "A Float32Array cannot cross to a tool"),
        ("new Int32Array([1, 2])", "An Int32Array cannot cross to a tool"),
        ("new BigInt64Array([1n, 2n])", "A BigInt64Array cannot cross to a tool"),
    ] {
        let result = runtime.execute(&format!("await tools.echo({{ v: {expr} }})")).await.to_json();
        assert_eq!(result["ok"], false, "{expr}: {result}");
        assert_eq!(result["error"]["kind"], "InvalidDataValue", "{expr}: {result}");
        let message = result["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{expr}: {message}");
    }
}
