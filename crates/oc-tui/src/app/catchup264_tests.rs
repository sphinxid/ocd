//! The 2.6.4 catch-up of the terminal UI: `--continue` resolving before anything mounts (#71300), per-server storage
//! (#70886), the shared prompt stash (#70890), global pins (#71012), cache telemetry (#71264), the Jobs tab (#71648),
//! execute summaries that keep URL hosts (#71333), the timeline reading older history (#71385), the background hint
//! (#69714, #71399), nested reference completion (#71305), clipped skill descriptions (#71404), new default keybinds,
//! the system theme's paste chip (#70223) and OSC 7501 for visited tabs.

use super::tests::{app, app_new_designs, app_with, app_with_opts, render, session};
use super::*;
use crate::keymap::Stroke;
use serde_json::{Value, json};
use crate::util::locale;
use std::sync::Arc;

fn messages(list: Value) -> Vec<Message> {
    serde_json::from_value(list).unwrap()
}

/// The app's default model, as a message names it.
fn model_of(a: &App) -> Value {
    let m = a.default_model.clone().unwrap();
    json!({ "id": m.id, "providerID": m.provider_id })
}

fn joined(lines: &[String]) -> String {
    lines.join("\n")
}

/// A tiny HTTP server answering with `route(method, path, query)`.
async fn serve(route: impl Fn(&str, &str, &str) -> (u16, Value) + Send + Sync + 'static) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let route = Arc::new(route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let route = route.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0u8; 8192];
                let head = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        while buf.len() < end + 4 + len {
                            let n = sock.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break head;
                    }
                };
                let line = head.lines().next().unwrap_or("").to_string();
                let mut it = line.split(' ');
                let method = it.next().unwrap_or("").to_string();
                let target = it.next().unwrap_or("").to_string();
                let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target, String::new()));
                let (status, out) = route(&method, &path, &query);
                let text = if out.is_null() { String::new() } else { out.to_string() };
                let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    url
}

async fn drive_until(a: &mut App, rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>, ms: u64, done: impl Fn(&App) -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
    while !done(a) {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(AppMsg::Apply(f))) => f(a),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
}

fn wire(a: &mut App, url: &str) -> tokio::sync::mpsc::UnboundedReceiver<AppMsg> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    a.tx = tx;
    a.client = crate::api::Client::new(url, None, "/work/proj");
    rx
}

fn tmp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oc-tui-264-{name}-{}", crate::util::id_body(false)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- #71300: --continue resolves before anything mounts ------------------------------------------------------------

/// `app-startup.test.tsx`: `--continue` without a session resolves first, and an explicit new session ID (or a
/// `--session`) takes precedence over it.
#[test]
fn continue_resolves_unless_a_session_is_named() {
    let opts = |f: &dyn Fn(&mut TuiOptions)| {
        let mut o = TuiOptions::default();
        f(&mut o);
        o
    };
    assert!(opts(&|o| o.continue_last = true).should_continue());
    assert!(opts(&|o| o.continue_last = true).resolves_session());
    assert!(!opts(&|o| {
        o.continue_last = true;
        o.new_session_id = Some("ses_new".into());
    })
    .should_continue());
    assert!(!opts(&|o| {
        o.continue_last = true;
        o.session = Some("ses_a".into());
    })
    .should_continue());
    // `--session --fork` resolves too; a plain `--session` opens the session as it is.
    assert!(opts(&|o| {
        o.session = Some("ses_a".into());
        o.fork = true;
    })
    .resolves_session());
    assert!(!opts(&|o| o.session = Some("ses_a".into())).resolves_session());
    assert!(!TuiOptions::default().resolves_session());
}

/// While `--continue` resolves, neither Home nor its prompt mounts; then the loading text shows, and with no session
/// to continue Home opens with the startup prompt in the editor, not sent.
#[test]
fn continue_mounts_nothing_until_it_resolves_then_falls_back_home() {
    let mut a = app_with_opts(json!({ "tabs": { "mode": "off" }, "animations": false, "experimental": { "new-designs": false } }), |o| {
        o.continue_last = true;
        o.prompt = Some("hello there".into());
    });
    assert!(a.resolving);
    assert!(!a.prompt_active());
    let frame = joined(&render(&mut a, 100, 30));
    assert!(!frame.contains("Ask anything") && !frame.contains("hello there"), "{frame}");
    a.start = std::time::Instant::now() - std::time::Duration::from_millis(600);
    let frame = joined(&render(&mut a, 100, 30));
    assert!(frame.contains("Loading session…"), "{frame}");

    a.finish_startup(None);
    assert!(!a.resolving);
    assert!(matches!(a.route, Route::Home));
    assert_eq!(a.editor.text, "hello there");
    // Not sent: the prompt is still there after a frame.
    render(&mut a, 100, 30);
    assert_eq!(a.editor.text, "hello there");
}

/// A `--continue` that fails shows the error and falls back to Home.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_continue_toasts_and_opens_home() {
    let url = serve(|_, _, _| (500, json!({ "_tag": "UnknownError", "message": "boom" }))).await;
    let mut a = app_with_opts(json!({ "tabs": { "mode": "off" }, "animations": false }), |o| o.continue_last = true);
    let mut rx = wire(&mut a, &url);
    a.post_mount();
    drive_until(&mut a, &mut rx, 3000, |a| !a.resolving).await;
    assert!(!a.resolving);
    assert!(matches!(a.route, Route::Home));
    let toasts: Vec<&Toast> = a.toast.iter().chain(a.toast_queue.iter()).collect();
    assert!(toasts.iter().any(|t| t.variant == "error"), "{toasts:?}");
}

