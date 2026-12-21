//! Session snapshots (`codemode_repl`) beyond the recorded corpus: the build check, and what a restore cannot carry
//! over (ocd saves values, not its interpreter's suspended frames, so these are documented differences).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{Host, HttpClient, HttpRequest, HttpResponse, Json, ToolCallError};
use oc_codemode::session::{CellOptions, SessionOptions, build_id};
use serde_json::json;

struct NoTools;

impl Host for NoTools {
    fn call(&self, _path: &str, _input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        Box::pin(async { Ok(None) })
    }
}

struct Mock;

impl HttpClient for Mock {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, String>> {
        Box::pin(async move {
            Ok(HttpResponse {
                url: request.url.clone(),
                status: 200,
                status_text: "OK".into(),
                redirected: false,
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: b"body".to_vec(),
            })
        })
    }
}

fn runtime() -> CodeMode {
    let extensions = vec![oc_codemode::web::extension(Arc::new(Mock))];
    CodeMode::new(Vec::new(), Arc::new(NoTools), extensions, ExecutionLimits::default()).unwrap()
}

async fn value(session: &oc_codemode::session::Session, code: &str) -> serde_json::Value {
    session.eval(code, CellOptions::default()).await.to_json()
}

#[tokio::test(flavor = "current_thread")]
async fn snapshots_from_another_build_or_not_json_are_refused() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    value(&session, "let kept = 1").await;
    let saved = session.save(None).await.unwrap();
    let text = String::from_utf8(saved.clone()).unwrap();
    assert!(text.contains(build_id()));

    let other = text.replace(build_id(), "ocd-codemode 0.0.0+session-0");
    let error = runtime.restore_session(other.as_bytes(), SessionOptions::default()).err().unwrap();
    assert_eq!(
        error.0,
        format!(
            "This state was saved by another ocd build (ocd-codemode 0.0.0+session-0); this runtime is {}, so it can't resume it.",
            build_id()
        )
    );
    let error = runtime.restore_session(b"\xff not json", SessionOptions::default()).err().unwrap();
    assert!(error.0.starts_with("Invalid snapshot: the bytes are not UTF-8 JSON ("), "{}", error.0);

    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    assert_eq!(value(&restored, "kept").await["value"], json!(1));
}

#[tokio::test(flavor = "current_thread")]
async fn a_held_fetch_response_is_lost() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    let held = value(&session, "const res = await fetch('https://example.test/a'); res.status").await;
    assert_eq!(held["value"], json!(200));
    let saved = session.save(None).await.unwrap();
    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    let after = value(&restored, "let r; try { await res.text() } catch (e) { r = [e.name, e.message] } [res.status, res.url, r]").await;
    assert_eq!(
        after["value"],
        json!([
            200,
            "https://example.test/a",
            ["TypeError", "The function text came from the host and was lost when the run was suspended; get it again after resuming."]
        ])
    );
    // A new request works as before.
    let fresh = value(&restored, "await (await fetch('https://example.test/b')).text()").await;
    assert_eq!(fresh["value"], json!("body"));
}

#[tokio::test(flavor = "current_thread")]
async fn suspended_generators_and_pending_promises_are_lost() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    value(&session, "function* g() { yield 1; yield 2 } const it = g(); it.next(); const pending = new Promise(() => {}); const done = Promise.resolve('d')").await;
    let saved = session.save(None).await.unwrap();
    let restored = runtime.restore_session(&saved, SessionOptions::default()).unwrap();
    let after = value(
        &restored,
        "let r; try { it.next() } catch (e) { r = e.name } [r, [...g()], await Promise.race([pending, done]), typeof pending.then]",
    )
    .await;
    assert_eq!(after["value"], json!(["TypeError", [1, 2], "d", "function"]));
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_without_a_store_cannot_unload_and_an_idle_one_saves() {
    let runtime = runtime();
    let session = runtime.session(SessionOptions::default());
    assert_eq!(
        session.unload(None).await.err().unwrap().0,
        "The session has no store configured for unloading bindings."
    );
    let saved = session.save(Some(10)).await.err().unwrap();
    assert!(saved.0.starts_with("The session's state takes "), "{}", saved.0);
    assert!(saved.0.ends_with(" bytes, more than the 10-byte limit, so it couldn't be saved."), "{}", saved.0);
}

