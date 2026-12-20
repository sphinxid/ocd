//! The 2.4.5 catch-up of the terminal UI: an armed interrupt clears when its run ends (#68085), redo takes back the
//! prompt an undo restored (#68098), the composer opens on running subagents first (#68240), sessions found by ID in
//! the command palette, the session list and the Open dialog (#67779), the Connect dialog matching IDs (#67447),
//! the prompt metadata without the provider's last segment (#68180) and auto-accept leaving required permissions to
//! the user (#67687).

use super::catchup225_tests::{Handler, Log, drive_until, flow};
use super::composer::{BusyCounts, busy_tab};
use super::restore::{append_prompt, remove_prompt};
use super::tests::{app, render, session};
use super::*;
use crate::keymap::Stroke;
use crate::state::PromptInfo;
use serde_json::{Value, json};
use std::sync::Arc;

fn event(kind: &str, data: Value) -> Event {
    Event { id: format!("evt_{}", crate::util::id_body(false)), created: 1, kind: kind.into(), data, ..Default::default() }
}

fn typ(a: &mut App, text: &str) {
    for c in text.chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
}

fn info(text: &str) -> PromptInfo {
    PromptInfo { text: text.into(), skills: Some(vec![]), ..Default::default() }
}

fn posts(log: &Log, suffix: &str) -> usize {
    log.calls().iter().filter(|c| c.starts_with("POST") && c.ends_with(suffix)).count()
}

// ---- #68085: an armed interrupt belongs to its run -------------------------------------------------------------

/// `session-interrupt-rearm.test.tsx` "an escape armed during one run does not interrupt the next run".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escape_armed_during_one_run_does_not_interrupt_the_next_run() {
    let route: Handler = Arc::new(|method: &str, path: &str| match (method, path) {
        ("POST", p) if p.ends_with("/interrupt") => (200, json!({ "interrupted": false })),
        _ => (200, json!({ "data": null })),
    });
    let (mut a, mut rx, log) = flow(route).await;
    let sid = session(&mut a);
    a.store.active.insert(sid.clone(), true);
    // One escape arms the interrupt, then the run ends on its own and the next one starts.
    a.on_key(Stroke::key("escape"));
    assert!(render(&mut a, 100, 30).join("\n").contains("again to interrupt"));
    a.on_event(event("session.execution.succeeded", json!({ "sessionID": sid })));
    assert_eq!(a.interrupt, 0);
    assert!(!render(&mut a, 100, 30).join("\n").contains("again to interrupt"));
    a.on_event(event("session.execution.started", json!({ "sessionID": sid })));
    assert!(a.running());
    // The new run starts unarmed: one escape only arms it, and a second one interrupts.
    assert!(!render(&mut a, 100, 30).join("\n").contains("again to interrupt"));
    a.on_key(Stroke::key("escape"));
    assert!(render(&mut a, 100, 30).join("\n").contains("again to interrupt"));
    assert_eq!(posts(&log, "/interrupt"), 0);
    a.on_key(Stroke::key("escape"));
    drive_until(&mut a, &mut rx, 5000, |_| posts(&log, "/interrupt") == 1).await;
    assert_eq!(posts(&log, "/interrupt"), 1);
}

/// `resetComposer` (a clear, a stash or a submit) disarms it too.
#[test]
fn clearing_the_composer_disarms_the_interrupt() {
    let mut a = app();
    let sid = session(&mut a);
    a.store.active.insert(sid, true);
    a.on_key(Stroke::key("escape"));
    assert_eq!(a.interrupt, 1);
    typ(&mut a, "draft");
    assert_eq!(a.interrupt, 1);
    a.run_command("prompt.clear", None);
    assert_eq!((a.interrupt, a.interrupt_at), (0, None));
}

// ---- #68098: redo takes back the prompt an undo put back -------------------------------------------------------