// ---- #70886: per-server storage ------------------------------------------------------------------------------------

/// Tabs and the terminal selection are kept per server when `--server` names a remote one.
#[test]
fn tabs_and_terminal_selection_are_kept_per_server() {
    let a = app();
    assert_eq!(a.per_server_key("tabs"), "tabs");
    assert_eq!(a.tabs_key(), "tabs");
    let b = app_with_opts(json!({ "tabs": { "mode": "off" } }), |o| o.storage_key = Some("abc123".into()));
    assert_eq!(b.per_server_key("tabs"), "tabs-abc123");
    assert_eq!(b.tabs_key(), "tabs-abc123");
    assert_eq!(b.per_server_key("session-terminal-selection"), "session-terminal-selection-abc123");
}

// ---- #70890: the prompt stash is shared between terminals ----------------------------------------------------------

fn prompt(text: &str) -> crate::state::PromptInfo {
    crate::state::PromptInfo { text: text.into(), ..crate::state::PromptInfo::empty() }
}

/// `prompt-stash.test.ts`: two stashes on one file see each other's pushes, pops and removals.
#[test]
fn two_terminals_share_one_stash() {
    let path = tmp_dir("stash").join("prompt-stash.jsonl");
    let mut one = crate::state::Stash::load(path.clone());
    let mut two = crate::state::Stash::load(path.clone());
    one.push(prompt("first")).unwrap();
    two.push(prompt("second")).unwrap();
    assert_eq!(two.entries.iter().map(|e| e.prompt.text.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    // The first terminal sees the second's push on its next read.
    assert!(one.reload_if_changed());
    assert_eq!(one.entries.len(), 2);
    // A pop takes the newest entry whichever terminal pushed it.
    assert_eq!(one.pop().unwrap().map(|p| p.text), Some("second".into()));
    let first = two.entries[0].clone();
    two.reload_if_changed();
    assert_eq!(two.entries.len(), 1);
    assert!(two.remove(&first).unwrap().is_some());
    assert!(two.entries.is_empty());
    assert_eq!(one.pop().unwrap(), None);
    // The file keeps only the last 50.
    for i in 0..55 {
        one.push(prompt(&format!("p{i}"))).unwrap();
    }
    assert_eq!(crate::state::Stash::load(path).entries.len(), 50);
}

/// The stash list's options carry the entry itself, so a removal from another terminal can't make a pick act on the
/// wrong row.
#[test]
fn stash_options_name_their_entries() {
    let mut a = app();
    a.stash = crate::state::Stash::load(tmp_dir("stash-dialog").join("prompt-stash.jsonl"));
    a.stash.push(prompt("one")).unwrap();
    a.stash.push(prompt("two")).unwrap();
    a.run_command("prompt.stash.list", None);
    let d = a.dialogs.last_mut().unwrap();
    let sel = d.sel().unwrap();
    let entry: crate::state::StashEntry = serde_json::from_str(&sel.options[0].value).unwrap();
    assert_eq!(entry.prompt.text, "two");
}

// ---- #71012: global pins -------------------------------------------------------------------------------------------

fn root(id: &str, dir: &str, archived: bool) -> SessionInfo {
    let mut s = SessionInfo { id: id.into(), title: Some(format!("Title {id}")), location: LocationRef { directory: dir.into(), workspace_id: None }, ..Default::default() };
    if archived {
        s.time.archived = Some(5);
    }
    s
}

/// `session-list-pins.test.tsx`: a pin elsewhere still lists and takes a slot; an archived one doesn't.
#[test]
fn pins_are_global_but_archived_ones_drop_out() {
    let mut a = app();
    a.store.remember(root("ses_here", "/work/proj", false));
    a.store.remember(root("ses_elsewhere", "/other/repo", false));
    a.store.remember(root("ses_archived", "/work/proj", true));
    a.pins.pinned = vec!["ses_archived".into(), "ses_elsewhere".into()];
    assert_eq!(a.session_slots(), ["ses_elsewhere"]);
    a.run_command("session.list", None);
    let d = a.dialogs.last_mut().unwrap();
    let values: Vec<String> = d.sel().unwrap().options.iter().map(|o| o.value.clone()).collect();
    assert!(values.contains(&"ses_elsewhere".to_string()), "{values:?}");
    assert!(!values.contains(&"ses_archived".to_string()), "{values:?}");
}

/// With tabs off, a pinned session no page loaded is read by its ID once connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pin_no_page_loaded_is_read_by_id() {
    let url = serve(|method, path, _| match (method, path) {
        ("GET", "/api/session/ses_pinned") => (200, json!({ "data": { "id": "ses_pinned", "title": "Pinned far away", "location": { "directory": "/far" }, "time": { "created": 1, "updated": 1 } } })),
        _ => (404, json!({ "_tag": "NotFound", "message": "no" })),
    })
    .await;
    let mut a = app();
    let mut rx = wire(&mut a, &url);
    a.pins.pinned = vec!["ses_pinned".into()];
    a.sync_pins();
    drive_until(&mut a, &mut rx, 3000, |a| a.store.sessions.contains_key("ses_pinned")).await;
    assert_eq!(a.session_slots(), ["ses_pinned"]);
    // Asked once.
    a.sync_pins();
    assert!(a.pins_requested.contains("ses_pinned"));
}

// ---- OSC 7501 ------------------------------------------------------------------------------------------------------

/// The program status reports the viewed session and the tabs visited before, not every open tab.
#[test]
fn program_status_reports_visited_tabs() {
    let mut a = app_with(json!({ "tabs": { "mode": "on" }, "animations": false }));
    for id in ["ses_a", "ses_b", "ses_c"] {
        a.store.remember(root(id, "/work/proj", false));
    }
    a.tabs = vec!["ses_a".into(), "ses_b".into(), "ses_c".into()];
    a.route = Route::Session("ses_a".into());
    assert_eq!(a.program_sessions(), ["ses_a"]);
    a.route = Route::Session("ses_b".into());
    assert_eq!(a.program_sessions(), ["ses_a", "ses_b"]);
    // A closed tab is forgotten.
    a.tabs.retain(|t| t != "ses_a");
    assert_eq!(a.program_sessions(), ["ses_b"]);
}

// ---- #71264: cache telemetry ---------------------------------------------------------------------------------------

fn tokens(input: f64, read: f64, write: f64) -> TokenUsage {
    serde_json::from_value(json!({ "input": input, "output": 0, "reasoning": 0, "cache": { "read": read, "write": write } })).unwrap()
}

/// `session-turn.test.ts` "cacheHitPercent computes prompt cache hit ratio with 0.1% precision above 99%".
#[test]
fn cache_hit_percent_keeps_a_decimal_above_99() {
    use super::view::cache_hit_percent;
    assert_eq!(cache_hit_percent(&tokens(0.0, 0.0, 0.0)), None);
    assert_eq!(cache_hit_percent(&tokens(1000.0, 0.0, 0.0)), Some(0.0));
    assert_eq!(cache_hit_percent(&tokens(100.0, 900.0, 0.0)), Some(90.0));
    assert_eq!(cache_hit_percent(&tokens(100.0, 99_900.0, 0.0)), Some(99.9));
    assert_eq!(cache_hit_percent(&tokens(0.0, 10_000.0, 0.0)), Some(100.0));
    assert_eq!(super::view::percent_label(99.9), "99.9%");
    assert_eq!(super::view::percent_label(100.0), "100%");
}

fn cached_session(a: &mut App, input: f64, read: f64) -> String {
    let sid = session(a);
    let m = model_of(a);
    a.store.messages.insert(
        sid.clone(),
        messages(json!([
            {"id":"msg_1","type":"user","text":"go","time":{"created":1}},
            {"id":"msg_2","type":"assistant","agent":"build","model":m,
             "time":{"created":2,"completed":3},"finish":"stop",
             "tokens":{"input":input,"output":100,"reasoning":0,"cache":{"read":read,"write":0}},"content":[{"type":"text","text":"ok"}]}
        ])),
    );
    a.store.sessions.get_mut(&sid).unwrap().cost = 1.0;
    a.store.remember(SessionInfo { id: "ses_child".into(), parent_id: Some(sid.clone()), cost: 0.45, ..Default::default() });
    a.store.family.insert(sid.clone(), vec![sid.clone(), "ses_child".into()]);
    sid
}

/// `prompt-footer.test.tsx` "prompt footer shows warm cache hit % and subagent cost breakdown".
#[test]
fn the_footer_shows_the_cache_hit_and_subagent_spend() {
    let mut a = app();
    cached_session(&mut a, 500.0, 99_500.0);
    let frame = joined(&render(&mut a, 140, 30));
    assert!(frame.contains("$1.45"), "{frame}");
    assert!(frame.contains("99.5% cache"), "{frame}");
    assert!(frame.contains("$0.45 sub") && !frame.contains("+$0.45 sub"), "{frame}");
    // Narrower, the extras go first, the last one first.
    let frame = joined(&render(&mut a, 70, 30));
    assert!(frame.contains("$1.45 · 99.5% cache") && !frame.contains("$0.45 sub"), "{frame}");
    let frame = joined(&render(&mut a, 56, 30));
    assert!(frame.contains("$1.45") && !frame.contains("99.5% cache"), "{frame}");
}

/// `sidebar-context.test.tsx` "sidebar shows cold start, warm cache hit %, and subagent spend breakdown".
#[test]
fn the_sidebar_shows_cold_starts_cache_hits_and_subagents() {
    let mut a = app();
    let sid = cached_session(&mut a, 100.0, 99_900.0);
    let m = model_of(&a);
    let frame = joined(&render(&mut a, 160, 40));
    assert!(frame.contains("99.9% cached"), "{frame}");
    assert!(frame.contains("$1.45 spent"), "{frame}");
    assert!(frame.contains("$0.45 subagents"), "{frame}");
    // A model that caches read nothing on its latest step: a cold start.
    let msgs = a.store.messages.get_mut(&sid).unwrap();
    msgs.truncate(1);
    msgs.push(messages(json!([{"id":"msg_3","type":"assistant","agent":"build","model":m,
        "time":{"created":4,"completed":5},"finish":"stop","tokens":{"input":1000,"output":10,"reasoning":0,"cache":{"read":0,"write":800}},"content":[]}]))
    .remove(0));
    let frame = joined(&render(&mut a, 160, 40));
    assert!(frame.contains("cold start · 0% cached"), "{frame}");
    // A model that never cached shows neither.
    let msgs = a.store.messages.get_mut(&sid).unwrap();
    msgs.truncate(1);
    msgs.push(messages(json!([{"id":"msg_4","type":"assistant","agent":"build","model":m,
        "time":{"created":4,"completed":5},"finish":"stop","tokens":{"input":1000,"output":10,"reasoning":0,"cache":{"read":0,"write":0}},"content":[]}]))
    .remove(0));
    let frame = joined(&render(&mut a, 160, 40));
    assert!(!frame.contains("cold start") && !frame.contains("cached"), "{frame}");
}

// ---- #71648: the Jobs tab ------------------------------------------------------------------------------------------

fn job(kind: &str, id: &str, session: &str) -> JobInfo {
    JobInfo { id: id.into(), kind: kind.into(), session_id: session.into(), status: "running".into(), ..Default::default() }
}

/// `util/session.test.ts` "listedJobs keeps the session's own scripts, images and videos".
#[test]
fn listed_jobs_keep_the_sessions_own_scripts_and_media() {
    use super::composer::listed_jobs;
    let jobs = [job("codemode", "cm_own", "session"), job("codemode", "cm_child", "child"), job("image", "image_own", "session"), job("video", "video_own", "session"), job("video", "video_child", "child"), job("shell", "sh_own", "session")];
    let refs: Vec<&JobInfo> = jobs.iter().collect();
    assert_eq!(listed_jobs(&refs, "session").iter().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["cm_own", "image_own", "video_own"]);
}

/// "jobLabel names a job's kind, its output file and the model it has".
#[test]
fn job_labels_name_kind_file_and_model() {
    use super::composer::job_label;
    let image = JobInfo { path: Some("/work/out/hero".into()), model: Some("opencode/painter".into()), ..job("image", "image_1", "session") };
    assert_eq!(job_label(&[], &image), ("Image", "hero".to_string(), Some("opencode/painter".to_string())));
    let video = JobInfo { path: Some("C:\\work\\out\\clip.mp4".into()), ..job("video", "video_1", "session") };
    assert_eq!(job_label(&[], &video), ("Video", "clip.mp4".to_string(), None));
    let script = JobInfo { title: Some("Build".into()), ..job("codemode", "cm_1", "session") };
    assert_eq!(job_label(&[], &script), ("Script", "Build".to_string(), None));
}

/// "jobProgress shows the share done, else the step the job names".
#[test]
fn job_progress_shows_the_share_or_the_step() {
    use super::composer::job_progress;
    use crate::api::types::JobProgress;
    let p = |v: Value| serde_json::from_value::<JobProgress>(v).unwrap();
    assert_eq!(job_progress(None), None);
    assert_eq!(job_progress(Some(&p(json!({})))), None);
    assert_eq!(job_progress(Some(&p(json!({ "progress": 0.42, "message": "Rendering" })))).as_deref(), Some("42%"));
    assert_eq!(job_progress(Some(&p(json!({ "progress": 3, "total": 12 })))).as_deref(), Some("25%"));
    assert_eq!(job_progress(Some(&p(json!({ "progress": 7, "total": 5 })))).as_deref(), Some("100%"));
    assert_eq!(job_progress(Some(&p(json!({ "message": "Rendering", "phase": "render" })))).as_deref(), Some("Rendering"));
    assert_eq!(job_progress(Some(&p(json!({ "phase": "finalizing" })))).as_deref(), Some("finalizing"));
}

/// `composer-tabs.test.tsx` "the session's own image and video jobs count and open the jobs tab".
#[test]
fn media_jobs_count_and_open_the_jobs_tab() {
    use super::composer::{BusyCounts, busy_tab};
    let mut a = app();
    let sid = session(&mut a);
    a.store.jobs = vec![job("image", "image_1", &sid), job("video", "video_1", &sid), job("video", "video_2", &sid), job("video", "video_child", "ses_child")];
    let counts = a.busy_counts(&sid);
    assert_eq!(counts, BusyCounts { images: 1, videos: 2, ..Default::default() });
    assert_eq!(busy_tab(counts), "jobs");
    let frame = joined(&render(&mut a, 120, 30));
    assert!(frame.contains("1 image · 2 videos"), "{frame}");
}

fn two_hours_ago() -> i64 {
    locale::now_ms() - 2 * 60 * 60 * 1000
}

/// `composer-jobs.test.tsx` "the jobs tab lists running image and video jobs with their file, model, progress and run
/// time", and a list of scripts alone keeps the Scripts name without the kind column.
#[test]
fn the_jobs_tab_lists_scripts_and_media_jobs() {
    let mut a = app();
    let sid = session(&mut a);
    let started = two_hours_ago();
    let mut script = JobInfo { title: Some("Reindex".into()), ..job("codemode", "cm_1", &sid) };
    script.time.started = started;
    let mut video = JobInfo { path: Some("/work/out/clip.mp4".into()), progress: serde_json::from_value(json!({ "progress": 0.42 })).unwrap(), ..job("video", "video_1", &sid) };
    video.time.started = started;
    let mut image = JobInfo { path: Some("/work/out/hero".into()), model: Some("opencode/painter".into()), ..job("image", "image_1", &sid) };
    image.time.started = started;
    a.store.jobs = vec![script.clone(), video, image];
    a.run_command("session.child.first", Some("jobs".into()));
    assert_eq!(a.composer.as_ref().map(|c| c.tab.as_str()), Some("jobs"));
    let frame = joined(&render(&mut a, 100, 40));
    assert!(frame.contains("Jobs") && !frame.contains("Scripts"), "{frame}");
    let row = |re: &str| regex::Regex::new(re).unwrap().is_match(&frame);
    assert!(row(r"Script Reindex +2h 0m"), "{frame}");
    assert!(row(r"Video  clip\.mp4 +42% 2h 0m"), "{frame}");
    assert!(row(r"Image  hero opencode/painter +2h 0m"), "{frame}");
    assert!(frame.contains("cancel ctrl+d"), "{frame}");

    // Scripts alone: the Scripts tab, no kind column.
    a.store.jobs = vec![script];
    let frame = joined(&render(&mut a, 100, 40));
    assert!(frame.contains("Scripts") && !frame.contains("Jobs"), "{frame}");
    assert!(regex::Regex::new(r" Reindex +2h 0m").unwrap().is_match(&frame), "{frame}");
    assert!(!frame.contains("Script Reindex"), "{frame}");

    // The tab closes with its last job.
    a.store.jobs.clear();
    let frame = joined(&render(&mut a, 100, 40));
    assert!(!frame.contains("Scripts"), "{frame}");
    assert_ne!(a.composer.as_ref().map(|c| c.tab.as_str()), Some("jobs").filter(|_| a.composer_tabs().iter().any(|(id, _)| *id == "jobs")));
}

// ---- #71333: collapsed execute calls keep URL hosts ----------------------------------------------------------------

/// `tool-display.test.ts` "fitExecuteCallSummary".
#[test]
fn execute_summaries_keep_url_hosts() {
    use crate::ui::transcript::fit_execute_call_summary as fit;
    let host = "https://raw.githubusercontent.com";
    let raw = format!("{host}/opencode-ai/opencode/v1.0.0/code/lib/cli/src/generate.ts");
    let get = json!({ "method": "GET", "url": raw });
    assert_eq!(fit("fetch", &get, 120), format!("fetch [method=GET, url={raw}]"));
    assert_eq!(fit("fetch", &get, 71), format!("fetch [method=GET, url={host}/…/generate.ts]"));
    assert_eq!(fit("fetch", &get, 59), format!("fetch [method=GET, url={host}/…]"));
    assert_eq!(fit("fetch", &json!({ "url": "ftp://files.example.com/a/b/c.tgz" }), 30), "fetch [url=ftp://files.example.com/a/b/c.tgz]");
    assert_eq!(
        fit("fetch", &json!({ "url": "https://very-long-username:very-long-password@example.com/v1/items/report.json" }), 48),
        "fetch [url=https://…@example.com/…/report.json]"
    );
    assert_eq!(fit("fetch", &json!({ "method": "POST", "body": "x".repeat(80), "url": raw }), 71), format!("fetch [method=POST, body=xxx…, url={host}/…]"));
    // Terminal cells for wide characters.
    let wide = fit("fetch", &json!({ "url": "https://例え.jp/ディレクトリ/サブ/ファイル.txt" }), 34);
    assert_eq!(wide, "fetch [url=https://例え.jp/ディ…]");
    assert!(locale::width(&wide) <= 34);
}

/// `inline-tool-wrap-snapshot.test.tsx` "renders collapsed execute URL summaries with hostname priority across widths".
#[test]
fn a_collapsed_execute_row_keeps_the_host_across_widths() {
    let mut a = app();
    let sid = session(&mut a);
    let m = model_of(&a);
    let url = "https://raw.githubusercontent.com/opencode-ai/opencode/v1.0.0/code/lib/cli/src/generate.ts";
    let calls = json!([{ "tool": "fetch", "status": "completed", "input": { "method": "GET", "url": url } }]);
    a.store.messages.insert(
        sid.clone(),
        messages(json!([
            {"id":"msg_1","type":"user","text":"go","time":{"created":1}},
            {"id":"msg_2","type":"assistant","agent":"build","model":m,"time":{"created":2,"completed":3},"finish":"stop",
             "content":[{"type":"tool","id":"x","name":"execute","state":{"status":"completed","input":{"code":"1"},"content":[{"type":"text","text":"done"}],"metadata":{"toolCalls":calls}},"time":{"created":2,"completed":3}}]}
        ])),
    );
    a.config.set("session.verbosity", Some(json!("high")));
    let text = |a: &App, w: usize| a.render_transcript_lines(&sid, w).0.iter().map(|l| l.text()).collect::<Vec<_>>().join("\n");
    let narrow = text(&a, 76);
    assert!(narrow.contains("   › fetch [method=GET, url=https://raw.githubusercontent.com/…/generate.ts]"), "{narrow}");
    let wide = text(&a, 120);
    assert!(wide.contains(&format!("   › fetch [method=GET, url={url}]")), "{wide}");
}

// ---- #71385: the timeline reads older history ----------------------------------------------------------------------

/// `session-timeline.test.tsx`: the timeline reads the older pages while open, says so, and keeps the selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_timeline_reads_older_prompts() {
    let url = serve(|method, path, query| match (method, path) {
        ("GET", "/api/session/ses_test/message") if query.contains("cursor=page2") => (
            200,
            json!({ "data": [{"id":"msg_old1","type":"user","text":"oldest prompt","time":{"created":10}}], "cursor": { "next": null } }),
        ),
        ("GET", "/api/session/ses_test/message") if query.contains("cursor=page1") => (
            200,
            json!({ "data": [{"id":"msg_old2","type":"user","text":"older prompt","time":{"created":20}}], "cursor": { "next": "page2" } }),
        ),
        _ => (404, json!({ "_tag": "NotFound", "message": "no" })),
    })
    .await;
    let mut a = app_new_designs();
    let mut rx = wire(&mut a, &url);
    let sid = session(&mut a);
    a.store.message_cursor.insert(sid.clone(), Some("page1".into()));
    a.run_command("session.timeline", None);
    let frame = joined(&render(&mut a, 100, 40));
    assert!(frame.contains("Loading session history…"), "{frame}");
    drive_until(&mut a, &mut rx, 3000, |a| !a.store.has_older("ses_test") && a.dialogs.last().is_some_and(|d| d.data["loading"] == json!(false))).await;
    let titles: Vec<String> = a.dialogs.last_mut().unwrap().sel().unwrap().options.iter().map(|o| o.title.clone()).collect();
    assert_eq!(titles, ["Fix the bug in parser.ts", "older prompt", "oldest prompt"]);
    let frame = joined(&render(&mut a, 100, 40));
    assert!(!frame.contains("Loading session history…"), "{frame}");
}

