//! Host functions with own properties (2.4.5, psychoscript 0.11.0 `Host.fn(..., { properties })` and a plain extension
//! function's own enumerable members), so one global is both callable and has members, as 2.4.5's `agent(prompt)` and
//! `agent.start(...)` are; and a host tag function's `strings.raw`.
//!
//! The expectations are what 2.4.5's Code Mode gives for the same globals (an extension `host` whose `tag` is a plain
//! function with members, `agent` a `Host.fn` with `source` and `properties`, `made` returning a function with
//! members, and `raw` a tag function returning its strings, `strings.raw` and values), with the extension hooks
//! recorded.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{
    CallResult, Extension, ExtensionInvocation, GlobalsExtension, Host, HostCall, HostFn, HostValue, Json, ToolCallError,
};
use serde_json::json;

#[derive(Default)]
struct Hooks {
    calls: Mutex<Vec<String>>,
}

impl Host for Hooks {
    fn call(&self, _path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        Box::pin(async move { Ok(input) })
    }
    fn extension_before(&self, call: &ExtensionInvocation) -> BoxFuture<'static, Result<(), HostValue>> {
        self.calls.lock().unwrap().push(format!("before {} {} {:?}", call.extension, call.name, call.args));
        Box::pin(async { Ok(()) })
    }
    fn extension_after(&self, call: &ExtensionInvocation, _result: &CallResult) {
        self.calls.lock().unwrap().push(format!("after {}", call.name));
    }
}

fn ready(value: HostValue) -> HostCall {
    HostCall::Ready(Ok(value))
}

fn s(text: &str) -> HostValue {
    HostValue::String(text.into())
}

fn prefixed(prefix: &str, args: Vec<HostValue>) -> HostValue {
    HostValue::Array(std::iter::once(s(prefix)).chain(args).collect())
}

fn globals() -> Vec<(String, HostValue)> {
    let tag = HostFn::new("tag", 2, |args| ready(HostValue::Array(args)))
        .properties(vec![
            ("start".into(), HostFn::new("start", 1, |args| ready(prefixed("started", args))).into_value()),
            ("version".into(), HostValue::Number(2.0)),
            (
                "nested".into(),
                HostValue::Object(vec![(
                    "deep".into(),
                    HostFn::new("deep", 1, |args| ready(args.into_iter().next().unwrap_or(HostValue::Undefined))).into_value(),
                )]),
            ),
        ])
        .into_value();
    let start = HostFn::new("start", 1, |args| {
        HostCall::Pending(Box::pin(async move { Ok(prefixed("start", args)) }))
    })
    .asynchronous();
    let agent = HostFn::new("agent", 2, |args| ready(prefixed("called", args)))
        .properties(vec![
            ("start".into(), start.into_value()),
            ("limit".into(), HostValue::Number(5.0)),
            (
                "info".into(),
                HostValue::Object(vec![
                    ("label".into(), s("x")),
                    ("run".into(), HostFn::new("run", 1, |args| ready(prefixed("run", args))).into_value()),
                ]),
            ),
        ])
        .into_value();
    let made = HostFn::new("made", 0, |_| {
        let doubled = HostFn::new("", 1, |args| match args.first() {
            Some(HostValue::Number(n)) => ready(HostValue::Number(n * 2.0)),
            _ => ready(HostValue::Number(f64::NAN)),
        })
        .properties(vec![
            ("inner".into(), HostValue::Number(1.0)),
            (
                "helper".into(),
                HostFn::new("helper", 1, |args| match args.first() {
                    Some(HostValue::Number(n)) => ready(HostValue::Number(n + 1.0)),
                    _ => ready(HostValue::Number(f64::NAN)),
                })
                .into_value(),
            ),
        ]);
        ready(doubled.into_value())
    })
    .into_value();
    // `(strings, ...values) => [Array.from(strings), strings.raw ?? null, values]`
    let raw = HostFn::new("raw", 1, |args| {
        let mut args = args.into_iter();
        let (strings, raw) = match args.next() {
            Some(HostValue::WithRaw(items, raw)) => (HostValue::Array(items), HostValue::Array(raw)),
            Some(HostValue::Array(items)) => (HostValue::Array(items), HostValue::Null),
            _ => (HostValue::Array(Vec::new()), HostValue::Null),
        };
        ready(HostValue::Array(vec![strings, raw, HostValue::Array(args.collect())]))
    })
    .into_value();
    vec![("tag".into(), tag), ("agent".into(), agent), ("made".into(), made), ("raw".into(), raw)]
}

