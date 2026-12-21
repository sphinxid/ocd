//! opencode 2.4.5 full Code Mode's `Bun` global (`tool-execute.test.ts` "Bun"): `Bun.file`, `Bun.write` and
//! `Bun.Glob` over the session's files, with the permissions the file tools ask, the rows they show and the changes
//! they record. Without `full_codemode` there is no `Bun`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use oc_core::codemode::ExecuteTool;
use oc_schema::Metadata;
use oc_tools::host::{PermissionError, PermissionRequest, ToolHost};
use oc_tools::registry::NoHooks;
use oc_tools::tool::ToolConfig;
use oc_tools::{Registry, ToolContext, ToolResult};
use serde_json::{Value, json};

/// Records every permission ask, and blocks the asks for `deny`.
#[derive(Default)]
struct Host {
    deny: Option<String>,
    asked: Mutex<Vec<PermissionRequest>>,
}

#[async_trait]
impl ToolHost for Host {
    async fn ask_permission(&self, request: PermissionRequest) -> Result<(), PermissionError> {
        let denied = self.deny.as_deref() == Some(request.action.as_str());
        let action = request.action.clone();
        self.asked.lock().unwrap().push(request);
        if denied { Err(PermissionError::Blocked { message: format!("Permission denied: {action}") }) } else { Ok(()) }
    }
}

fn context(dir: &Path, host: Arc<Host>, progress: Arc<Mutex<Vec<Metadata>>>) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: "ses_bun".into(),
        message_id: "msg_bun".into(),
        call_id: "call_bun".into(),
        agent: "build".into(),
        directory: dir.to_path_buf(),
        worktree: dir.to_path_buf(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(move |m| progress.lock().unwrap().push(m)),
        config: Arc::new(ToolConfig::default()),
        host,
    }
}

async fn execute(dir: &Path, code: &str, host: Arc<Host>, full: bool) -> ToolResult {
    execute_with(dir, code, host, full, Default::default()).await
}

async fn execute_with(dir: &Path, code: &str, host: Arc<Host>, full: bool, progress: Arc<Mutex<Vec<Metadata>>>) -> ToolResult {
    let mut registry = Registry::new();
    registry.add(Arc::new(Pause)).unwrap();
    let mut snapshot = registry.snapshot(&[]);
    snapshot.full = full;
    let tool = ExecuteTool(snapshot, Arc::new(NoHooks), full, None, None, None);
    oc_tools::registry::execute_tool(&tool, "execute", json!({ "code": code }), context(dir, host, progress), &NoHooks).await.unwrap()
}

async fn run(dir: &Path, code: &str, host: Arc<Host>) -> Value {
    let result = execute(dir, code, host, true).await;
    let output = result.output.unwrap()["output"].as_str().unwrap().to_string();
    serde_json::from_str(&output).unwrap_or_else(|_| panic!("{output}"))
}

/// `tools.pause({})`: waits 150 ms, past the 100 ms progress throttle, so a trailing update goes out.
struct Pause;

#[async_trait]
impl oc_tools::Tool for Pause {
    fn name(&self) -> &str {
        "pause"
    }
    fn options(&self) -> oc_tools::tool::ToolOptions {
        oc_tools::tool::ToolOptions { codemode: true, ..Default::default() }
    }
    fn definition(&self, _ctx: &oc_tools::tool::DefinitionContext) -> oc_tools::ToolDefinition {
        oc_tools::ToolDefinition::new("pause", "Pause", json!({ "type": "object", "properties": {} }))
    }
    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolResult, oc_tools::ToolError> {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        Ok(ToolResult::text("ok"))
    }
}

fn write(path: impl AsRef<Path>, content: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[tokio::test]
async fn bun_and_the_bun_module_exist_only_with_the_flag() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "hello");
    let code = "import { file } from \"bun\"\nreturn [await file(\"notes.txt\").text(), require(\"bun\") === Bun]";
    assert_eq!(run(tmp.path(), code, Default::default()).await, json!(["hello", true]));
    let without = execute(tmp.path(), code, Default::default(), false).await;
    assert!(without.output.unwrap()["output"].as_str().unwrap().contains("Cannot import \"bun\""));
}