/// While history loads, a search that matches nothing yet says so.
#[test]
fn the_timeline_search_waits_for_history() {
    let mut a = app_new_designs();
    let sid = session(&mut a);
    a.store.message_cursor.insert(sid.clone(), Some("page1".into()));
    a.run_command("session.timeline", None);
    for c in "zzz".chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
    let frame = joined(&render(&mut a, 100, 40));
    assert!(frame.contains("No matches yet…"), "{frame}");
}

// ---- #69714, #71399: the background hint ---------------------------------------------------------------------------

fn running_tool(name: &str, metadata: Value, ran: i64) -> Value {
    json!({"type":"tool","id":"t_run","name":name,"state":{"status":"running","input":{"code":"1","command":"sleep 9"},"metadata":metadata},"time":{"created":ran,"ran":ran}})
}

fn hint_frame(a: &mut App, tool: Value) -> String {
    let sid = session(a);
    let m = model_of(a);
    let now = locale::now_ms();
    a.store.messages.insert(
        sid.clone(),
        messages(json!([
            {"id":"msg_1","type":"user","text":"go","time":{"created":1}},
            {"id":"msg_9","type":"assistant","agent":"build","model":m,"time":{"created":now - 5000},"content":[tool]}
        ])),
    );
    joined(&render(a, 100, 40))
}

