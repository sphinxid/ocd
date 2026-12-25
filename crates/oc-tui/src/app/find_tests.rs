//! Find in session (`session-find.test.tsx`, the `session-find` experiment): the bar in the prompt's place, the
//! counter, painted matches, moving between them and closing.

use super::tests::{app_with, render};
use super::*;
use crate::keymap::Stroke;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use serde_json::json;

const SID: &str = "ses_find";

/// An app showing the upstream fixture: a prompt, an answer with bold text, a code block and a table, an answer
/// mentioning typescript, a compaction summary, 16 filler prompts and a last prompt.
fn fixture(find: bool) -> App {
    fixture_with(find, false)
}

/// [`fixture`], with the `compaction_fold` experiment as 2.6.4's test sets it.
fn fixture_with(find: bool, fold: bool) -> App {
    let mut a = app_with(json!({ "tabs": { "mode": "off" }, "animations": false, "experimental": { "session-find": find, "compaction_fold": fold } }));
    a.store.remember(SessionInfo {
        id: SID.into(),
        title: Some("Find fixture".into()),
        agent: Some("build".into()),
        model: Some(ModelRef { id: "claude-sonnet".into(), provider_id: "anthropic".into(), variant: None }),
        location: LocationRef { directory: "/work/proj".into(), workspace_id: None },
        ..Default::default()
    });
    let model = json!({ "id": "claude-sonnet", "providerID": "anthropic" });
    let mut messages = vec![
        json!({ "id": "message-00", "type": "user", "text": "Where is the needle?", "time": { "created": 1 } }),
        json!({ "id": "message-01", "type": "assistant", "agent": "build", "model": model, "finish": "stop", "time": { "created": 2, "completed": 3 },
            "content": [{ "type": "text", "text": "The **Needle** is in the code:\n\n```ts\nconst needle = 1\n```\n\n| a | b |\n|---|---|\n| hay | needle |" }] }),
        // Still streaming: a delta never reaches a finished answer (2.6.7).
        json!({ "id": "message-01a", "type": "assistant", "agent": "build", "model": model, "time": { "created": 4 },
            "content": [{ "type": "text", "text": "```typescript\nconst x = 1\n```\n\nWe use typescript, **foo**bar." }] }),
        json!({ "id": "message-01b", "type": "compaction", "status": "completed", "reason": "manual", "summary": "The haystack was summarized, **foo**bar.", "time": { "created": 6 } }),
    ];
    for i in 0..16 {
        messages.push(json!({ "id": format!("message-{:02}", i + 2), "type": "user", "text": format!("Filler message {i}"), "time": { "created": i + 10 } }));
    }
    messages.push(json!({ "id": "message-99", "type": "user", "text": "Last needle here", "time": { "created": 99 } }));
    a.store.messages.insert(SID.into(), serde_json::from_value(json!(messages)).unwrap());
    a.store.loaded.insert(format!("session:{SID}"));
    a.store.loaded.insert(format!("session.message:{SID}"));
    a.store.loaded.insert(format!("session.pending:{SID}"));
    a.route = Route::Session(SID.into());
    a
}

/// Draw until the app settles (Find counts and centres over a few frames), returning the last buffer.
fn frame(a: &mut App) -> ratatui::buffer::Buffer {
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    // As the event loop does: what a draw asks for through `redraw` takes another frame.
    for _ in 0..8 {
        term.draw(|f| a.draw(f)).unwrap();
        a.dirty = std::mem::take(&mut a.redraw);
        if !a.dirty {
            break;
        }
    }
    term.backend().buffer().clone()
}