/// An in-memory store for the shape test.
#[derive(Default)]
struct Blobs(std::sync::Mutex<Vec<Vec<u8>>>);

impl oc_codemode::session::SessionStore for Blobs {
    fn put(&self, bytes: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
        let mut blobs = self.0.lock().unwrap();
        blobs.push(bytes);
        let key = format!("k{}", blobs.len());
        Box::pin(async move { Ok(key) })
    }
    fn get(&self, key: &str) -> BoxFuture<'static, Result<Vec<u8>, String>> {
        let found = key[1..].parse::<usize>().ok().and_then(|i| self.0.lock().unwrap().get(i - 1).cloned());
        Box::pin(async move { found.ok_or_else(|| "no blob".to_string()) })
    }
}

/// The value tags a snapshot writes (`["o", 1]`, `["s", "text"]`, ...).
const TAGS: &[&str] = &["u", "s", "S", "i", "y", "o", "b", "x", "n", "t", "h", "c", "e", "g", "d", "a"];

/// What a snapshot's records look like: the fields of each kind of record and the value tags, not the values.
fn shape(doc: &serde_json::Value) -> String {
    use serde_json::Value as J;
    let mut out = std::collections::BTreeSet::new();
    let keys = |v: &J| v.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default();
    out.insert(format!("doc {}", keys(doc)));
    for (list, what) in [("bindings", "binding"), ("orphans", "orphan")] {
        for item in doc[list].as_array().into_iter().flatten() {
            out.insert(format!("{what} [{}]", item.as_array().map(Vec::len).unwrap_or(0)));
        }
    }
    for (list, what) in [("islands", "island"), ("changed", "changed")] {
        for item in doc[list].as_array().into_iter().flatten() {
            out.insert(format!("{what} {}", keys(item)));
        }
    }
    for (list, what) in [("objs", "obj"), ("envs", "env"), ("cells", "cell")] {
        for item in doc["heap"][list].as_array().into_iter().flatten() {
            let kind = item["k"].as_str().map(|k| format!(" {k}")).unwrap_or_default();
            out.insert(format!("{what}{kind} {}", keys(item)));
        }
    }
    fn tags(v: &J, out: &mut std::collections::BTreeSet<String>) {
        match v {
            J::Array(items) => {
                if let Some(tag) = items.first().and_then(J::as_str)
                    && TAGS.contains(&tag)
                    && items.len() <= 4
                {
                    out.insert(format!("value {tag} [{}]", items.len()));
                }
                items.iter().for_each(|i| tags(i, out));
            }
            J::Object(map) => map.values().for_each(|i| tags(i, out)),
            _ => {}
        }
    }
    tags(doc, &mut out);
    out.into_iter().collect::<Vec<_>>().join("\n")
}