/// A script running as a job can move to the background; one that isn't can't.
#[test]
fn the_background_hint_shows_for_scripts_running_as_jobs() {
    let ran = locale::now_ms() - 5000;
    let mut a = app();
    let frame = hint_frame(&mut a, running_tool("execute", json!({ "background": true }), ran));
    assert!(frame.contains("to move running work to the background"), "{frame}");
    let mut a = app();
    let frame = hint_frame(&mut a, running_tool("execute", json!({}), ran));
    assert!(!frame.contains("to move running work to the background"), "{frame}");
    let mut a = app();
    let frame = hint_frame(&mut a, running_tool("bash", json!({}), ran));
    assert!(frame.contains("to move running work to the background"), "{frame}");
}

/// A plain click on the hint moves the work to the background.
#[test]
fn the_background_hint_is_clickable() {
    let ran = locale::now_ms() - 5000;
    let mut a = app();
    hint_frame(&mut a, running_tool("bash", json!({}), ran));
    let msg = a.store.messages("ses_test").last().unwrap().clone();
    let line = super::tcache::background_hint(&a, &msg, locale::now_ms()).unwrap();
    assert!(line.segs.iter().skip(1).all(|s| s.link.as_deref() == Some(&crate::ui::text::Click::Custom("session.background".into()))));
    // Not before 3 seconds.
    assert!(super::tcache::background_hint(&a, &msg, ran + 1000).is_none());
}

