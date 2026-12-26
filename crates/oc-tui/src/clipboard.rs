//! Clipboard: host tools (pbcopy / wl-copy / xclip / xsel / clip.exe) plus OSC 52 (spec §7.6).

use base64::Engine;
use std::io::Write;
use std::process::{Command, Stdio};

/// A selection a write goes to (OpenTUI's `ClipboardSelection`): the clipboard, or the primary selection that
/// middle-click pastes (2.6.7, #32370).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Clipboard,
    Primary,
}

impl Selection {
    /// The OSC 52 target (`ClipboardTarget`): `c` for the clipboard, `p` for the primary selection.
    fn osc52_target(self) -> char {
        match self {
            Selection::Clipboard => 'c',
            Selection::Primary => 'p',
        }
    }
}

/// OSC 52 sequence writing `text` to the system clipboard.
pub fn osc52(text: &str) -> String {
    osc52_for(text, Selection::Clipboard, std::env::var_os("TMUX").is_some())
}

/// tmux needs passthrough wrapping: `ESC P tmux;` + the sequence with every ESC doubled + `ESC \`.
fn osc52_for(text: &str, selection: Selection, tmux: bool) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let seq = format!("\x1b]52;{};{b64}\x07", selection.osc52_target());
    if tmux { format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b")) } else { seq }
}

fn host_writers(selection: Selection) -> Vec<(&'static str, Vec<&'static str>)> {
    if cfg!(target_os = "macos") || cfg!(windows) {
        // No primary selection outside X11 and Wayland.
        return match selection {
            Selection::Clipboard if cfg!(windows) => vec![("clip", vec![])],
            Selection::Clipboard => vec![("pbcopy", vec![])],
            Selection::Primary => vec![],
        };
    }
    let mut v = Vec::new();
    let primary = selection == Selection::Primary;
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        v.push(("wl-copy", if primary { vec!["--primary"] } else { vec![] }));
    }
    v.push(("xclip", vec!["-selection", if primary { "primary" } else { "clipboard" }]));
    v.push(("xsel", vec![if primary { "--primary" } else { "--clipboard" }, "--input"]));
    v
}

fn host_readers() -> Vec<(&'static str, Vec<&'static str>)> {
    if cfg!(target_os = "macos") {
        vec![("pbpaste", vec![])]
    } else if cfg!(windows) {
        vec![("powershell", vec!["-NoProfile", "-Command", "Get-Clipboard"])]
    } else {
        let mut v = Vec::new();
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            v.push(("wl-paste", vec!["--no-newline"]));
        }
        v.push(("xclip", vec!["-selection", "clipboard", "-o"]));
        v.push(("xsel", vec!["--clipboard", "--output"]));
        v
    }
}

#[cfg(test)]
thread_local! {
    /// Tests never touch the host clipboard; the last write that reached the clipboard is recorded here instead.
    pub static TEST_CLIPBOARD: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// Every write a test made, in order, with its selection.
    pub static TEST_WRITES: std::cell::RefCell<Vec<(String, Selection)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Selections whose writes fail in tests.
    pub static TEST_FAIL: std::cell::RefCell<Vec<Selection>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Write to the host clipboard (if a tool exists) and the terminal (OSC 52).
/// Success means either the host write succeeded or the terminal write was attempted.
pub fn write(text: &str) -> bool {
    write_to(text, &[Selection::Clipboard])
}

/// `write(text, selections)` (2.6.7): write every selection; only the first decides whether the write succeeded,
/// and a failed later one is ignored. With no selection there is nothing to write, which is no failure. Each
/// selection's OSC 52 sequence goes out at once; the host tools for the later selections run on a thread of their
/// own, so a second selection doesn't hold up the caller (the UI thread) with another blocking spawn.
pub fn write_to(text: &str, selections: &[Selection]) -> bool {
    let text: String = text.chars().filter(|c| *c != '\0').collect();
    let Some((&first, rest)) = selections.split_first() else { return true };
    #[cfg(test)]
    {
        let mut ok = true;
        for (i, &selection) in selections.iter().enumerate() {
            TEST_WRITES.with(|w| w.borrow_mut().push((text.clone(), selection)));
            let failed = TEST_FAIL.with(|f| f.borrow().contains(&selection));
            if selection == Selection::Clipboard && !failed {
                TEST_CLIPBOARD.with(|c| *c.borrow_mut() = Some(text.clone()));
            }
            if i == 0 {
                ok = !failed;
            }
        }
        let _ = (first, rest);
        return ok;
    }
    #[cfg_attr(test, allow(unreachable_code))]
    let ok = write_host(&text, first);
    if !rest.is_empty() {
        let (text, rest) = (text.clone(), rest.to_vec());
        let _ = std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            for selection in rest {
                write_host(&text, selection);
            }
        });
    }
    let mut out = std::io::stdout();
    let tmux = std::env::var_os("TMUX").is_some();
    for &selection in selections {
        let _ = out.write_all(osc52_for(&text, selection, tmux).as_bytes());
    }
    let _ = out.flush();
    // The terminal write is always attempted, so the first selection succeeds whatever its host tools did.
    ok || true
}