fn text(buf: &ratatui::buffer::Buffer) -> String {
    (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect::<Vec<_>>().join("\n")
}

/// Painted runs, by background: (text, current), with the line each is on (its text, rails and padding trimmed).
fn painted(a: &App, buf: &ratatui::buffer::Buffer) -> Vec<(String, bool, String)> {
    let t = a.theme();
    let (matched, current) = (t.find.background_match.tui(), t.find.background_current.tui());
    let mut out = Vec::new();
    for y in 0..buf.area.height {
        let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        let line = line.trim_start_matches(|c: char| c == '┃' || c == '│' || c.is_whitespace()).trim_end().trim_end_matches('│').trim().to_string();
        let mut run: Option<(String, Color)> = None;
        for x in 0..=buf.area.width {
            let cell = (x < buf.area.width).then(|| &buf[(x, y)]);
            let bg = cell.map(|c| c.bg);
            match (&mut run, bg) {
                (Some((s, c)), Some(b)) if *c == b => s.push_str(cell.unwrap().symbol()),
                _ => {
                    if let Some((s, c)) = run.take() {
                        out.push((s, c == current, line.clone()));
                    }
                    if let Some(b) = bg.filter(|b| *b == matched || *b == current) {
                        run = Some((cell.unwrap().symbol().to_string(), b));
                    }
                }
            }
        }
    }
    out
}

fn current_line(a: &App, buf: &ratatui::buffer::Buffer) -> Vec<String> {
    painted(a, buf).into_iter().filter(|(_, c, _)| *c).map(|(_, _, l)| l).collect()
}

fn open(a: &mut App) {
    a.on_key(Stroke::ctrl("x"));
    a.on_key(Stroke::key("f"));
}

fn typ(a: &mut App, s: &str) {
    for c in s.chars() {
        a.on_key(Stroke::key(&c.to_string()));
    }
}

/// `session-find.test.tsx` "Find highlights prompts and markdown, moves between matches, and clears on close".
#[test]
fn highlights_prompts_and_markdown_moves_between_matches_and_clears_on_close() {
    let mut a = fixture_with(true, true);
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Last needle here") && text(&buf).contains("Claude Sonnet"));
    assert!(!text(&buf).contains("Where is the needle?"));
    a.editor.insert("draft");

    open(&mut a);
    // Find takes the prompt's place.
    let buf = frame(&mut a);
    let screen = text(&buf);
    assert!(screen.contains("Find in session...") && screen.contains("shift+enter previous"), "{screen}");
    assert!(!screen.contains("Claude Sonnet"));
    typ(&mut a, "needle");
    // The first match is the oldest, so the transcript scrolls up to it.
    let buf = frame(&mut a);
    let screen = text(&buf);
    assert!(screen.contains("Find · 1 of 5") && screen.contains("Where is the needle?"), "{screen}");
    let words: Vec<String> = painted(&a, &buf).into_iter().map(|(s, _, _)| s).filter(|s| s.to_lowercase() == "needle").collect();
    assert_eq!(words, ["needle", "Needle", "needle", "needle"]);
    assert_eq!(current_line(&a, &buf), ["Where is the needle?"]);

    a.on_key(Stroke::key("return"));
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 2 of 5"));
    assert_eq!(current_line(&a, &buf), ["The Needle is in the code:"]);
    a.on_key(Stroke::key("return"));
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 3 of 5"));
    assert_eq!(current_line(&a, &buf), ["const needle = 1"]);
    // The cell's text also appears in the code block above it.
    a.on_key(Stroke::key("down"));
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 4 of 5"));
    let current = current_line(&a, &buf);
    assert!(current.len() == 1 && current[0].contains("hay"), "{current:?}");
    for _ in 0..4 {
        a.on_key(Stroke::key("up"));
    }
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 5 of 5") && text(&buf).contains("Last needle here"));
    // shift+enter goes back too.
    a.on_key(Stroke { name: "return".into(), shift: true, ..Default::default() });
    assert!(text(&frame(&mut a)).contains("Find · 4 of 5"));

    a.on_key(Stroke::key("escape"));
    let buf = frame(&mut a);
    assert!(!text(&buf).contains("shift+enter previous") && text(&buf).contains("Claude Sonnet"));
    // The prompt comes back with its draft and the keyboard.
    assert_eq!(a.editor.text, "draft");
    assert!(a.prompt_active());
    assert!(painted(&a, &buf).is_empty());

    // Matches count what markdown shows: not the fence's language, and across concealed markers.
    let search = |a: &mut App, q: &str| {
        a.editor.clear();
        open(a);
        typ(a, q);
    };
    search(&mut a, "typescript");
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 1 of 1"), "{}", text(&buf));
    assert_eq!(current_line(&a, &buf), ["We use typescript, foobar."]);
    // A code block streamed in after the current match while Find is open is counted and painted.
    a.on_event(Event {
        id: "evt_find_stream".into(),
        created: 100,
        kind: "session.text.delta".into(),
        data: json!({ "sessionID": SID, "assistantMessageID": "message-01a", "ordinal": 0, "delta": "\n\n```sh\necho typescript\n```" }),
        ..Default::default()
    });
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 1 of 2"), "{}", text(&buf));
    assert_eq!(painted(&a, &buf).iter().filter(|(s, _, _)| s == "typescript").count(), 2);
    a.on_key(Stroke::key("escape"));
    // A folded summary counts what it would show, and opens only while it holds the current match.
    search(&mut a, "foobar");
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 1 of 2") && text(&buf).contains("+ Compaction · 1 match"), "{}", text(&buf));
    assert_eq!(current_line(&a, &buf), ["We use typescript, foobar."]);
    a.on_key(Stroke::key("return"));
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 2 of 2") && text(&buf).contains("− Compaction ─"), "{}", text(&buf));
    assert_eq!(painted(&a, &buf).iter().filter(|(s, _, _)| s == "foobar").count(), 2);
    a.on_key(Stroke::key("return"));
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 1 of 2") && text(&buf).contains("+ Compaction · 1 match"), "{}", text(&buf));
    a.on_key(Stroke::key("escape"));
    search(&mut a, "haystack");
    let buf = frame(&mut a);
    assert!(text(&buf).contains("Find · 1 of 1"));
    assert_eq!(current_line(&a, &buf), ["The haystack was summarized, foobar."]);
    // A query with no match says so; an empty one shows only the label.
    a.on_key(Stroke::key("escape"));
    search(&mut a, "zzz");
    assert!(text(&frame(&mut a)).contains("Find · No matches"));
    for _ in 0..3 {
        a.on_key(Stroke::key("backspace"));
    }
    let screen = text(&frame(&mut a));
    assert!(screen.contains("Find in session...") && !screen.contains("Find ·"));
}

/// Find is opt-in: without `experimental["session-find"]` there is no `/find` and `<leader>f` does nothing; with it
/// `/find` opens the bar like the keys, and `super+f` does too.
#[test]
fn is_gated_by_the_experiment() {
    let mut off = fixture(false);
    assert!(!off.commands().iter().any(|c| c.id == "session.find"));
    open(&mut off);
    assert!(off.find.is_none());
    assert!(!off.run_command("session.find", None));
    assert!(off.find.is_none());

    let mut on = fixture(true);
    let find = on.commands().into_iter().find(|c| c.id == "session.find").expect("session.find");
    assert_eq!((find.title.as_str(), find.slash), ("Find in session", Some("find")));
    assert!(on.run_command("session.find", None));
    assert!(on.find.is_some());
    on.on_key(Stroke::key("escape"));
    assert!(on.find.is_none());
    on.on_key(Stroke { name: "f".into(), super_: true, ..Default::default() });
    assert!(on.find.is_some());
    // Typing goes to the bar, not the prompt underneath.
    typ(&mut on, "abc");
    assert_eq!((on.find.as_ref().unwrap().query.as_str(), on.editor.text.as_str()), ("abc", ""));
    // So does a paste, without its newlines.
    on.paste("d\ne");
    assert_eq!((on.find.as_ref().unwrap().query.as_str(), on.editor.text.as_str()), ("abcde", ""));
    // Without a session there is nothing to search.
    let mut home = app_with(json!({ "tabs": { "mode": "off" }, "experimental": { "session-find": true } }));
    assert!(!home.commands().iter().any(|c| c.id == "session.find"));
    assert!(!home.run_command("session.find", None));
}

/// A permission, form or composer replaces the prompt, so it closes Find; so does leaving the session.
#[test]
fn closes_when_the_prompt_goes_away() {
    let mut a = fixture(true);
    a.run_command("session.find", None);
    typ(&mut a, "needle");
    frame(&mut a);
    a.store.permissions.insert(SID.into(), vec![serde_json::from_value(json!({ "id": "per_1", "sessionID": SID, "action": "bash", "resources": ["ls"], "metadata": {}, "save": [] })).unwrap()]);
    let buf = frame(&mut a);
    assert!(a.find.is_none());
    // (The permission's selected button shares the current match's colours.)
    assert!(!painted(&a, &buf).iter().any(|(s, _, _)| s.to_lowercase() == "needle"), "{}", text(&buf));
    assert!(!a.run_command("session.find", None));
    a.store.permissions.clear();
    assert!(a.run_command("session.find", None));
    a.navigate(Route::Home);
    assert!(a.find.is_none());
}

/// The bar's shape: the query row, the counter where the agent and model go, the cap and the keys flush right
/// (only `esc close` below 50 columns).
#[test]
fn draws_the_bar_in_the_prompts_shape() {
    let mut a = fixture(true);
    a.run_command("session.find", None);
    typ(&mut a, "needle");
    let screen = text(&frame(&mut a));
    let rows: Vec<&str> = screen.lines().collect();
    let n = rows.len();
    assert_eq!(rows[n - 6].trim_end(), "  ┃");
    assert_eq!(rows[n - 5].trim_end(), "  ┃  needle");
    assert_eq!(rows[n - 4].trim_end(), "  ┃");
    assert_eq!(rows[n - 3].trim_end(), "  ┃  Find · 1 of 5");
    assert!(rows[n - 2].starts_with("  ╹▀▀▀"));
    assert!(rows[n - 1].ends_with("enter next  shift+enter previous  esc close"));
    assert_eq!(rows[n - 1].len(), 98);
    // Narrow, the footer row keeps its place above the bottom margin the prompt has there too.
    render(&mut a, 48, 20);
    let narrow = render(&mut a, 48, 20);
    let keys = &narrow[narrow.len() - 2];
    assert!(keys.ends_with("esc close") && !keys.contains("enter next"), "{narrow:?}");
}

/// `centerFind` through `alignMessage`: a transcript shorter than the window gets navigation slack below it, so the
/// match stays where it is and "Jump to latest" shows, also after Find closes (as the 2.4.5 binary does in a pty).
#[test]
fn a_short_transcript_gets_navigation_slack() {
    let mut a = fixture(true);
    a.store.messages.get_mut(SID).unwrap().truncate(2);
    let screen = text(&frame(&mut a));
    assert!(!screen.contains("Jump to latest"), "{screen}");
    a.run_command("session.find", None);
    typ(&mut a, "needle");
    let screen = text(&frame(&mut a));
    assert!(screen.contains("Find · 1 of 4") && screen.contains("Jump to latest ↓"), "{screen}");
    let rows: Vec<&str> = screen.lines().collect();
    assert_eq!(rows[2].trim(), "┃  Where is the needle?", "{screen}");
    a.on_key(Stroke::key("escape"));
    assert!(text(&frame(&mut a)).contains("Jump to latest ↓"));
}

/// `alignMessage` sets `navigationMessage`, which `isAwayFromBottom` counts on its own: a match at the very bottom of a
/// long transcript needs no scroll and no slack, yet "Jump to latest" shows (as the 2.6.4 binary does in a pty), also
/// after Find closes and after the wheel; a scroll key (`moveTranscript`) or the jump itself ends it.
#[test]
fn a_match_at_the_very_bottom_shows_jump_to_latest() {
    let mut a = fixture(true);
    let screen = text(&frame(&mut a));
    assert!(screen.contains("Last needle here") && !screen.contains("Jump to latest"), "{screen}");
    a.run_command("session.find", None);
    typ(&mut a, "last needle");
    let screen = text(&frame(&mut a));
    assert!(screen.contains("Find · 1 of 1") && screen.contains("Jump to latest ↓"), "{screen}");
    let view = a.views.get(SID).unwrap();
    assert_eq!((view.scroll_from_bottom, view.nav_slack), (0, 0), "the match was already in view at the bottom");
    a.on_key(Stroke::key("escape"));
    assert!(text(&frame(&mut a)).contains("Jump to latest ↓"));
    a.wheel_scroll(false);
    assert!(text(&frame(&mut a)).contains("Jump to latest ↓"), "the wheel at the bottom leaves it");
    a.scroll(false, 1);
    assert!(!text(&frame(&mut a)).contains("Jump to latest"), "a scroll key ends it");
    // Again, ended by the jump.
    a.run_command("session.find", None);
    typ(&mut a, "last needle");
    assert!(text(&frame(&mut a)).contains("Jump to latest ↓"));
    a.on_key(Stroke::key("escape"));
    a.on_click(Click::JumpBottom);
    assert!(!text(&frame(&mut a)).contains("Jump to latest"), "the jump ends it");
}