// ---- #71305: nested reference completion ---------------------------------------------------------------------------

fn with_reference(a: &mut App) {
    a.store.location_mut("/work/proj").references =
        Some(vec![serde_json::from_value(json!({ "name": "home", "path": "/refs/home", "source": { "type": "local", "path": "/refs/home" } })).unwrap()]);
}

fn type_text(a: &mut App, text: &str) {
    for c in text.chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
}

/// `prompt-reference-autocomplete.test.tsx`: `@alias` offers the alias alone, tab expands it to `@alias/`, and the
/// files inside the reference are listed with their alias path and a URL for the server's path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_reference_files_complete() {
    let url = serve(|method, path, query| match (method, path) {
        ("GET", "/api/fs/list") if query.contains("path=%2Frefs%2Fhome%2Fguides") || query.contains("path=/refs/home/guides") => (
            200,
            json!({ "location": { "directory": "/work/proj" }, "data": [{ "path": "../../refs/home/guides/intro.md", "type": "file" }] }),
        ),
        ("GET", "/api/fs/list") => (
            200,
            json!({ "location": { "directory": "/work/proj" }, "data": [
                { "path": "../../refs/home/guides/", "type": "directory" },
                { "path": "../../refs/home/read me.md", "type": "file" }
            ] }),
        ),
        _ => (200, json!({ "location": { "directory": "/work/proj" }, "data": [] })),
    })
    .await;
    let mut a = app();
    let mut rx = wire(&mut a, &url);
    with_reference(&mut a);
    let _ = session(&mut a);
    type_text(&mut a, "@home");
    let items: Vec<String> = a.autocomplete.as_ref().unwrap().items.iter().map(|i| i.display.clone()).collect();
    assert_eq!(items, ["@home"]);
    // Tab expands the alias.
    a.on_key(Stroke::key("tab"));
    assert_eq!(a.editor.text, "@home/");
    drive_until(&mut a, &mut rx, 3000, |a| a.autocomplete.as_ref().is_some_and(|ac| !ac.loading)).await;
    let ac = a.autocomplete.as_ref().unwrap();
    let rows: Vec<(String, bool)> = ac.items.iter().map(|i| (i.value.clone(), i.directory)).collect();
    assert_eq!(rows, [("home/guides/".to_string(), true), ("home/read me.md".to_string(), false)]);
    assert_eq!(ac.items[1].data["uri"], "file:///refs/home/read%20me.md");
    // Into the subdirectory, with a line range.
    type_text(&mut a, "guides/in");
    drive_until(&mut a, &mut rx, 3000, |a| a.autocomplete.as_ref().is_some_and(|ac| !ac.loading && !ac.items.is_empty())).await;
    type_text(&mut a, "#3-4");
    drive_until(&mut a, &mut rx, 3000, |a| a.autocomplete.as_ref().is_some_and(|ac| !ac.loading && !ac.items.is_empty())).await;
    let ac = a.autocomplete.as_ref().unwrap();
    assert_eq!(ac.items[0].value, "home/guides/intro.md#3-4");
    assert_eq!(ac.items[0].data["uri"], "file:///refs/home/guides/intro.md?start=3&end=4");
}