/// `history.test.ts` "removes an appended prompt but keeps text typed after it".
#[test]
fn removes_an_appended_prompt_but_keeps_text_typed_after_it() {
    let mut first = info("@a.ts keep");
    first.files.push(json!({ "uri": "file:///a.ts", "mention": { "start": 0, "end": 5, "text": "@a.ts" } }));
    let mut removed = info("undo");
    removed.files.push(json!({ "uri": "file:///b.ts", "mention": { "start": 0, "end": 4, "text": "undo" } }));
    let appended = append_prompt(&first, &removed);
    let at = first.text.len() + 2;
    let back = remove_prompt(&appended, &removed, at);
    assert_eq!((back.text.as_str(), &back.files, &back.agents, &back.pasted), (first.text.as_str(), &first.files, &first.agents, &first.pasted));
    let mut tailed = appended.clone();
    tailed.text.push_str(" tail");
    assert_eq!(remove_prompt(&tailed, &removed, at).text, format!("{}\n\n tail", first.text));
    assert_eq!(remove_prompt(&info("undo tail"), &info("undo"), 0).text, " tail");
    // Text no longer where it was put is left alone.
    assert_eq!(remove_prompt(&info("please undo"), &info("undo"), 0).text, "please undo");
}

/// Ranges after the removed prompt shift left by its width (wide characters count two cells); ranges inside it go.
#[test]
fn ranges_after_a_removed_prompt_shift_left() {
    let removed = {
        let mut p = info("漢字 @x.ts");
        p.files.push(json!({ "uri": "file:///x.ts", "mention": { "start": 5, "end": 10, "text": "@x.ts" } }));
        p
    };
    let mut prompt = append_prompt(&info("keep"), &removed);
    prompt.text.push_str(" @y.ts");
    let start = crate::app::restore::measure_edit_text(&prompt.text) - 5;
    prompt.files.push(json!({ "uri": "file:///y.ts", "mention": { "start": start, "end": start + 5, "text": "@y.ts" } }));
    let back = remove_prompt(&prompt, &removed, "keep".len() + 2);
    assert_eq!(back.text, "keep\n\n @y.ts");
    assert_eq!(back.files.len(), 1);
    assert_eq!(back.files[0]["mention"], json!({ "start": 7, "end": 12, "text": "@y.ts" }));
}

/// `draft-stash.test.ts` (2.4.5): a redo takes back only the prompt an undo stashed; a stale record leaves later text
/// alone; a restore that cannot be redone leaves no record.
#[test]
fn a_redo_takes_back_only_the_prompt_an_undo_stashed() {
    let mut a = app();
    a.drafts.insert("ses_redo".into(), info("notes"));
    a.append_to_session_prompt("ses_redo", &info("alpha"), true);
    assert_eq!(a.drafts["ses_redo"].text, "notes\n\nalpha");
    a.drafts.insert("ses_redo".into(), info("notes\n\nalphabravo"));
    a.clear_restored_prompt("ses_redo");
    assert_eq!(a.drafts["ses_redo"].text, "notes\n\nbravo");

    a.drafts.insert("ses_stale".into(), info(""));
    a.append_to_session_prompt("ses_stale", &info("fix tests"), true);
    a.drafts.remove("ses_stale");
    a.drafts.insert("ses_stale".into(), info("please fix tests again"));
    a.append_to_session_prompt("ses_stale", &info("other"), true);
    a.clear_restored_prompt("ses_stale");
    assert_eq!(a.drafts["ses_stale"].text, "please fix tests again");

    a.drafts.insert("ses_no_redo".into(), info(""));
    a.append_to_session_prompt("ses_no_redo", &info("alpha"), false);
    a.clear_restored_prompt("ses_no_redo");
    assert_eq!(a.drafts["ses_no_redo"].text, "alpha");
}

fn redo_routes() -> Handler {
    Arc::new(|method: &str, path: &str| match (method, path) {
        ("POST", p) if p.ends_with("/interrupt") => (200, json!({ "interrupted": true })),
        ("POST", p) if p.ends_with("/revert/stage") => (200, json!({ "data": { "messageID": "msg_1" } })),
        _ => (200, json!({ "data": null })),
    })
}

/// `/undo`, typing before or after the redo, then `/redo`: the composer's text afterwards.
async fn redo(before: &str, after: &str) -> String {
    let (mut a, mut rx, log) = flow(redo_routes()).await;
    let sid = session(&mut a);
    a.run_command("session.undo", None);
    drive_until(&mut a, &mut rx, 5000, |a| a.editor.text == "Fix the bug in parser.ts").await;
    assert_eq!(a.editor.text, "Fix the bug in parser.ts");
    a.store.sessions.get_mut(&sid).unwrap().revert = Some(crate::api::types::Revert { message_id: "msg_1".into(), ..Default::default() });
    typ(&mut a, before);
    a.run_command("session.redo", None);
    drive_until(&mut a, &mut rx, 5000, |_| log.calls().iter().any(|c| c == &format!("DELETE /api/session/{sid}/revert"))).await;
    drive_until(&mut a, &mut rx, 2000, |a| !a.editor.text.contains("parser")).await;
    typ(&mut a, after);
    a.editor.text.clone()
}