/// The first host tool for `selection` that takes the text.
fn write_host(text: &str, selection: Selection) -> bool {
    for (cmd, args) in host_writers(selection) {
        if let Ok(mut child) = Command::new(cmd).args(&args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

/// Read clipboard text via host tools.
pub fn read_text() -> Option<String> {
    read_text_checked().ok().flatten()
}

/// The error of a clipboard read with no reader on this system (2.2.7's `unsupported` read status).
pub const READ_UNSUPPORTED: &str = "Clipboard read is not supported on this system";

/// Read clipboard text via host tools; `Err` when no reader tool could be started at all (OpenTUI's `unsupported`).
pub fn read_text_checked() -> Result<Option<String>, &'static str> {
    #[cfg(test)]
    if let Some(r) = TEST_READ.with(|c| c.borrow().clone()) {
        return r;
    }
    let mut supported = false;
    for (cmd, args) in host_readers() {
        let Ok(out) = Command::new(cmd).args(&args).stderr(Stdio::null()).output() else { continue };
        supported = true;
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).to_string();
            if !s.is_empty() {
                return Ok(Some(s));
            }
        }
    }
    if supported { Ok(None) } else { Err(READ_UNSUPPORTED) }
}

#[cfg(test)]
thread_local! {
    /// Tests set the outcome of clipboard reads here instead of running host tools.
    pub static TEST_READ: std::cell::RefCell<Option<Result<Option<String>, &'static str>>> = const { std::cell::RefCell::new(None) };
}

/// Read a PNG image from the clipboard as base64.
pub fn read_png() -> Option<String> {
    #[cfg(test)]
    if TEST_READ.with(|c| c.borrow().is_some()) {
        return None;
    }
    let attempts: Vec<(&str, Vec<&str>)> = if cfg!(target_os = "macos") {
        vec![]
    } else {
        vec![("wl-paste", vec!["--type", "image/png"]), ("xclip", vec!["-selection", "clipboard", "-t", "image/png", "-o"])]
    };
    for (cmd, args) in attempts {
        if let Ok(out) = Command::new(cmd).args(&args).stderr(Stdio::null()).output()
            && out.status.success()
            && out.stdout.starts_with(&[0x89, b'P', b'N', b'G'])
        {
            return Some(base64::engine::general_purpose::STANDARD.encode(&out.stdout));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::Selection::{Clipboard, Primary};

    #[test]
    fn osc() {
        assert_eq!(super::osc52_for("hi", Clipboard, false), "\x1b]52;c;aGk=\x07");
        assert_eq!(super::osc52_for("hi", Clipboard, true), "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");
        // OpenTUI's `ClipboardTarget.Primary`.
        assert_eq!(super::osc52_for("hi", Primary, false), "\x1b]52;p;aGk=\x07");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn primary_host_tools() {
        let tools = super::host_writers(Primary);
        assert!(tools.contains(&("xclip", vec!["-selection", "primary"])));
        assert!(tools.contains(&("xsel", vec!["--primary", "--input"])));
        let tools = super::host_writers(Clipboard);
        assert!(tools.contains(&("xclip", vec!["-selection", "clipboard"])));
        assert!(tools.contains(&("xsel", vec!["--clipboard", "--input"])));
    }

    fn reset() {
        super::TEST_WRITES.with(|w| w.borrow_mut().clear());
        super::TEST_FAIL.with(|f| f.borrow_mut().clear());
        super::TEST_CLIPBOARD.with(|c| *c.borrow_mut() = None);
    }

    // clipboard.test.ts (2.6.7): "the first selection decides the write" and "only rejects when the first selection
    // rejects": every selection is written; a later one failing is ignored.
    #[test]
    fn the_first_selection_decides_the_write() {
        let cases: [(&[super::Selection], super::Selection, bool); 5] = [
            (&[Clipboard], Primary, true),
            (&[Clipboard, Primary], Primary, true),
            (&[Clipboard, Primary], Clipboard, false),
            (&[Primary], Clipboard, true),
            (&[Primary], Primary, false),
        ];
        for (selections, failed, ok) in cases {
            reset();
            super::TEST_FAIL.with(|f| f.borrow_mut().push(failed));
            assert_eq!(super::write_to("te\0xt", selections), ok, "{selections:?} with {failed:?} failing");
            let writes = super::TEST_WRITES.with(|w| w.borrow().clone());
            assert_eq!(writes, selections.iter().map(|s| ("text".to_string(), *s)).collect::<Vec<_>>());
        }
        reset();
        assert!(super::write("plain"));
        assert_eq!(super::TEST_WRITES.with(|w| w.borrow().clone()), [("plain".to_string(), Clipboard)]);
        reset();
        assert!(super::write_to("nothing", &[]));
        assert!(super::TEST_WRITES.with(|w| w.borrow().is_empty()));
    }
}