// ---- #71404: clipped skill descriptions ----------------------------------------------------------------------------

fn skills(a: &mut App, list: Value) {
    a.store.location_mut("/work/proj").skills = Some(serde_json::from_value(list).unwrap());
}

const LONG: &str = "Review pull requests\n  for subtle regressions, missing edge cases, and style issues across every affected package in this repository.";

/// `dialog-skill.test.tsx` "shows full wrapped detail for a clipped skill description".
#[test]
fn a_clipped_skill_description_shows_in_full() {
    let mut a = app_new_designs();
    skills(&mut a, json!([{ "id": "review", "name": "review", "description": LONG }, { "id": "brief", "name": "brief", "description": "Quick summary." }]));
    a.run_command("prompt.skills", None);
    let frame = joined(&render(&mut a, 100, 40));
    assert!(frame.contains("affected package"), "{frame}");
    assert!(frame.contains("in this repository."), "{frame}");
}

/// "omits detail when skill descriptions fit on their rows".
#[test]
fn a_skill_description_that_fits_shows_once() {
    let mut a = app_new_designs();
    skills(&mut a, json!([{ "id": "brief", "name": "brief", "description": "Quick summary." }]));
    a.run_command("prompt.skills", None);
    let frame = joined(&render(&mut a, 100, 40));
    assert_eq!(frame.matches("Quick summary.").count(), 1, "{frame}");
}

