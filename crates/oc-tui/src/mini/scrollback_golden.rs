//! Golden tests: scrollback commits (rows and per-cell styles) captured from upstream's
//! `RunScrollbackStream` (`testdata/scrollback.json`): on OpenTUI 0.7.0 (2.2.2), and the Markdown cases (`md*`,
//! `stream-md`, `quiet-full*`, `task-*`, `r9-*`) on OpenTUI 0.9.4 (2.4.1, `scripts/mini_scrollback_golden.test.ts`);
//! `stream-md`, `quiet-full-reasoning-first` and `r9-reasoning-w60` again on 2.6.7 (OpenTUI 0.9.18, `OCD_GEN_EACH=1`),
//! where an entry after a pending spacer starts on a new line (#74381).
//! Each case replays the same `StreamCommit`s and compares every commit snapshot.

use super::super::cell::{Color, Glyph, Intent};
use super::super::theme::{self, RunTheme};
use super::super::types::StreamCommit;
use super::*;
use crate::theme::Mode;
use serde_json::Value;

struct TestSink {
    width: usize,
    tail: usize,
    commits: Vec<Commit>,
}

impl Sink for TestSink {
    fn width(&self) -> usize {
        self.width
    }
    fn tail_column(&self) -> usize {
        self.tail
    }
    fn commit(&mut self, c: Commit) {
        self.tail = tail_after_commit(&c, self.tail, self.width);
        self.commits.push(c);
    }
}

fn color(c: Color) -> String {
    let hex = format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b);
    match c.intent {
        Intent::Indexed(slot) => format!("i{slot}"),
        Intent::Default => {
            if c.a == 255 {
                format!("d{hex}")
            } else {
                format!("d{hex}:{}", c.a)
            }
        }
        Intent::Rgb => {
            if c.a == 255 {
                hex
            } else {
                format!("{hex}:{}", c.a)
            }
        }
    }
}

fn styles(buf: &Buffer) -> Vec<Vec<String>> {
    (0..buf.height)
        .map(|y| {
            let key = |x: u16| {
                let cell = buf.get(x, y);
                if cell.glyph == Glyph::Empty { "-".to_string() } else { format!("{}/{}/{}", color(cell.fg), color(cell.bg), cell.attrs) }
            };
            let mut runs = Vec::new();
            let mut last = key(0);
            let mut start = 0;
            for x in 1..buf.width {
                let k = key(x);
                if k != last {
                    runs.push(format!("{start}-{x}:{last}"));
                    last = k;
                    start = x;
                }
            }
            runs.push(format!("{start}-{}:{last}", buf.width));
            runs
        })
        .collect()
}

fn dump(c: &Commit) -> Value {
    serde_json::json!({
        "rows": (0..c.buf.height).map(|y| c.buf.row_text(y)).collect::<Vec<_>>(),
        "styles": styles(&c.buf),
        "startOnNewLine": c.start_on_new_line,
        "trailingNewline": c.trailing_newline,
    })
}

fn expected(c: &Value) -> Value {
    serde_json::json!({
        "rows": c["rows"],
        "styles": c["styles"],
        "startOnNewLine": c["startOnNewLine"],
        "trailingNewline": c["trailingNewline"],
    })
}

fn resolved() -> RunTheme {
    let doc: Value = serde_json::from_str(crate::theme::OPENCODE_CLASSIC).unwrap();
    let t = crate::theme::resolve::resolve_document(&doc, Mode::Dark).unwrap();
    theme::resolve(&t, None, false)
}

fn run(case: &Value) -> Vec<Value> {
    let width = case["width"].as_u64().unwrap() as usize;
    let theme = if case["mono"].as_bool().unwrap() {
        theme::mono_theme(Mode::Dark)
    } else if case["theme"] == "fallback" {
        theme::fallback(Mode::Dark)
    } else {
        resolved()
    };
    let mut sink = TestSink { width, tail: 0, commits: Vec::new() };
    let mut stream = ScrollbackStream::new(theme, case["wrote"].as_bool().unwrap(), case["mono"].as_bool().unwrap(), case["shellOutput"].as_bool().unwrap(), false);
    for step in case["steps"].as_array().unwrap() {
        if let Some(c) = step.get("commit") {
            stream.append(&mut sink, StreamCommit::from_value(c));
        }
        if step.get("complete").is_some() {
            stream.complete(&mut sink, false);
        }
        if let Some(s) = step.get("summary") {
            stream.write_turn_summary(&mut sink, s["agent"].as_str().unwrap(), s["model"].as_str().unwrap(), s["duration"].as_str().unwrap());
        }
    }
    sink.commits.iter().map(dump).collect()
}