/// `session-redo-prompt.test.tsx` "redo clears the prompt an undo put back, so the next submit sends only what was
/// typed".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redo_clears_the_prompt_an_undo_put_back() {
    assert_eq!(redo("", "bravo").await, "bravo");
}

/// `session-redo-prompt.test.tsx` "redo keeps text typed after the undo".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redo_keeps_text_typed_after_the_undo() {
    assert_eq!(redo("bravo", "").await, "bravo");
}

/// A submit or clear already took the restored text back, so a later redo changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clear_forgets_the_redo_record() {
    let (mut a, mut rx, _) = flow(redo_routes()).await;
    let sid = session(&mut a);
    a.run_command("session.undo", None);
    drive_until(&mut a, &mut rx, 5000, |a| a.editor.text == "Fix the bug in parser.ts").await;
    assert!(a.restored_prompts.contains_key(&sid));
    a.run_command("prompt.clear", None);
    assert!(!a.restored_prompts.contains_key(&sid));
}

// ---- #68332: a single-line mention is one line ----------------------------------------------------------------

#[test]
fn a_single_line_file_mention_attaches_that_line_only() {
    use crate::util::prompt_parse::{line_range_query, parse_file_line_range, with_line_range};
    let (base, range) = parse_file_line_range("a.ts#7");
    let range = range.unwrap();
    assert_eq!((with_line_range(&base, range), line_range_query(range)), ("a.ts#7".to_string(), "?start=7&end=7".to_string()));
    let range = parse_file_line_range("a.ts#7-").1.unwrap();
    assert_eq!((with_line_range("a.ts", range), line_range_query(range)), ("a.ts#7-".to_string(), "?start=7".to_string()));
}

// ---- #68240: the composer opens on running subagents first -----------------------------------------------------

/// `composer-tabs.test.tsx` "the picker opens on running subagents whatever else runs".
#[test]
fn the_picker_opens_on_running_subagents_whatever_else_runs() {
    for scripts in 0..3 {
        for shells in 0..3 {
            assert_eq!(busy_tab(BusyCounts { scripts, images: 1, videos: 1, subagents: 1, shells }), "subagents", "{scripts} scripts, {shells} shells");
        }
    }
    assert_eq!(busy_tab(BusyCounts { scripts: 1, subagents: 0, shells: 1, ..Default::default() }), "jobs");
}

// ---- #67779: sessions by ID -----------------------------------------------------------------------------------

const REMOTE: &str = "ses_remote00000000000000000000";

fn remote_session(id: &str, parent: Option<&str>, archived: bool) -> Value {
    let mut s = json!({
        "id": id, "title": "Found by ID", "projectID": "prj_1", "location": { "directory": "/work/proj/sub" },
        "time": { "created": 1, "updated": 2 }
    });
    if let Some(p) = parent {
        s["parentID"] = json!(p);
    }
    if archived {
        s["time"]["archived"] = json!(3);
    }
    s
}

fn palette_rows(a: &App) -> Vec<(String, Option<String>)> {
    let sel = match &a.dialogs.last().unwrap().body {
        crate::ui::dialog::Body::Select(s) => s,
        _ => panic!("not a select"),
    };
    sel.options.iter().filter(|o| o.value.starts_with("session:")).map(|o| (o.title.clone(), o.search_footer.clone())).collect()
}