#[tokio::test]
async fn bun_file_reads_a_file_a_slice_and_fails_on_a_missing_one() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "hello world");
    write(tmp.path().join("data.json"), "{\"a\":1}");
    let code = r#"const notes = Bun.file("notes.txt")
        const missing = Bun.file("missing.txt")
        let error
        try { await missing.text() } catch (e) { error = [e.code, e.syscall, e.path] }
        return [await notes.text(), await Bun.file("data.json").json(), [...await notes.slice(0, 5).bytes()],
          await notes.slice(-5).text(), [notes.size, notes.type], await missing.exists(), error]"#;
    assert_eq!(
        run(tmp.path(), code, Default::default()).await,
        json!([
            "hello world",
            { "a": 1 },
            [104, 101, 108, 108, 111],
            "world",
            [11, "text/plain;charset=utf-8"],
            false,
            ["ENOENT", "open", "missing.txt"]
        ])
    );
}

/// tool-execute.test.ts (2.6.4, #70511): "BunFile.arrayBuffer copies only the visible bytes and both write APIs accept
/// it", and the texts that now name an ArrayBuffer among what can be written.
#[tokio::test]
async fn bun_file_array_buffer_copies_only_the_visible_bytes_and_both_write_apis_accept_it() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("data.bin"), [1, 0, 255, 2]).unwrap();
    let code = r#"const file = Bun.file("data.bin")
         const full = await file.arrayBuffer()
         const part = await file.slice(1, 3).arrayBuffer()
         const empty = await file.slice(1, 1).arrayBuffer()
         const writer = Bun.file("part.bin").writer()
         const count = writer.write(part)
         await writer.end()
         return [full instanceof ArrayBuffer, [...new Uint8Array(full)], part instanceof ArrayBuffer,
           part.byteLength, new DataView(part).getUint16(0), empty instanceof ArrayBuffer, empty.byteLength,
           count, await Bun.write("copy.bin", part), [...await Bun.file("part.bin").bytes()],
           [...await Bun.file("copy.bin").bytes()]]"#;
    assert_eq!(
        run(tmp.path(), code, Default::default()).await,
        json!([true, [1, 0, 255, 2], true, 2, 255, true, 0, 2, 2, [0, 255], [0, 255]])
    );
    let code = r#"const failure = async (run) => { try { await run() } catch (e) { return e.name + ": " + e.message } }
        return [
          await failure(() => Bun.write("x.txt", { a: 1 })),
          await failure(() => Bun.file("y.txt").writer().write(5)),
        ]"#;
    assert_eq!(
        run(tmp.path(), code, Default::default()).await,
        json!([
            "TypeError: Bun.write expects a string, a Uint8Array, an ArrayBuffer, a BunFile, or a Response as the data to write.",
            "TypeError: A file writer takes a string, a Uint8Array, or an ArrayBuffer."
        ])
    );
}

#[tokio::test]
async fn bun_write_writes_text_bytes_and_copies_and_a_writer_replaces_then_appends() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "hello");
    let code = r#"const failure = async (run) => { try { await run() } catch (e) { return e.code ?? e.message } }
        const log = Bun.file("log.txt").writer()
        log.write("one\n")
        log.flush()
        log.write("two\n")
        log.end()
        return [
          await Bun.write("deep/text.txt", "text"),
          await Bun.write("bytes.bin", new Uint8Array([0xff, 0x00])),
          await Bun.write("copy.txt", Bun.file("notes.txt")),
          await failure(() => Bun.write("missing/x.txt", "x", { createPath: false })),
          await failure(() => Bun.write("mode.txt", "x", { mode: 0o755 })),
          await Bun.file("log.txt").text(),
        ]"#;
    assert_eq!(
        run(tmp.path(), code, Default::default()).await,
        json!([4, 2, 5, "ENOENT", "Bun.write does not support the \"mode\" option in Code Mode. Supported options: createPath.", "one\ntwo\n"])
    );
    let mut names: Vec<String> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["bytes.bin", "copy.txt", "deep", "log.txt", "notes.txt"]);
    assert_eq!(std::fs::read(tmp.path().join("bytes.bin")).unwrap(), [0xff, 0x00]);
}