/// "clamps detail inside a small terminal".
#[test]
fn skill_detail_is_clamped_in_a_small_terminal() {
    let mut a = app_new_designs();
    skills(&mut a, json!([{ "id": "review", "name": "review", "description": LONG }]));
    a.run_command("prompt.skills", None);
    let lines = render(&mut a, 20, 14);
    let frame = joined(&lines);
    assert!(frame.contains("Skills") && frame.contains("review") && frame.contains("…"), "{frame}");
    assert_eq!(lines[13].trim(), "", "{frame}");
}

/// `clampDetail`.
#[test]
fn clamp_detail_wraps_and_truncates() {
    use crate::ui::dialog::clamp_detail;
    assert_eq!(clamp_detail("short", 10, 3), "short");
    assert_eq!(clamp_detail("one two three four", 9, 3), "one two\nthree\nfour");
    assert_eq!(clamp_detail("one two three four five", 9, 2), "one two\nthree fo…");
    assert_eq!(clamp_detail("abcdefghij", 4, 3), "abcd\nefgh\nij");
}

// ---- keybinds ------------------------------------------------------------------------------------------------------

/// 2.6.4's defaults: the palette also opens with ctrl+shift+p and super+k, and user messages step with super+alt+[/].
#[test]
fn new_default_keybinds() {
    use crate::keymap::Match;
    let a = app();
    let full = |id: &str, key: &str| a.keybinds.match_command(id, &crate::keymap::parse_sequence(key).unwrap()) == Match::Full;
    assert!(full("command.palette.show", "ctrl+p"));
    assert!(full("command.palette.show", "ctrl+shift+p"));
    assert!(full("command.palette.show", "super+k"));
    assert!(full("session.message.user.next", "super+alt+]"));
    assert!(full("session.message.user.previous", "super+alt+["));
    assert_eq!(a.keybinds.shortcut("command.palette.show"), "ctrl+p");
}