fn runtime(hooks: Arc<Hooks>) -> CodeMode {
    let extension: Arc<dyn Extension> = Arc::new(GlobalsExtension { name: "host".into(), globals: globals(), modules: Vec::new() });
    CodeMode::new(Vec::new(), hooks, vec![extension], ExecutionLimits { timeout_ms: Some(10_000.0), ..Default::default() })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_functions_carry_their_own_properties() {
    let hooks = Arc::new(Hooks::default());
    let target = runtime(hooks.clone());
    let cases: Vec<(&str, Json, Vec<&str>)> = vec![
        (
            "return [typeof tag, Object.keys(tag), tag.version, tag.start(1), tag.nested.deep(2), tag(3, 4), tag.name, tag.length]",
            json!(["function", ["start", "version", "nested"], 2, ["started", 1], 2, [3, 4], "tag", 2]),
            vec![
                "before host tag.start [1]",
                "after tag.start",
                "before host tag.nested.deep [2]",
                "after tag.nested.deep",
                "before host tag [3, 4]",
                "after tag",
            ],
        ),
        (
            "return [Object.getOwnPropertyNames(tag), Object.getOwnPropertyDescriptor(tag, 'version'), Object.getOwnPropertyDescriptor(tag, 'start').enumerable]",
            json!([["length", "name", "start", "version", "nested"], { "value": 2, "writable": true, "enumerable": true, "configurable": true }, true]),
            vec![],
        ),
        (
            "return [typeof agent, agent.name, agent.length, Object.keys(agent), agent.limit, agent('p'), await agent.start({ a: 1 }), agent.info.label, agent.info.run(7)]",
            json!(["function", "agent", 2, ["start", "limit", "info"], 5, ["called", "p"], ["start", { "a": 1 }], "x", ["run", 7]]),
            vec![
                "before host agent [\"p\"]",
                "after agent",
                "before host agent.start [{\"a\": 1}]",
                "after agent.start",
                "before host agent.info.run [7]",
                "after agent.info.run",
            ],
        ),
        ("tag.version = 3; delete tag.start; return [tag.version, Object.keys(tag)]", json!([3, ["version", "nested"]]), vec![]),
        ("return JSON.stringify({ tag, agent })", json!("{}"), vec![]),
        (
            "const f = made(); return [typeof f, f(2), f.inner, f.helper(3), Object.keys(f), f.name]",
            json!(["function", 4, 1, 4, ["inner", "helper"], ""]),
            vec!["before host made []", "after made"],
        ),
        ("return { a: agent.start }", json!({}), vec![]),
        ("const t = tag; return t.start === tag.start", json!(true), vec![]),
        (
            "try { return new agent.start() } catch (e) { return [e.name, e.message] }",
            json!(["TypeError", "new agent.start(...) is not supported; call agent.start(...) without new instead."]),
            vec![],
        ),
        (
            "return [agent.start.name, agent.start.length, tag.start.name, tag.nested.deep.name, agent.info.run.name]",
            json!(["start", 1, "start", "deep", "run"]),
            vec![],
        ),
        (
            "return [tag instanceof Function, Object.getPrototypeOf(tag) === Function.prototype, String(tag).slice(0, 40)]",
            // 2.4.6 (psychoscript 0.15.0): a host function converts to `function name() { [native code] }`.
            json!([true, true, "function tag() { [native code] }"]),
            vec![],
        ),
    ];
    for (code, expected, calls) in cases {
        hooks.calls.lock().unwrap().clear();
        let result = target.execute(code).await.to_json();
        assert_eq!(result, json!({ "ok": true, "value": expected, "toolCalls": [] }), "{code}");
        assert_eq!(*hooks.calls.lock().unwrap(), calls, "{code}");
    }
    let shown = target.execute("console.log(tag); console.log(agent); console.log({ tag }); return 1").await.to_json();
    assert_eq!(shown["logs"], json!(["[opaque reference]", "[opaque reference]", "{\"tag\":[opaque reference]}"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_tag_function_gets_the_raw_strings() {
    let target = runtime(Arc::new(Hooks::default()));
    let cases = [
        ("return raw`a${1}b${'x'}c`", json!([["a", "b", "c"], ["a", "b", "c"], [1, "x"]])),
        ("return raw`a\\n${1}`", json!([["a\n", ""], ["a\\n", ""], [1]])),
        // Any array with a `raw` array, as psychoscript reads it.
        ("const s = ['a', 'b']; s.raw = ['A', 'B']; return raw(s, 1)", json!([["a", "b"], ["A", "B"], [1]])),
        ("return raw(['a'], 1)", json!([["a"], null, [1]])),
    ];
    for (code, expected) in cases {
        let result = target.execute(code).await.to_json();
        assert_eq!(result, json!({ "ok": true, "value": expected, "toolCalls": [] }), "{code}");
    }
}