#[tokio::test]
async fn bun_calls_show_as_read_write_and_glob_calls() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "hello");
    let code = r#"await Bun.file("notes.txt").text()
          await Bun.write("copy.txt", Bun.file("notes.txt"))
          await Bun.write("new.txt", "text")
          new Bun.Glob("*.txt")"#;
    let result = execute(tmp.path(), code, Default::default(), true).await;
    assert_eq!(
        result.output.unwrap()["toolCalls"],
        json!([
            { "tool": "read", "status": "completed", "input": { "path": "notes.txt" } },
            { "tool": "read", "status": "completed", "input": { "path": "notes.txt" } },
            { "tool": "write", "status": "completed", "input": { "path": "copy.txt", "from": "notes.txt" } },
            { "tool": "write", "status": "completed", "input": { "path": "new.txt" } },
            { "tool": "glob", "status": "completed", "input": { "pattern": "*.txt" } }
        ])
    );
}

#[tokio::test]
async fn bun_glob_scans_with_dot_files_folders_and_absolute_paths_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("src/a.ts"), "a");
    write(tmp.path().join("src/nested/b.ts"), "b");
    write(tmp.path().join("src/.hidden/c.ts"), "c");
    let code = r#"const scan = (pattern, options) => new Bun.Glob(pattern).scanSync(options).sort()
        let unsupported
        try { new Bun.Glob("*").scan({ followSymlinks: true }) } catch (e) { unsupported = e.name }
        return [scan("**/*.ts", "src"), scan("**/*.ts", { cwd: "src", dot: true }), scan("*", { cwd: "src", onlyFiles: false }),
          scan("src/*.ts", { absolute: true }), new Bun.Glob("*.ts").match("a.ts"), unsupported]"#;
    let absolute = tmp.path().join("src").join("a.ts").to_string_lossy().replace('\\', "/");
    assert_eq!(
        run(tmp.path(), code, Default::default()).await,
        json!([["a.ts", "nested/b.ts"], [".hidden/c.ts", "a.ts", "nested/b.ts"], ["a.ts", "nested"], [absolute], true, "TypeError"])
    );
}

#[tokio::test]
async fn bun_asks_the_permissions_the_file_tools_ask() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "old\n");
    let far = outside.path().join("far.txt");
    write(&far, "far");
    let host = Arc::new(Host::default());
    let code = format!(
        r#"const notes = Bun.file("notes.txt")
      await notes.text()
      await notes.text()
      await Bun.write("notes.txt", "old\nnew\n")
      await Bun.file({}).text()
      new Bun.Glob("*.txt").scanSync()
      return []"#,
        serde_json::to_string(&far.to_string_lossy()).unwrap()
    );
    run(tmp.path(), &code, host.clone()).await;
    let resource = far.to_string_lossy().replace('\\', "/");
    let directory = Path::new(&resource).parent().unwrap().to_string_lossy().replace('\\', "/");
    let asked = host.asked.lock().unwrap();
    let pairs: Vec<(String, Vec<String>)> = asked.iter().map(|r| (r.action.clone(), r.resources.clone())).collect();
    assert_eq!(
        pairs,
        [
            ("read".to_string(), vec!["notes.txt".to_string()]),
            ("edit".into(), vec!["notes.txt".into()]),
            ("external_directory".into(), vec![format!("{directory}/*")]),
            ("read".into(), vec![resource.clone()]),
            ("read".into(), vec![".".into()]),
        ]
    );
    let files = asked[1].metadata.as_ref().unwrap()["files"].clone();
    assert_eq!((files[0]["file"].clone(), files[0]["status"].clone(), files[0]["additions"].clone()), (json!("notes.txt"), json!("modified"), json!(1)));
}