/// `command-palette.test.tsx`: a session ID typed in the palette offers that session ("Searching session…" while it
/// is fetched), archived ones marked; selecting it routes there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_palette_finds_a_session_by_id() {
    let route: Handler = Arc::new(|method: &str, path: &str| match (method, path) {
        ("GET", p) if p == format!("/api/session/{REMOTE}") => (200, json!({ "data": remote_session(REMOTE, None, true) })),
        ("GET", p) if p.starts_with("/api/session/ses_") => (404, json!({ "_tag": "SessionNotFoundError", "message": "Session not found" })),
        _ => (200, json!({ "data": null })),
    });
    let (mut a, mut rx, _) = flow(route).await;
    a.run_command("command.palette.show", None);
    typ(&mut a, REMOTE);
    assert!(a.palette_session.loading);
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("Searching session…"), "{lines}");
    drive_until(&mut a, &mut rx, 5000, |a| !a.palette_session.loading).await;
    assert_eq!(palette_rows(&a), [("Found by ID".to_string(), Some("Archived session · sub".to_string()))]);
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("Found by ID"), "{lines}");
    // `@session:` mentions are IDs too; a short `ses_` is not.
    a.dialogs.clear();
    a.run_command("command.palette.show", None);
    typ(&mut a, "ses_short");
    assert!(a.palette_session.id.is_none());
    assert!(palette_rows(&a).is_empty());
    // Selecting the row routes to the session, which the store now holds.
    a.dialogs.clear();
    a.run_command("command.palette.show", None);
    typ(&mut a, REMOTE);
    drive_until(&mut a, &mut rx, 5000, |a| !a.palette_session.loading).await;
    a.on_key(Stroke::key("return"));
    assert_eq!(a.route, Route::Session(REMOTE.into()));
    assert!(a.dialogs.is_empty());
    assert_eq!(a.store.session(REMOTE).map(|s| s.location.directory.as_str()), Some("/work/proj/sub"));
}

/// A session the store already holds is offered without a fetch, by its exact ID even when short.
#[test]
fn the_palette_offers_a_loaded_session_by_its_id() {
    let mut a = app();
    session(&mut a);
    a.navigate(Route::Home);
    a.run_command("command.palette.show", None);
    typ(&mut a, "ses_test");
    assert!(!a.palette_session.loading);
    assert_eq!(palette_rows(&a).len(), 1);
    assert_eq!(palette_rows(&a)[0].0, "Fix parser bug");
    assert!(palette_rows(&a)[0].1.as_deref().unwrap().starts_with("Session · "));
}

/// `dialog-session-list.test.tsx`: an exact ID the store holds is listed alone, a child too; the local filter also
/// matches IDs.
#[test]
fn the_session_list_finds_a_session_by_id() {
    let mut a = app();
    let id = "ses_child00000000000000000000";
    for (sid, parent, title) in [("ses_root0000000000000000000", None, "Root work"), (id, Some("ses_root0000000000000000000"), "Child work")] {
        a.store.remember(SessionInfo {
            id: sid.into(),
            parent_id: parent.map(str::to_string),
            title: Some(title.into()),
            location: LocationRef { directory: "/work/proj".into(), workspace_id: None },
            ..Default::default()
        });
    }
    a.open_session_list();
    a.session_search.loading = false;
    typ(&mut a, id);
    a.session_search.query = id.into();
    a.session_search.loading = false;
    a.session_search.latest = None;
    a.refresh_session_list();
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("Child work"), "{lines}");
    assert!(!lines.contains("Root work"), "{lines}");
}

/// The server search fetches an exact ID beside the list and puts it first; selecting it remembers the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_search_puts_an_exact_id_first() {
    let route: Handler = Arc::new(|method: &str, path: &str| match (method, path) {
        ("GET", "/api/session") => (200, json!({ "data": [remote_session("ses_listed00000000000000000", None, false)], "cursor": {} })),
        ("GET", p) if p == format!("/api/session/{REMOTE}") => (200, json!({ "data": remote_session(REMOTE, Some("ses_parent"), false) })),
        ("GET", "/api/location") => (200, json!({ "directory": "/work/proj", "project": { "id": "prj_1", "directory": "/work/proj", "canonical": "/work/proj" } })),
        _ => (200, json!({ "data": null })),
    });
    let (mut a, mut rx, _) = flow(route).await;
    a.store.location_mut("/work/proj").info = Some(LocationInfo {
        directory: "/work/proj".into(),
        project: ProjectRef { id: "prj_1".into(), directory: "/work/proj".into(), canonical: "/work/proj".into() },
    });
    a.open_session_list();
    typ(&mut a, REMOTE);
    drive_until(&mut a, &mut rx, 5000, |a| !a.session_search.loading && a.session_search.query == REMOTE).await;
    let found: Vec<String> = a.session_search.latest.as_ref().unwrap().sessions.iter().map(|s| s.id.clone()).collect();
    assert_eq!(found, [REMOTE, "ses_listed00000000000000000"]);
    // The exact ID is a child, listed anyway, first.
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("Found by ID"), "{lines}");
    a.on_key(Stroke::key("return"));
    assert_eq!(a.route, Route::Session(REMOTE.into()));
    assert!(a.store.session(REMOTE).is_some());
}

