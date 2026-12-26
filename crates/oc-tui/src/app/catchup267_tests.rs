//! The 2.6.7 catch-up of the terminal UI: `terminal.copy` gains `primary` and `both` (#32370, #75019), with `both`
//! the default on Linux.

use super::tests::{app, render};
use crate::clipboard::Selection::{Clipboard, Primary};
use crate::keymap::Stroke;
use serde_json::json;

fn reset_clipboard() {
    crate::clipboard::TEST_WRITES.with(|w| w.borrow_mut().clear());
    crate::clipboard::TEST_FAIL.with(|f| f.borrow_mut().clear());
    crate::clipboard::TEST_CLIPBOARD.with(|c| *c.borrow_mut() = None);
}

fn writes() -> Vec<(String, crate::clipboard::Selection)> {
    crate::clipboard::TEST_WRITES.with(|w| w.borrow().clone())
}

// config-v2.test.tsx (2.6.7): "validates terminal copy behavior": four values, the platform default, and the Settings
// row listing them with that default.
#[test]
fn terminal_copy_takes_four_values_with_a_platform_default() {
    for mode in ["manual", "select", "primary", "both"] {
        let config = crate::config::Config::from_value(json!({ "terminal": { "copy": mode } }));
        assert_eq!(config.copy_mode(), mode);
    }
    let expected = if cfg!(windows) {
        "manual"
    } else if cfg!(target_os = "linux") {
        "both"
    } else {
        "select"
    };
    assert_eq!(crate::config::Config::from_value(json!({})).copy_mode(), expected);
    let settings = super::commands::settings();
    let row = settings.iter().find(|s| s.2 == "terminal.copy").unwrap();
    assert_eq!(row.3, vec![json!("manual"), json!("select"), json!("primary"), json!("both")]);
    assert_eq!(row.5, json!(expected));
    assert_eq!(super::commands::setting_description("terminal.copy"), "Whether selecting text copies it");
    assert_eq!(super::commands::setting_keywords("terminal.copy"), "selection clipboard primary selection middle click");
}

// selection.test.ts (2.6.7): "copy-on-select release routes and reports a selection": `select` writes the clipboard,
// `primary` the primary selection, `both` the two (the clipboard first), `manual` nothing. A failure is reported only
// when the clipboard was written; a primary-only update is silent either way.
#[test]
fn a_drag_release_copies_to_the_selections_of_the_copy_mode() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let mk = |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
    let cases: [(&str, &[crate::clipboard::Selection], Option<&str>); 4] = [
        ("select", &[Clipboard], Some("Failed to copy to clipboard")),
        ("primary", &[Primary], None),
        ("both", &[Clipboard, Primary], Some("Failed to copy to clipboard")),
        ("manual", &[], None),
    ];
    for fail in [false, true] {
        for (mode, selections, failure) in cases {
            let mut a = app();
            a.config = crate::config::Config::from_value(json!({ "tabs": { "mode": "off" }, "animations": false, "terminal": { "copy": mode } }));
            let lines = render(&mut a, 100, 30);
            let (row, line) = lines.iter().enumerate().find(|(_, l)| l.contains("ctrl+p commands")).map(|(i, l)| (i as u16, l.clone())).unwrap();
            let col = line.find("ctrl+p").unwrap() as u16;
            reset_clipboard();
            if fail {
                crate::clipboard::TEST_FAIL.with(|f| f.borrow_mut().extend([Clipboard, Primary]));
            }
            a.toast = None;
            a.on_mouse(mk(MouseEventKind::Down(MouseButton::Left), col, row));
            a.on_mouse(mk(MouseEventKind::Drag(MouseButton::Left), col + 5, row));
            let _ = render(&mut a, 100, 30);
            a.on_mouse(mk(MouseEventKind::Up(MouseButton::Left), col + 5, row));
            let expected: Vec<_> = selections.iter().map(|s| ("ctrl+p".to_string(), *s)).collect();
            assert_eq!(writes(), expected, "{mode}");
            let toast = a.toast.as_ref().map(|t| t.message.clone());
            let wanted = match (fail, failure) {
                (true, f) => f.map(str::to_string),
                (false, Some(_)) => Some("Copied to clipboard".to_string()),
                (false, None) => None,
            };
            assert_eq!(toast, wanted, "{mode}, failing: {fail}");
            // The selection stays highlighted after a copy.
            assert!(a.selection.is_some(), "{mode}");
        }
    }
}