#[tokio::test]
async fn a_scripts_changes_are_recorded_one_per_change() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("notes.txt"), "old\n");
    write(tmp.path().join("gone.txt"), "bye\n");
    let code = r#"await Bun.write("notes.txt", "old\nnew\n")
          await Bun.write("notes.txt", "newer\n")
          await Bun.write("created.txt", "a\nb\n")
          const log = Bun.file("log.txt").writer()
          log.write("one\n")
          await log.flush()
          log.write("two\nthree\n")
          await log.end()
          await Bun.file("gone.txt").delete()
          return []"#;
    let result = execute(tmp.path(), code, Default::default(), true).await;
    let files = result.metadata.unwrap()["files"].clone();
    let summary: Vec<Value> = files
        .as_array()
        .unwrap()
        .iter()
        .map(|f| json!([f["file"], f["status"], f.get("additions").cloned().unwrap_or(Value::Null), f.get("patch").is_some()]))
        .collect();
    assert_eq!(
        summary,
        [
            json!(["notes.txt", "modified", 1, true]),
            json!(["notes.txt", "modified", 1, true]),
            json!(["created.txt", "added", 2, true]),
            json!(["log.txt", "added", 1, true]),
            json!(["log.txt", "modified", 2, false]),
            json!(["gone.txt", "deleted", null, false]),
        ]
    );
    assert!(!tmp.path().join("gone.txt").exists());
    assert_eq!(std::fs::read_to_string(tmp.path().join("log.txt")).unwrap(), "one\ntwo\nthree\n");
}

#[tokio::test]
async fn progress_carries_the_changes_made_so_far() {
    let tmp = tempfile::tempdir().unwrap();
    let progress = Arc::new(Mutex::new(Vec::new()));
    // As upstream's test, a pause after the first write and after the loop lets the throttled updates go out.
    let code = "await Bun.write(\"a.txt\", \"x\\n\")\nawait tools.pause({})\nfor (let i = 0; i < 55; i++) await Bun.write(`f${i}.txt`, \"x\\n\")\nawait tools.pause({})\nthrow new Error(\"boom\")";
    let result = execute_with(tmp.path(), code, Default::default(), true, progress.clone()).await;
    let counts: Vec<usize> =
        progress.lock().unwrap().iter().map(|m| m.get("files").and_then(Value::as_array).map_or(0, Vec::len)).collect();
    assert!(counts.contains(&1), "{counts:?}");
    assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{counts:?}");
    assert_eq!(counts.last().copied(), Some(oc_core::codemode_diffs::MAX_FILES));
    let first = progress.lock().unwrap().iter().find_map(|m| m.get("files").cloned()).expect("progress with files");
    assert_eq!((first[0]["file"].clone(), first[0]["status"].clone()), (json!("a.txt"), json!("added")));
    let metadata = result.metadata.unwrap();
    assert_eq!(metadata["error"], json!(true));
    assert_eq!(metadata["files"].as_array().unwrap().len(), oc_core::codemode_diffs::MAX_FILES);
}

#[tokio::test]
async fn a_denied_permission_reaches_the_program_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path().join("keep.txt"), "keep");
    let denied = |action: &str| Arc::new(Host { deny: Some(action.into()), ..Default::default() });
    let failure = "const failure = async (run) => { try { await run() } catch (e) { return e.message } }";
    assert_eq!(
        run(tmp.path(), &format!("{failure}\nreturn [await failure(() => Bun.file(\"keep.txt\"))]"), denied("read")).await,
        json!(["Permission denied: read"])
    );
    assert_eq!(run(tmp.path(), "return new Bun.Glob(\"*\").scanSync()", denied("glob")).await, json!(["keep.txt"]));
    assert_eq!(
        run(tmp.path(), &format!("{failure}\nreturn [await failure(() => new Bun.Glob(\"*\").scanSync())]"), denied("read")).await,
        json!(["Permission denied: read"])
    );
    assert_eq!(
        run(
            tmp.path(),
            &format!("{failure}\nreturn [await failure(() => Bun.write(\"new.txt\", \"x\")), await failure(() => Bun.file(\"keep.txt\").delete())]"),
            denied("edit")
        )
        .await,
        json!(["Permission denied: edit", "Permission denied: edit"])
    );
    let names: Vec<String> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["keep.txt"]);
}