#[test]
fn matches_upstream_scrollback_commits() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("testdata/scrollback.json")).unwrap();
    let only = std::env::var("MINI_GOLDEN").ok();
    let mut failed = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        if only.as_deref().is_some_and(|o| !name.contains(o)) {
            continue;
        }
        let got = run(case);
        let want: Vec<Value> = case["commits"].as_array().unwrap().iter().map(expected).collect();
        if got != want {
            if only.is_some() {
                eprintln!("== {name}\n-- want\n{}\n-- got\n{}", serde_json::to_string_pretty(&want).unwrap(), serde_json::to_string_pretty(&got).unwrap());
            }
            failed.push(name.to_string());
        }
    }
    assert!(failed.is_empty(), "{} of {} cases differ: {failed:?}", failed.len(), cases.len());
}

/// `terminalText(commits, width)`: the commits written to a 16-row terminal as the split footer writes them (a
/// commit that starts on a new line breaks an open one; rows end their lines; the last row only with a trailing
/// newline), then `!` on the line `complete(false)` left open, read back from the screen with its rows trimmed.
fn terminal_text(commits: Vec<StreamCommit>, width: usize) -> String {
    let mut sink = TestSink { width, tail: 0, commits: Vec::new() };
    let mut stream = ScrollbackStream::new(theme::fallback(Mode::Dark), false, false, false, false);
    for c in commits {
        stream.append(&mut sink, c);
    }
    stream.complete(&mut sink, false);
    let mut bytes = String::new();
    let mut tail = 0;
    for c in &sink.commits {
        if c.start_on_new_line && tail > 0 {
            bytes.push_str("\r\n");
        }
        let widths = row_widths(&c.buf, c.row_columns);
        for (y, w) in widths.iter().enumerate() {
            let row: String = c.buf.row_text(y as u16).chars().take(*w).collect();
            bytes.push_str(&row);
            if y + 1 < widths.len() || c.trailing_newline {
                bytes.push_str("\r\n");
            }
        }
        tail = tail_after_commit(c, tail, width);
    }
    bytes.push('!');
    let mut vt = vt100::Parser::new(16, width as u16, 0);
    vt.process(bytes.as_bytes());
    vt.screen().rows(0, width as u16).map(|r| r.trim_end().to_string()).collect::<Vec<_>>().join("\n")
}

fn user(text: &str) -> StreamCommit {
    use crate::mini::types::{EntryKind, Phase, Source};
    StreamCommit { kind: EntryKind::User, text: text.into(), phase: Phase::Start, source: Source::System, ..Default::default() }
}

fn assistant(text: &str) -> StreamCommit {
    use crate::mini::types::{EntryKind, Phase, Source};
    StreamCommit { kind: EntryKind::Assistant, text: text.into(), phase: Phase::Progress, source: Source::Assistant, message_id: Some("msg-1".into()), part_id: Some("part-1".into()), ..Default::default() }
}

// scrollback.surface.test.ts (2.6.7, #74381): "a reply after a prompt row gets the full width for its first line
// (#73914)".
#[test]
fn a_reply_after_a_prompt_row_gets_the_full_width_for_its_first_line() {
    let words = "one two three four five six seven eight nine ten eleven twelve thirteen";
    let text = terminal_text(vec![user("a prompt that fills most of the row"), assistant(words)], 60);
    // Wrapped as a continuation of the prompt row, the first line would break after about 20 columns.
    assert!(text.contains("one two three four five six seven eight nine ten eleven"), "{text}");
}

// scrollback.surface.test.ts (2.6.7, #74381): "text streamed in several commits keeps each row on its own line
// (#73916)".
#[test]
fn text_streamed_in_several_commits_keeps_each_row_on_its_own_line() {
    use crate::mini::types::{EntryKind, Phase, Source, ToolStateKind};
    let shell = StreamCommit { kind: EntryKind::Tool, source: Source::Tool, part_id: Some("shell:sh_1".into()), tool: Some("shell".into()), shell: Some("x".into()), ..Default::default() };
    let text = terminal_text(
        vec![
            StreamCommit { phase: Phase::Start, ..shell.clone() },
            StreamCommit { text: "hi\nthere\n".into(), phase: Phase::Progress, tool_state: Some(ToolStateKind::Running), ..shell.clone() },
            StreamCommit {
                text: "Shell exited with code 3".into(),
                phase: Phase::Final,
                tool_state: Some(ToolStateKind::Error),
                tool_error: Some("Shell exited with code 3".into()),
                ..shell
            },
        ],
        60,
    );
    assert!(text.contains("hi\nthere\n"), "{text}");
    assert!(!text.contains("hithere"), "{text}");
}