// app.tsx (2.6.7): with `primary`, a drag release only updates the primary selection, so right-click and Ctrl+C keep
// copying to the clipboard as in `manual`; with `both`, as with `select`, Ctrl+C just dismisses the selection.
// copy-session-id.test.tsx (2.6.7): an explicit copy (here the session ID) stays clipboard-only under `both`.
#[test]
fn primary_keeps_the_manual_clipboard_copies_and_explicit_copies_stay_on_the_clipboard() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let mk = |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
    let select = |a: &mut super::App| {
        let lines = render(a, 100, 30);
        let (row, line) = lines.iter().enumerate().find(|(_, l)| l.contains("ctrl+p commands")).map(|(i, l)| (i as u16, l.clone())).unwrap();
        let col = line.find("ctrl+p").unwrap() as u16;
        a.on_mouse(mk(MouseEventKind::Down(MouseButton::Left), col, row));
        a.on_mouse(mk(MouseEventKind::Drag(MouseButton::Left), col + 5, row));
        let _ = render(a, 100, 30);
        a.on_mouse(mk(MouseEventKind::Up(MouseButton::Left), col + 5, row));
        (col, row)
    };

    let mut a = app();
    a.config = crate::config::Config::from_value(json!({ "tabs": { "mode": "off" }, "animations": false, "terminal": { "copy": "primary" } }));
    reset_clipboard();
    let (col, row) = select(&mut a);
    assert_eq!(writes(), [("ctrl+p".to_string(), Primary)]);
    a.on_mouse(mk(MouseEventKind::Down(MouseButton::Right), col, row));
    assert_eq!(writes(), [("ctrl+p".to_string(), Primary), ("ctrl+p".to_string(), Clipboard)]);
    assert_eq!(a.toast.as_ref().map(|t| t.message.as_str()), Some("Copied to clipboard"));
    reset_clipboard();
    let _ = select(&mut a);
    a.on_key(Stroke::ctrl("c"));
    assert_eq!(writes(), [("ctrl+p".to_string(), Primary), ("ctrl+p".to_string(), Clipboard)]);

    let mut a = app();
    a.config = crate::config::Config::from_value(json!({ "tabs": { "mode": "off" }, "animations": false, "terminal": { "copy": "both" } }));
    reset_clipboard();
    let (col, row) = select(&mut a);
    assert_eq!(writes(), [("ctrl+p".to_string(), Clipboard), ("ctrl+p".to_string(), Primary)]);
    // Right-click doesn't copy again, and Ctrl+C dismisses the selection without copying.
    a.on_mouse(mk(MouseEventKind::Down(MouseButton::Right), col, row));
    assert_eq!(writes().len(), 2);
    a.on_key(Stroke::ctrl("c"));
    assert_eq!(writes().len(), 2);
    assert!(a.selection.is_none());

    reset_clipboard();
    a.copy("ses_copy_me", "Session ID copied to clipboard!");
    assert_eq!(writes(), [("ses_copy_me".to_string(), Clipboard)]);
}

// stream-v2.transport.test.ts (2.6.7, #74381): "renders a quiet reply once when settlement reads it before/after its
// live text": with tools hidden, live reply text waits for the turn to end before it renders. Settlement may read the
// finished reply before or after those live events arrive; either way it renders once.
#[test]
fn mini_renders_a_quiet_reply_once_whichever_comes_first() {
    use crate::api::types::Event;
    use crate::mini::transport::{Out, Transport};
    use crate::mini::types::EntryKind;
    let ev = |kind: &str, data: serde_json::Value| Event { id: format!("evt_{}", crate::util::id_body(false)), created: 0, kind: kind.into(), data, ..Default::default() };
    for order in ["before", "after"] {
        let mut t = Transport::new("ses_1", None, false, false, false);
        let mut rendered: Vec<String> = Vec::new();
        let mut collect = |t: &mut Transport| {
            for o in t.take() {
                if let Out::Commit(c) = o
                    && c.kind == EntryKind::Assistant
                {
                    rendered.push(c.text.clone());
                }
            }
            rendered.clone()
        };
        let live = [
            ev("session.text.delta", json!({ "sessionID": "ses_1", "assistantMessageID": "msg_assistant", "ordinal": 0, "delta": "Hi there" })),
            ev("session.text.ended", json!({ "sessionID": "ses_1", "assistantMessageID": "msg_assistant", "ordinal": 0, "text": "Hi there" })),
        ];
        if order == "after" {
            for e in &live {
                t.apply(e, None);
            }
        }
        t.render_message(&json!({ "id": "msg_prompt", "type": "user", "text": "hello", "time": { "created": 2 } }), true);
        t.render_message(
            &json!({ "id": "msg_assistant", "type": "assistant", "agent": "build", "model": { "providerID": "test", "id": "model" }, "content": [{ "type": "text", "text": "Hi there" }], "time": { "created": 3, "completed": 4 } }),
            true,
        );
        assert_eq!(collect(&mut t), ["Hi there"], "{order}");
        if order == "before" {
            for e in &live {
                t.apply(e, None);
            }
        }
        t.apply(&ev("session.execution.succeeded", json!({ "sessionID": "ses_1" })), None);
        assert_eq!(collect(&mut t), ["Hi there"], "{order}");
    }
}