/// The snapshot's shape, pinned with the `session-N` revision of `build_id()`: if this test fails because the shape
/// changed, bump `FORMAT` and the revision in `src/snapshot.rs` (a host then reads older saved sessions as empty),
/// and pin both again here. The build id names the format, not the ocd release, so a release that leaves the
/// format alone keeps every saved session (as psychoscript 0.16.0's build id does).
#[tokio::test(flavor = "current_thread")]
async fn the_snapshot_shape_is_pinned_to_its_revision() {
    const BUILD: &str = "ocd-codemode session-3";
    const SHAPE: &str = "\
        binding [6]\n\
        cell h\n\
        cell u\n\
        cell v\n\
        changed path,props,proto,x,items\n\
        doc format,build,globalObject,counter,sources,bindings,orphans,islands,changed,console,heap\n\
        env p,src,v\n\
        island key,names,cells,summaries,externs\n\
        obj A p,x,props,k\n\
        obj B p,x,props,k,len,target,this,args\n\
        obj D p,x,props,k,t\n\
        obj Hd p,x,props,k,map,cookies\n\
        obj I p,x,props,k,c,t,i,m\n\
        obj I p,x,props,k,c,t,i,m,tag\n\
        obj M p,x,props,k,entries\n\
        obj N p,x,props,k,len,name\n\
        obj O p,x,props,k\n\
        obj P p,x,props,k,s,v\n\
        obj Q p,x,props,k,list\n\
        obj R p,x,props,k,src,fl,li\n\
        obj St p,x,props,k,entries\n\
        obj U p,x,props,k,href,params\n\
        obj W p,x,props,k,entries\n\
        obj WS p,x,props,k,entries\n\
        obj a p,x,props,k,items,el\n\
        obj ab p,x,props,k,mem\n\
        obj dv p,x,props,k,buf,mem,off,len\n\
        obj e p,x,props,k,host,stack\n\
        obj f p,x,props,k,len,src,loc,fk,env,home,class,text\n\
        obj u8 p,x,props,k,mem,off,len,node,ab\n\
        orphan [3]\n\
        value S [2]\n\
        value a [2]\n\
        value a [4]\n\
        value b [2]\n\
        value c [2]\n\
        value d [3]\n\
        value e [2]\n\
        value g [1]\n\
        value g [2]\n\
        value h [1]\n\
        value i [2]\n\
        value n [2]\n\
        value o [2]\n\
        value s [2]\n\
        value u [1]\n\
        value y [2]";
    assert_eq!(build_id(), BUILD, "the build id should not change without a change to the snapshot's shape");
    assert!(!build_id().contains(env!("CARGO_PKG_VERSION")));
    let runtime = runtime();
    let store = Arc::new(Blobs::default());
    let session = runtime.session(SessionOptions {
        store: Some(store.clone()),
        bindings: vec![("list".into(), json!([1, { "a": 1 }]))],
        ..Default::default()
    });
    let program = r#"
        const prims = [undefined, null, true, 1.5, -0, NaN, Infinity, "text", "\ud800", 10n, Symbol.iterator, , 3];
        const obj = { a: 1, get g() { return 1 }, set g(v) {} };
        Object.preventExtensions(Object.create(obj));
        function decl(a, b) { return a + b }
        const arrow = (x) => x + decl(1, 2);
        class Base { constructor() { this.v = 1 } static s = 1; m() { return super.toString() } }
        class Child extends Base { f = 2 }
        const inst = new Child();
        const bound = decl.bind(null, 1);
        const native = Math.max;
        const response = await fetch("https://example.test/a");
        const err = new TypeError("bad", { cause: 1 }); err.stack;
        const failed = (() => { try { null.x } catch (e) { return e } })();
        const promises = [Promise.resolve(1), Promise.reject(new Error("no")), new Promise(() => {})];
        promises[1].catch(() => {});
        const iter = [1, 2][Symbol.iterator](); iter.next();
        const mapIter = new Map([[1, 2]]).entries();
        const gen = (function* () { yield 1 })();
        const weak = new WeakMap([[obj, 1]]); const weakSet = new WeakSet([obj]);
        const date = new Date(0); const re = /a+/gi; re.lastIndex = 1;
        const map = new Map([["k", { v: 1 }]]); const set = new Set([1, "two"]);
        const params = new URLSearchParams("a=1&b=2"); const headers = new Headers({ "x-a": "1" });
        const url = new URL("https://example.test/p?q=1");
        const ab = new ArrayBuffer(4); const u8 = new Uint8Array(ab, 1, 2); const dv = new DataView(ab);
        const buf = Buffer.from("hi");
        const args = (function () { return arguments })(1, 2);
        Math.custom = { added: true }; delete Math.custom2; Object.preventExtensions(JSON);
        list[0] = 2;
        const unloadMe = { big: "u".repeat(10) };
        let redeclared = { old: true }; const holdsOld = () => redeclared;
        0
    "#;
    let ran = value(&session, program).await;
    assert_eq!(ran["ok"], json!(true), "{ran}");
    assert_eq!(value(&session, "let redeclared = 2; throw new Error('x'); let orphaned = 1").await["ok"], json!(false));
    session.unload(Some(vec!["unloadMe".into()])).await.unwrap();
    let saved = session.save_snapshot(None).await.unwrap();
    assert_eq!(saved.store_keys, vec!["k1".to_string()]);
    let doc: serde_json::Value = serde_json::from_slice(&saved.bytes).unwrap();
    let shape = shape(&doc);
    assert_eq!(shape, SHAPE, "the snapshot's shape changed; bump FORMAT and the session-N revision, then pin:\n{shape}");
}
