//! The two TUI experiments 2.6.4 adds, each off unless set in tui.json `experimental`: `compaction_fold` (#70462,
//! `session-compaction-fold.test.tsx`) and `terminal-results` (#71422, `session-tabs.test.tsx`).

use super::program_status::Pending;
use super::tests::app_with;
use super::*;
use crate::keymap::Stroke;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};

// ---- terminal-results ----------------------------------------------------------------------------------------------

/// An app showing session `first`, idle since 2 and never viewed, with `outcome`.
fn results_app(outcome: &str, enabled: bool, tabs: bool) -> App {
    let mut a = app_with(json!({ "tabs": { "mode": if tabs { "on" } else { "off" } }, "animations": false, "experimental": { "terminal-results": enabled } }));
    let mut info = SessionInfo { id: "first".into(), title: Some("Build".into()), outcome: Some(outcome.into()), ..Default::default() };
    info.time.idle = Some(2);
    a.store.remember(info);
    if tabs {
        a.tabs = vec!["first".into()];
    }
    a.route = Route::Session("first".into());
    a.focused = Some(true);
    a
}

/// `session-tabs.test.tsx` "reports an unread %s result only until focus returns, even with tabs off".
#[test]
fn reports_an_unread_result_only_until_focus_returns_even_with_tabs_off() {
    for (outcome, state) in [("succeeded", "done"), ("failed", "error")] {
        let mut a = results_app(outcome, true, false);
        let mut status = super::program_status::ProgramStatus::default();
        // Reading the visible session does not flash a badge.
        assert_eq!(a.program_status_sessions(), []);
        assert_eq!(status.update(&a.program_status_sessions()), "\x1b]7501;state=idle:app=opencode\x1b\\");
        a.focused = Some(false);
        let sessions = a.program_status_sessions();
        let expected = match state {
            "done" => Pending::Done { id: "first".into(), title: Some("Build".into()) },
            _ => Pending::Error { id: "first".into(), title: Some("Build".into()) },
        };
        assert_eq!(sessions, [expected]);
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "Build");
        assert_eq!(
            status.update(&sessions),
            format!("\x1b]7501;state={state}:app=opencode:title={b64}\x1b\\\x1b]7501;state={state}:id=first:app=opencode:title={b64}\x1b\\")
        );
        a.focused = Some(true);
        assert_eq!(status.update(&a.program_status_sessions()), "\x1b]7501;state=clear:id=first\x1b\\\x1b]7501;state=idle:app=opencode\x1b\\");
        // A session read elsewhere is not unread any more.
        a.focused = Some(false);
        a.store.sessions.get_mut("first").unwrap().time.viewed = Some(2);
        assert_eq!(a.program_status_sessions(), []);
    }
}

/// `session-tabs.test.tsx` "keeps the terminal idle for %s with terminal-results %p".
#[test]
fn keeps_the_terminal_idle_without_the_experiment_or_a_result() {
    for (outcome, enabled) in [("succeeded", false), ("interrupted", true)] {
        let mut a = results_app(outcome, enabled, true);
        a.focused = Some(false);
        assert_eq!(a.program_status_sessions(), [], "{outcome}");
    }
    // A tab visited here reports its result once another session is in view.
    let mut a = results_app("succeeded", true, true);
    a.program_sessions();
    a.store.remember(SessionInfo { id: "other".into(), ..Default::default() });
    a.tabs.push("other".into());
    a.route = Route::Session("other".into());
    assert_eq!(a.program_status_sessions(), [Pending::Done { id: "first".into(), title: Some("Build".into()) }]);
}

/// `session-tabs.test.tsx` "withholds an unread result while a background job can wake the session".
#[test]
fn withholds_an_unread_result_while_a_background_job_can_wake_the_session() {
    let mut a = results_app("succeeded", true, true);
    let job = |status: &str| Event {
        id: format!("evt_{status}"),
        created: 1,
        kind: "experimental.job.updated".into(),
        data: json!({ "info": { "id": "job_a", "kind": "codemode", "sessionID": "first", "status": status, "time": { "started": 1 } } }),
        ..Default::default()
    };
    a.on_event(job("running"));
    assert_eq!(a.store.jobs_for("first").len(), 1);
    a.focused = Some(false);
    assert_eq!(a.program_status_sessions(), []);
    a.on_event(job("completed"));
    assert!(a.store.jobs_for("first").is_empty());
    assert_eq!(a.program_status_sessions(), [Pending::Done { id: "first".into(), title: Some("Build".into()) }]);
}

// ---- compaction_fold -----------------------------------------------------------------------------------------------

const SID: &str = "ses_compaction_fold";

fn prompts(name: &str, count: usize) -> Vec<Value> {
    (0..count).map(|i| json!({ "type": "user", "id": format!("{name}{i}"), "text": format!("Prompt {name}{i}"), "time": { "created": 1 } })).collect()
}