// ---- #70223: the system theme's paste chip -------------------------------------------------------------------------

/// `paste-chip.test.ts` "the system theme draws a readable paste chip".
#[test]
fn the_system_theme_draws_a_readable_paste_chip() {
    use crate::theme::{Mode, SyntaxStyle, ThemeManager, TerminalColors, color::contrast, terminal_mode};
    let cases: [(&str, &str, &str, [&str; 16], &str); 5] = [
        ("VS Code Dark", "#1e1e1e", "#cccccc", ["#000000", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5", "#666666", "#f14c4c", "#23d18b", "#f5f543", "#3b8eea", "#d670d6", "#29b8db", "#e5e5e5"], "#1e1e1e"),
        ("Catppuccin Mocha", "#1e1e2e", "#cdd6f4", ["#45475a", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de", "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#a6adc8"], "#1e1e2e"),
        ("xterm light", "#ffffff", "#000000", ["#000000", "#cd0000", "#00cd00", "#cdcd00", "#0000ee", "#cd00cd", "#00cdcd", "#e5e5e5", "#7f7f7f", "#ff0000", "#00ff00", "#ffff00", "#5c5cff", "#ff00ff", "#00ffff", "#ffffff"], "#000000"),
        ("Tango light", "#eeeeec", "#2e3436", ["#2e3436", "#cc0000", "#4e9a06", "#c4a000", "#3465a4", "#75507b", "#06989a", "#d3d7cf", "#555753", "#ef2929", "#8ae234", "#fce94f", "#729fcf", "#ad7fa8", "#34e2e2", "#eeeeec"], "#2e3436"),
        ("Solarized Light", "#fdf6e3", "#657b83", ["#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198", "#eee8d5", "#002b36", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4", "#93a1a1", "#fdf6e3"], "#000000"),
    ];
    for (name, bg, fgc, palette, expected) in cases {
        let colors = TerminalColors { palette: palette.iter().map(|c| Some(c.to_string())).collect(), default_foreground: Some(fgc.into()), default_background: Some(bg.into()) };
        let mode: Mode = terminal_mode(&colors).unwrap();
        for new_designs in [false, true] {
            let mut m = ThemeManager::new(Some("system"), mode, Some(mode));
            m.set_new_designs(new_designs);
            m.set_system_palette(Some(colors.clone()));
            let t = m.current.clone();
            let style = SyntaxStyle::from_theme(&t).get("extmark.paste");
            assert_eq!(style.bg.map(|c| c.hex()), Some(t.text.feedback.warning.base.hex()), "{name}");
            let chip = style.fg.unwrap();
            assert_eq!(chip.hex(), expected, "{name} new designs {new_designs}");
            assert!(contrast(chip, style.bg.unwrap()) >= 4.5, "{name}");
        }
    }
}

// ---- #71264 in Mini: the cache hit and the session cost ------------------------------------------------------------

/// Mini's usage carries the latest step's cache hit, and its cost follows `session.usage.updated` without adding a
/// step's cost onto it.
#[test]
fn mini_usage_carries_the_cache_hit_and_the_session_cost() {
    use crate::mini::transport::{Out, Transport};
    let mut t = Transport::new("ses_1", Some("/work/proj".into()), false, false, false);
    let ev = |kind: &str, data: Value| Event { id: format!("evt_{}", crate::util::id_body(false)), created: 1, kind: kind.into(), data, ..Default::default() };
    let usage = |t: &mut Transport| {
        t.take().into_iter().rev().find_map(|o| match o {
            Out::Patch(p) => p.usage.flatten(),
            _ => None,
        })
    };
    t.apply(&ev("session.usage.updated", json!({ "sessionID": "ses_1", "cost": 2.0 })), Some("/work/proj"));
    let _ = usage(&mut t);
    t.apply(&ev("session.step.ended", json!({ "sessionID": "ses_1", "cost": 0.25, "tokens": { "input": 100, "output": 10, "reasoning": 0, "cache": { "read": 99_900, "write": 0 } } })), Some("/work/proj"));
    let u = usage(&mut t).unwrap();
    assert_eq!(u.cache_hit, Some(99.9));
    // The authoritative cost stays; the step's isn't added on.
    assert_eq!(u.cost, Some(2.0));
    t.apply(&ev("session.usage.updated", json!({ "sessionID": "ses_1", "cost": 2.25 })), Some("/work/proj"));
    let u = usage(&mut t).unwrap();
    assert_eq!((u.cost, u.cache_hit), (Some(2.25), Some(99.9)));
    // Another session's update is not ours.
    t.apply(&ev("session.usage.updated", json!({ "sessionID": "ses_other", "cost": 9.0 })), Some("/work/proj"));
    assert!(usage(&mut t).is_none());
}