#[test]
fn the_open_dialog_reads_session_ids_like_the_palette() {
    use crate::util::session_mention::parse_session_id;
    assert_eq!(parse_session_id(&format!("@session:{REMOTE}")).as_deref(), Some(REMOTE));
    assert_eq!(parse_session_id("ses_12345678901234567").as_deref(), Some("ses_12345678901234567"));
}

// ---- #67447: the Connect dialog matches integration IDs --------------------------------------------------------

/// `dialog-integration.test.tsx` "search matches integrations by ID as well as name".
#[test]
fn integration_search_matches_ids() {
    let mut a = app();
    a.store.location_mut("/work/proj").integrations = Some(vec![
        json!({ "id": "openai", "name": "OpenAI", "methods": [{ "type": "key", "label": "API key" }], "connections": [] }),
        json!({ "id": "google", "name": "Gemini API key", "methods": [{ "type": "key", "label": "Gemini API key" }], "connections": [] }),
    ]);
    a.open_integrations(false, None, false);
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("OpenAI"), "{lines}");
    typ(&mut a, "google");
    let lines = render(&mut a, 100, 30).join("\n");
    assert!(lines.contains("Gemini API key"), "{lines}");
    assert!(!lines.contains("OpenAI"), "{lines}");
}

// ---- #67687: auto-accept leaves required permissions to the user -----------------------------------------------

fn permission(id: &str, required: bool) -> PermissionRequest {
    PermissionRequest {
        id: id.into(),
        session_id: "ses_test".into(),
        action: "shell".into(),
        resources: vec!["git push".into()],
        metadata: required.then(|| json!({ "required": true })),
        source: Some(json!({ "type": "tool", "messageID": "msg_2", "id": "t3" })),
        ..Default::default()
    }
}

#[test]
fn auto_accept_still_prompts_for_required_permissions() {
    let mut a = app();
    let sid = session(&mut a);
    a.autoaccept = true;
    a.store.permissions.insert(sid.clone(), vec![permission("per_normal", false)]);
    assert!(a.active_permission().is_none());
    a.store.permissions.insert(sid.clone(), vec![permission("per_normal", false), permission("per_req", true)]);
    assert_eq!(a.active_permission().map(|p| p.id), Some("per_req".into()));
    a.autoaccept = false;
    assert_eq!(a.active_permission().map(|p| p.id), Some("per_req".into()), "the shown request stays");
}

/// A required request's `permission.asked` is not answered by auto-accept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_accept_does_not_reply_to_a_required_request() {
    let (mut a, mut rx, log) = flow(Arc::new(|_: &str, _: &str| (200, json!({ "data": null })))).await;
    let sid = session(&mut a);
    a.autoaccept = true;
    a.on_event(event("permission.asked", json!({ "id": "per_req", "sessionID": sid, "action": "shell", "resources": ["git push"], "metadata": { "required": true } })));
    a.on_event(event("permission.asked", json!({ "id": "per_normal", "sessionID": sid, "action": "read", "resources": [".env"] })));
    let replied = |log: &Log| log.calls().into_iter().filter(|c| c.contains("/permission/")).collect::<Vec<_>>();
    drive_until(&mut a, &mut rx, 5000, |_| !replied(&log).is_empty()).await;
    drive_until(&mut a, &mut rx, 300, |_| false).await;
    let calls = replied(&log);
    assert!(calls.iter().all(|c| c.contains("per_normal")), "{calls:?}");
    assert_eq!(calls.len(), 1);
}

// ---- #68180: no provider-segment fallback in the prompt metadata -----------------------------------------------

#[test]
fn the_prompt_metadata_drops_the_provider_entirely_when_it_does_not_fit() {
    let mut a = app();
    session(&mut a);
    a.store.location_mut("/work/proj").providers =
        Some(vec![ProviderInfo { id: "anthropic".into(), name: "OpenCode Console / acme".into(), ..Default::default() }]);
    let mut shown = false;
    for width in 44..140 {
        for line in render(&mut a, width, 30) {
            if line.contains("acme") {
                shown = true;
                // The full provider fits or none does; never its last ` / ` segment alone.
                assert!(line.contains("OpenCode Console / acme"), "{width}: {line}");
            }
        }
    }
    assert!(shown);
}