fn compaction(name: &str, status: &str) -> Value {
    compaction_of(name, status, 40)
}

/// A compaction whose summary has `steps` lines.
fn compaction_of(name: &str, status: &str, steps: usize) -> Value {
    let summary: Vec<String> = (0..steps).map(|i| format!("- {name} step {i}")).collect();
    json!({ "type": "compaction", "id": name, "status": status, "reason": "auto", "summary": summary.join("\n"), "time": { "created": 1 } })
}

/// An 80×30 app showing `messages`, with Find on and `compaction_fold` as `fold` says.
fn fold_app(messages: Vec<Value>, verbosity: &str, fold: bool) -> App {
    let mut a = app_with(json!({
        "tabs": { "mode": "off" },
        "animations": false,
        "session": { "verbosity": verbosity },
        "experimental": { "compaction_fold": fold, "session-find": true },
    }));
    a.store.remember(SessionInfo {
        id: SID.into(),
        title: Some("Folds".into()),
        location: LocationRef { directory: "/work/proj".into(), workspace_id: None },
        ..Default::default()
    });
    a.store.messages.insert(SID.into(), serde_json::from_value(json!(messages)).unwrap());
    a.store.loaded.insert(format!("session:{SID}"));
    a.store.loaded.insert(format!("session.message:{SID}"));
    a.store.loaded.insert(format!("session.pending:{SID}"));
    a.route = Route::Session(SID.into());
    a
}

/// Draw until the app settles, returning the screen's lines.
fn frame(a: &mut App) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(80, 30)).unwrap();
    for _ in 0..8 {
        term.draw(|f| a.draw(f)).unwrap();
        a.dirty = std::mem::take(&mut a.redraw);
        if !a.dirty {
            break;
        }
    }
    let buf = term.backend().buffer().clone();
    (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect()
}

fn row_of(lines: &[String], text: &str) -> Option<u16> {
    lines.iter().position(|l| l.contains(text)).map(|y| y as u16)
}

fn screen(lines: &[String]) -> String {
    lines.join("\n")
}

fn mouse(a: &mut App, kind: MouseEventKind, x: u16, y: u16) {
    a.on_mouse(MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE });
}

fn click(a: &mut App, x: u16, y: u16) {
    mouse(a, MouseEventKind::Down(MouseButton::Left), x, y);
    mouse(a, MouseEventKind::Up(MouseButton::Left), x, y);
}

fn find(a: &mut App, query: &str) -> Vec<String> {
    a.on_key(Stroke::ctrl("x"));
    a.on_key(Stroke::key("f"));
    a.paste(query);
    let lines = frame(a);
    assert!(screen(&lines).contains("Find · 1 of 1"), "{}", screen(&lines));
    lines
}

/// Its match stays on screen.
fn close_find(a: &mut App, query: &str) {
    a.on_key(Stroke::key("escape"));
    let lines = frame(a);
    assert!(!screen(&lines).contains("Find ·") && screen(&lines).contains(query), "{}", screen(&lines));
}

/// The transcript's first row.
fn top(a: &App) -> u16 {
    a.transcript_rect.y
}

/// `session-compaction-fold.test.tsx` "a summary opens and closes in place, and the last one opens from its start".
#[test]
fn a_summary_opens_and_closes_in_place_and_the_last_one_opens_from_its_start() {
    let mut messages = prompts("a", 8);
    messages.push(compaction("first", "completed"));
    messages.extend(prompts("b", 2));
    messages.push(compaction("last", "completed"));
    let mut a = fold_app(messages, "medium", true);
    let lines = frame(&mut a);
    assert_eq!(screen(&lines).matches("+ Compaction").count(), 2, "{}", screen(&lines));
    let row = row_of(&lines, "+ Compaction").unwrap();
    for sign in ["−", "+"] {
        click(&mut a, 40, row);
        let lines = frame(&mut a);
        assert_eq!(row_of(&lines, &format!("{sign} Compaction")), Some(row), "{}", screen(&lines));
        assert_eq!(screen(&lines).contains("Jump to latest"), sign == "−", "{}", screen(&lines));
    }
    // Find ends at a match without moving a reader at the bottom, though the jump counts as away (2.6.4 shows "Jump to
    // latest" there too) until the toggle below ends it.
    find(&mut a, "b1");
    close_find(&mut a, "b1");
    assert!(screen(&frame(&mut a)).contains("Jump to latest"));
    let toggle = a.commands().into_iter().find(|c| c.id == "session.compaction.toggle").expect("the toggle is offered");
    assert_eq!(toggle.title, "Toggle compaction summary");
    assert!(a.run_command("session.compaction.toggle", None));
    let lines = frame(&mut a);
    assert_eq!(row_of(&lines, "− Compaction"), Some(top(&a)), "{}", screen(&lines));
    assert!(screen(&lines).contains("last step 0"));
}

/// `session-compaction-fold.test.tsx` "a summary that folds around its reader leaves them on its line".
#[test]
fn a_summary_that_folds_around_its_reader_leaves_them_on_its_line() {
    let mut messages = vec![compaction("long", "completed")];
    messages.extend(prompts("b", 12));
    messages.push(compaction("live", "running"));
    let mut a = fold_app(messages, "high", true);
    let step = "long step 30";
    let on_line = |a: &mut App| {
        let lines = frame(a);
        assert_eq!(row_of(&lines, "+ Compaction"), Some(top(a)), "{}", screen(&lines));
    };
    assert!(screen(&frame(&mut a)).contains("live step 39"));

    // High shows it anyway, so closing Find leaves nothing that keeps it open at Low.
    find(&mut a, step);
    close_find(&mut a, step);
    assert!(a.run_command("session.verbosity.cycle", None));
    assert_eq!(a.config.verbosity(), "low");
    on_line(&mut a);

    // Find opens it, but does not survive leaving the session.
    let lines = find(&mut a, step);
    assert!(screen(&lines).contains(step), "{}", screen(&lines));
    a.navigate(Route::Home);
    frame(&mut a);
    a.navigate(Route::Session(SID.into()));
    on_line(&mut a);

    // A summary that only Find held open stays open; the toggle then folds it around its reader.
    find(&mut a, step);
    close_find(&mut a, step);
    assert!(a.run_command("session.compaction.toggle", None));
    on_line(&mut a);

    // A running one never folds.
    a.on_click(Click::JumpBottom);
    let lines = frame(&mut a);
    assert!(screen(&lines).contains("live step 39"), "{}", screen(&lines));
}

/// Off by default: a summary shows in full, its line has no sign and takes no click, and there is no toggle.
#[test]
fn compactions_stay_open_without_the_experiment() {
    let mut messages = prompts("a", 2);
    messages.push(compaction_of("first", "completed", 5));
    messages.extend(prompts("b", 1));
    let mut a = fold_app(messages, "medium", false);
    let lines = frame(&mut a);
    let text = screen(&lines);
    assert!(text.contains("─ Compaction ─") && text.contains("first step 4") && !text.contains("+ Compaction"), "{text}");
    assert!(!a.commands().iter().any(|c| c.id == "session.compaction.toggle"));
    assert!(!a.run_command("session.compaction.toggle", None));
    assert!(a.fold_ctx().is_none());
}

/// Only a finished summary folds: a running one streams and a failure shows its error. The line lights up under the
/// mouse, and High verbosity opens it.
#[test]
fn only_a_finished_summary_folds_and_its_line_lights_up() {
    let failed = json!({ "type": "compaction", "id": "broken", "status": "failed", "reason": "auto", "summary": "", "error": { "type": "unknown", "message": "Compaction went wrong" }, "time": { "created": 1 } });
    let messages = vec![prompts("a", 1).remove(0), failed, compaction_of("done", "completed", 5), prompts("b", 1).remove(0)];
    let mut a = fold_app(messages, "medium", true);
    let lines = frame(&mut a);
    let text = screen(&lines);
    assert!(text.contains("Compaction went wrong") && text.contains("+ Compaction") && !text.contains("done step 0"), "{text}");
    assert_eq!(a.folded_compactions(SID), ["done"]);
    let row = row_of(&lines, "+ Compaction").unwrap();
    let line = &lines[row as usize];
    let x = crate::util::locale::width(&line[..line.find("Compaction").unwrap()]) as u16;
    let muted = a.theme().text.muted.tui();
    let base = a.theme().text.base.tui();
    let cell = |a: &mut App| {
        let mut term = Terminal::new(TestBackend::new(80, 30)).unwrap();
        term.draw(|f| a.draw(f)).unwrap();
        term.backend().buffer()[(x, row)].fg
    };
    assert_eq!(cell(&mut a), muted);
    mouse(&mut a, MouseEventKind::Moved, 2, row);
    assert_eq!(a.compaction_hover.as_deref(), Some("done"));
    assert_eq!(cell(&mut a), base);
    mouse(&mut a, MouseEventKind::Moved, 2, row.saturating_sub(3));
    assert_eq!(a.compaction_hover, None);
    assert_eq!(cell(&mut a), muted);
    // High verbosity opens it; the reader can still fold it there.
    a.config.set("session.verbosity", Some(json!("high")));
    let text = screen(&frame(&mut a));
    assert!(text.contains("− Compaction") && text.contains("done step 4"), "{text}");
    assert!(a.folded_compactions(SID).is_empty());
    a.toggle_compaction(SID, "done");
    assert_eq!(a.folded_compactions(SID), ["done"]);
}
