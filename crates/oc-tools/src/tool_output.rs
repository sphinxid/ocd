//! Generic output bounding (`core/src/tool-output.ts`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use oc_schema::ToolContent;
use serde_json::Value;

use crate::tool::ToolResult;

pub const MAX_LINES: usize = 2_000;
pub const MAX_BYTES: usize = 50 * 1024;
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const DIRECTORY: &str = "tool-output";

pub fn file_name() -> String {
    format!("tool_{}", oc_schema::id::create(false, None))
}

pub fn directory(data: &Path) -> PathBuf {
    data.join(DIRECTORY)
}

/// `ToolOutput.save`: writes bytes the model cannot receive inline to a retained file and returns its path.
pub fn save(data: &Path, bytes: &[u8], extension: &str) -> std::io::Result<PathBuf> {
    let dir = directory(data);
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("{}{extension}", file_name()));
    std::fs::write(&file, bytes)?;
    Ok(file)
}

/// `ToolOutput.truncate`. Applied by the session runner after every local tool execution. Output over the limits
/// keeps its start and its end, each up to half of both limits, around one note on what was cut and where the full
/// output is (2.6.0, #65524); the text parts become one, where the first was, and files keep their places. When the
/// full output can't be saved, the note says why and `outputPath` is left out.
pub fn truncate(result: ToolResult, max_lines: usize, max_bytes: usize, data: &Path) -> ToolResult {
    if result.metadata.as_ref().is_some_and(|m| m.contains_key("truncated")) {
        return result;
    }
    // A line break joins text parts unless the text before already ends in one.
    let mut text = String::new();
    for item in &result.content {
        let ToolContent::Text { text: part } = item else { continue };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(part);
    }
    let total_lines = count_lines(&text);
    if total_lines <= max_lines && text.len() <= max_bytes {
        let mut metadata = result.metadata.clone().unwrap_or_default();
        metadata.insert("truncated".into(), Value::Bool(false));
        return ToolResult { metadata: Some(metadata), ..result };
    }
    let saved = write(data, &text);
    let bytes = text.as_bytes();
    let ends = keep_ends(bytes, bytes, 0, bytes.len() as u64, max_bytes as u64, max_lines as u64);
    let shown = join_ends(
        String::from_utf8_lossy(ends.start).into_owned(),
        cut_note(&ends, Some(total_lines as u64), &saved.saved),
        String::from_utf8_lossy(ends.end).into_owned(),
    );
    // The text parts become one, where the first was; files keep their places.
    let first = result.content.iter().position(|item| matches!(item, ToolContent::Text { .. }));
    let content = match first {
        None => {
            let mut content = result.content.clone();
            content.push(ToolContent::Text { text: shown });
            content
        }
        Some(first) => result
            .content
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                ToolContent::Text { .. } if index == first => Some(ToolContent::Text { text: shown.clone() }),
                ToolContent::Text { .. } => None,
                other => Some(other.clone()),
            })
            .collect(),
    };
    let mut metadata = result.metadata.clone().unwrap_or_default();
    metadata.insert("truncated".into(), Value::Bool(true));
    if saved.failure.is_none() {
        metadata.insert("outputPath".into(), Value::String(saved.file.to_string_lossy().into_owned()));
    }
    ToolResult { output: result.output, content, metadata: Some(metadata) }
}

/// Where the full output of a cut result went (`write`): its file, why it couldn't be saved, and the note's words.
struct Saved {
    file: PathBuf,
    failure: Option<String>,
    saved: String,
}

fn write(data: &Path, text: &str) -> Saved {
    let dir = directory(data);
    let file = dir.join(file_name());
    let failure = match std::fs::create_dir_all(&dir) {
        Err(error) => Some(node_error(&error, "mkdir", &dir)),
        Ok(()) => std::fs::write(&file, text).err().map(|error| node_error(&error, "open", &file)),
    };
    if let Some(failure) = &failure {
        tracing::warn!(file = %file.display(), cause = %failure, "failed to save full tool output");
    }
    let saved = match &failure {
        None => format!("full output saved to {}", file.to_string_lossy()),
        Some(failure) => format!("full output could not be saved: {failure}"),
    };
    Saved { file, failure, saved }
}

/// The kept start, the cut note and the kept end, each without its final line break, a blank line apart.
pub(crate) fn join_ends(start: String, note: String, end: String) -> String {
    [start, note, end]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(|part| {
            let part = part.strip_suffix('\n').map_or(part.as_str(), |rest| rest.strip_suffix('\r').unwrap_or(rest));
            part.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// How many lines `text` has, not counting an empty one after a final line break.
fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let breaks = text.matches('\n').count();
    1 + breaks - usize::from(text.ends_with('\n'))
}

/// A UTF-8 character crossing a byte offset: where it starts, and where it ends (none for a valid prefix at a live
/// end of output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    pub start: usize,
    pub end: Option<usize>,
}

/// `ToolOutput.splitCharacter`: the character crossing `cut`, if a well-formed one does. A valid prefix at a live end
/// of output has no end yet.
pub fn split_character(bytes: &[u8], cut: usize, running: bool) -> Option<Split> {
    for start in (cut.saturating_sub(3)..cut).rev() {
        let lead = bytes[start];
        if lead & 0xc0 == 0x80 {
            continue;
        }
        if !(0xc2..=0xf4).contains(&lead) {
            return None;
        }
        let end = start + if lead < 0xe0 { 2 } else if lead < 0xf0 { 3 } else { 4 };
        if end <= cut {
            return None;
        }
        if end <= bytes.len() {
            return std::str::from_utf8(&bytes[start..end]).is_ok().then_some(Split { start, end: Some(end) });
        }
        // A valid prefix of a character: what a streaming decoder holds back without a replacement.
        let prefix = &bytes[start..];
        let valid = match std::str::from_utf8(prefix) {
            Ok(_) => true,
            Err(error) => error.valid_up_to() == 0 && error.error_len().is_none(),
        };
        return (running && valid).then_some(Split { start, end: None });
    }
    None
}

/// `ToolOutput.formatSize`: bytes under 1 KB, whole KB, or MB with one decimal (JS `toFixed(1)`, which rounds ties
/// up).
pub fn format_size(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return if bytes == 1 { "1 byte".into() } else { format!("{bytes} bytes") };
    }
    if kb > 1024.0 {
        let mb = kb / 1024.0;
        // Rust rounds an exact tie (x.x5, only exact for quarters) to even, toFixed upwards; other values round alike.
        let tie = (mb * 4.0).fract() == 0.0 && (mb * 2.0).fract() != 0.0;
        if tie { format!("{:.1} MB", (mb * 10.0).ceil() / 10.0) } else { format!("{mb:.1} MB") }
    } else {
        format!("{} KB", (kb + 0.5).floor())
    }
}

/// `ToolOutput.newlinesIn`.
pub fn newlines_in(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|b| **b == b'\n').count() as u64
}

/// The kept ends of an output too long for the limits (`keepEnds`).
pub struct Ends<'a> {
    pub start: &'a [u8],
    pub end: &'a [u8],
    /// Whether the end starts inside a line, part of which was cut.
    pub end_cuts_line: bool,
    /// The bytes cut between them.
    pub cut: u64,
}

/// `ToolOutput.keepEnds`: the start and end of an output too long for the limits, each up to half of both. `head`
/// holds its first bytes and `tail` its last ones from `tail_from`.
pub fn keep_ends<'a>(head: &'a [u8], tail: &'a [u8], tail_from: u64, size: u64, max_bytes: u64, max_lines: u64) -> Ends<'a> {
    let head_size = size.min(max_bytes.div_ceil(2));
    let tail_start = size.saturating_sub(max_bytes / 2);
    let start = &head[..start_end(head, head_size as usize, max_lines.div_ceil(2), head_size == size, tail_start as usize)];
    let from = end_start(tail, tail_start.saturating_sub(tail_from) as usize, max_lines / 2);
    let end = &tail[from..];
    let end_cuts_line = !end.is_empty() && tail_from + from as u64 > 0 && (from == 0 || tail[from - 1] != b'\n');
    Ends { start, end, end_cuts_line, cut: size.saturating_sub((start.len() + end.len()) as u64) }
}

/// `ToolOutput.cutNote`: "[lines 1001-2000 of 3000 cut (10 KB); …]", "part of …" when a cut falls inside a line, or
/// only the size when the line count is unknown. `saved` says where the full output is.
pub fn cut_note(ends: &Ends<'_>, total: Option<u64>, saved: &str) -> String {
    let size = format_size(ends.cut);
    let Some(total) = total else { return format!("[{size} cut; {saved}]") };
    let first = newlines_in(ends.start) as i64 + 1;
    let end_lines = newlines_in(ends.end) as i64 + i64::from(!ends.end.is_empty() && ends.end.last() != Some(&b'\n'));
    let last = total as i64 - end_lines + i64::from(ends.end_cuts_line);
    let partly = (!ends.start.is_empty() && ends.start.last() != Some(&b'\n')) || ends.end_cuts_line;
    let range = if first == last { format!("line {first}") } else { format!("lines {first}-{last}") };
    format!("[{}{range} of {total} cut ({size}); {saved}]", if partly { "part of " } else { "" })
}

/// `startEnd`: where the kept start of an output ends: after its first `count` lines, within `limit` bytes of `bytes`.
/// A longer start ends after a line break, or a whole character when that would drop more than half of it.
/// `tail_start` is where the kept end can start, so a line break just past the limit can join the start without
/// overlapping it.
fn start_end(bytes: &[u8], limit: usize, count: u64, whole: bool, tail_start: usize) -> usize {
    let bound = limit.min(bytes.len());
    if bound == 0 {
        return 0;
    }
    let mut end = 0;
    for _ in 0..count {
        let next = bytes.get(end..).and_then(|rest| rest.iter().position(|b| *b == b'\n')).map(|index| end + index);
        match next {
            Some(next) if next < bound => end = next + 1,
            _ => {
                if whole {
                    return bound;
                }
                if bytes.get(bound) == Some(&b'\n') && bound + 1 < tail_start {
                    return bound + 1;
                }
                let line_end = bytes[..bound].iter().rposition(|b| *b == b'\n').map_or(0, |index| index + 1);
                if line_end as f64 > bound as f64 / 2.0 {
                    return line_end;
                }
                if bytes[bound - 1] == b'\r' && bytes.get(bound) == Some(&b'\n') {
                    return bound - 1;
                }
                return split_character(bytes, bound, false).map_or(bound, |split| split.start);
            }
        }
    }
    end
}

/// `endStart`: where the kept end of an output starts, at `from` or later in `bytes`: before its last `count` lines. A
/// longer end starts after a line break, or a whole character when that would drop more than half of it.
fn end_start(bytes: &[u8], from: usize, count: u64) -> usize {
    let min_from = from.min(bytes.len());
    if count == 0 || min_from >= bytes.len() {
        return bytes.len();
    }
    let mut start = bytes.len() as i64 - i64::from(bytes.last() == Some(&b'\n'));
    for _ in 0..count {
        let previous = if start > 0 { bytes[..start as usize].iter().rposition(|b| *b == b'\n').map_or(-1, |i| i as i64) } else { -1 };
        if previous < min_from as i64 - 1 {
            if min_from == 0 || bytes[min_from - 1] == b'\n' {
                return min_from;
            }
            if let Some(index) = bytes[min_from..].iter().position(|b| *b == b'\n') {
                let line_start = min_from + index + 1;
                if line_start < bytes.len() && ((line_start - min_from) as f64) < (bytes.len() - min_from) as f64 / 2.0 {
                    return line_start;
                }
            }
            return split_character(bytes, min_from, false).and_then(|split| split.end).unwrap_or(min_from);
        }
        start = previous;
    }
    (start + 1) as usize
}

/// Node's text for a failed `fs` call: `<CODE>: <description>, <syscall> '<path>'`.
fn node_error(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    #[cfg(unix)]
    let known = match error.raw_os_error() {
        Some(libc::EEXIST) => Some(("EEXIST", "file already exists")),
        Some(libc::ENOTDIR) => Some(("ENOTDIR", "not a directory")),
        Some(libc::ENOENT) => Some(("ENOENT", "no such file or directory")),
        Some(libc::EACCES) => Some(("EACCES", "permission denied")),
        Some(libc::EPERM) => Some(("EPERM", "operation not permitted")),
        Some(libc::ENOSPC) => Some(("ENOSPC", "no space left on device")),
        Some(libc::EDQUOT) => Some(("EDQUOT", "disk quota exceeded")),
        Some(libc::EROFS) => Some(("EROFS", "read-only file system")),
        Some(libc::EISDIR) => Some(("EISDIR", "illegal operation on a directory")),
        Some(libc::ENAMETOOLONG) => Some(("ENAMETOOLONG", "name too long")),
        Some(libc::EMFILE) => Some(("EMFILE", "too many open files")),
        _ => None,
    };
    #[cfg(not(unix))]
    let known: Option<(&str, &str)> = None;
    let (code, description) = known.unwrap_or(match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EPERM", "operation not permitted"),
        std::io::ErrorKind::AlreadyExists => ("EEXIST", "file already exists"),
        _ => ("EIO", "i/o error"),
    });
    format!("{code}: {description}, {syscall} '{}'", path.display())
}

/// `FileRetention.cleanup` over files matching `pattern`.
pub fn retention_cleanup(files: &[PathBuf], retention: Duration) {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(retention) else { return };
    for file in files {
        let Ok(meta) = std::fs::metadata(file) else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        if mtime >= cutoff {
            continue;
        }
        let _ = std::fs::remove_file(file);
    }
}

/// Hourly cleanup body: delete `tool_[0-9a-f]{12}*` files older than 7 days.
pub fn cleanup(data: &Path) {
    let dir = directory(data);
    let re = regex::Regex::new(r"^tool_[0-9a-f]{12}").unwrap();
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| re.is_match(&e.file_name().to_string_lossy()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    retention_cleanup(&files, RETENTION);
}

/// Spawn the hourly cleanup loop (runs immediately, then every hour).
pub fn spawn_cleanup(data: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let dir = data.clone();
            let _ = tokio::task::spawn_blocking(move || cleanup(&dir)).await;
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::meta;

    fn text(t: &str) -> ToolContent {
        ToolContent::Text { text: t.to_string() }
    }

    fn texts(parts: &[&str]) -> ToolResult {
        ToolResult { output: None, content: parts.iter().map(|t| text(t)).collect(), metadata: None }
    }

    /// `textOf`: the text parts joined by line breaks.
    fn text_of(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|item| match item {
                ToolContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn path_of(result: &ToolResult) -> String {
        result.metadata.as_ref().unwrap().get("outputPath").unwrap().as_str().unwrap().to_string()
    }

    fn matches(pattern: &str, text: &str) {
        let re = regex::Regex::new(pattern).unwrap();
        assert!(re.is_match(text), "{pattern} !~ {text:?}");
    }

    // tool-output.test.ts (2.6.4) from here.
    #[test]
    fn keeps_start_and_end_lines_around_one_cut_marker_and_saves_the_full_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = serde_json::json!({ "items": [1, 2, 3] });
        let lines: Vec<String> = (1..=100).map(|index| format!("line {index}")).collect();
        let full = lines.join("\n");
        let input = ToolResult { output: Some(output.clone()), ..ToolResult::text(full.clone()) };
        let result = truncate(input, 10, 100_000, dir.path());
        assert_eq!(result.output, Some(output));
        let path = path_of(&result);
        assert_eq!(result.metadata, Some(meta(vec![("truncated", Value::Bool(true)), ("outputPath", Value::String(path.clone()))])));
        assert!(Path::new(&path).file_name().unwrap().to_string_lossy().starts_with("tool_"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        let cut = lines[5..95].join("\n").len() + 1;
        assert_eq!(
            text_of(&result),
            [lines[..5].join("\n"), format!("[lines 6-95 of 100 cut ({cut} bytes); full output saved to {path}]"), lines[95..].join("\n")]
                .join("\n\n")
        );
    }

    #[test]
    fn keeps_the_preview_when_the_full_output_cannot_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DIRECTORY), "not a directory").unwrap();
        let lines: Vec<String> = (1..=10).map(|index| format!("line {index}")).collect();
        let result = truncate(ToolResult::text(lines.join("\n")), 4, 1_000, dir.path());
        assert_eq!(result.metadata, Some(meta(vec![("truncated", Value::Bool(true))])));
        matches(
            r"^line 1\nline 2\n\n\[lines 3-8 of 10 cut \(\d+ bytes\); full output could not be saved: E[A-Z]+: [^\n]+\]\n\nline 9\nline 10$",
            &text_of(&result),
        );
        assert!(text_of(&result).contains(&format!(
            "full output could not be saved: EEXIST: file already exists, mkdir '{}']",
            dir.path().join(DIRECTORY).display()
        )));
    }

    #[test]
    fn cuts_a_single_long_line_on_utf8_character_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let long = truncate(ToolResult::text(format!("{}{}", "a".repeat(3000), "b".repeat(3000))), 100, 1_000, dir.path());
        matches(r"^a{500}\n\n\[part of line 1 of 1 cut \(5 KB\); full output saved to .+\]\n\nb{500}$", &text_of(&long));
        let checks = truncate(ToolResult::text("✓".repeat(1000)), 100, 1_000, dir.path());
        matches(r"^✓{166}\n\n\[part of line 1 of 1 cut \(2 KB\); full output saved to .+\]\n\n✓{166}$", &text_of(&checks));
        let emoji = truncate(ToolResult::text("😀".repeat(1000)), 100, 1_000, dir.path());
        matches(r"^(😀){125}\n\n\[part of line 1 of 1 cut \(3 KB\); full output saved to .+\]\n\n(😀){125}$", &text_of(&emoji));
        assert!(!text_of(&emoji).contains('\u{FFFD}'));
    }

    #[test]
    fn keeps_start_and_end_of_single_line_json_longer_than_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let text = serde_json::json!({ "items": (0..500).collect::<Vec<_>>(), "ok": true }).to_string();
        let result = truncate(ToolResult::text(text.clone()), 100, 1_000, dir.path());
        let shown = text_of(&result);
        assert!(shown.starts_with(&format!("{}\n\n[part of line 1 of 1 cut (", &text[..500])), "{shown}");
        assert!(shown.ends_with(&format!("\n\n{}", &text[text.len() - 500..])), "{shown}");
        assert!(shown.ends_with(",\"ok\":true}"));
    }

    #[test]
    fn snaps_to_whole_lines_around_a_long_line_when_they_fill_over_half_of_each_side() {
        let dir = tempfile::tempdir().unwrap();
        let input = ["a".repeat(300), "x".repeat(5000), "b".repeat(300)].join("\n");
        let result = truncate(ToolResult::text(input), 100, 1_000, dir.path());
        matches(r"^a{300}\n\n\[line 2 of 3 cut \(5 KB\); .+\]\n\nb{300}$", &text_of(&result));
    }

    #[test]
    fn handles_very_small_line_and_byte_limits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let zero = truncate(ToolResult::text("secret"), 0, 1_000, dir.path());
        matches(r"^\[line 1 of 1 cut \(6 bytes\); full output saved to .+\]$", &text_of(&zero));
        let one = truncate(ToolResult::text("one\ntwo\nthree"), 1, 1_000, dir.path());
        matches(r"^one\n\n\[lines 2-3 of 3 cut \(9 bytes\); full output saved to .+\]$", &text_of(&one));
        let two = truncate(ToolResult::text("one\ntwo\nthree"), 2, 1_000, dir.path());
        matches(r"^one\n\n\[line 2 of 3 cut \(4 bytes\); full output saved to .+\]\n\nthree$", &text_of(&two));
        let tiny = truncate(ToolResult::text("a".repeat(200)), 100, 20, dir.path());
        matches(r"^a{10}\n\n\[part of line 1 of 1 cut \(180 bytes\); full output saved to .+\]\n\na{10}$", &text_of(&tiny));
        let zero_bytes = truncate(ToolResult::text("secret"), 100, 0, dir.path());
        matches(r"^\[line 1 of 1 cut \(6 bytes\); full output saved to .+\]$", &text_of(&zero_bytes));
    }

    #[test]
    fn handles_crlf_blank_lines_and_trailing_newlines_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let crlf = truncate(ToolResult::text("one\r\ntwo\r\nthree\r\nfour"), 2, 1_000, dir.path());
        matches(r"^one\n\n\[lines 2-3 of 4 cut \(12 bytes\); .+\]\n\nfour$", &text_of(&crlf));
        let blank = truncate(ToolResult::text("a\n\n\nb"), 2, 1_000, dir.path());
        matches(r"^a\n\n\[lines 2-3 of 4 cut \(2 bytes\); .+\]\n\nb$", &text_of(&blank));
        let trailing = truncate(ToolResult::text("one\ntwo\nthree\nfour\n"), 2, 1_000, dir.path());
        matches(r"^one\n\n\[lines 2-3 of 4 cut \(10 bytes\); .+\]\n\nfour$", &text_of(&trailing));
    }

    #[test]
    fn joins_text_parts_with_a_line_break_only_where_one_is_missing_and_keeps_files_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let file = ToolContent::File { uri: "file:///image.png".into(), mime: "image/png".into(), name: None };
        let input = ToolResult { output: None, content: vec![text("one\ntwo"), file.clone(), text("three\nfour\nfive")], metadata: None };
        let result = truncate(input, 4, 100_000, dir.path());
        assert_eq!(std::fs::read_to_string(path_of(&result)).unwrap(), "one\ntwo\nthree\nfour\nfive");
        assert_eq!(result.content.len(), 2);
        matches(r"^one\ntwo\n\n\[line 3 of 5 cut \(6 bytes\); .+\]\n\nfour\nfive$", &text_of(&result));
        assert_eq!(result.content[1], file);
        let already_broken = truncate(texts(&["one\n", "two", "three", "four", "five"]), 4, 100_000, dir.path());
        assert_eq!(std::fs::read_to_string(path_of(&already_broken)).unwrap(), "one\ntwo\nthree\nfour\nfive");
        assert_eq!(already_broken.content.len(), 1);
    }

    #[test]
    fn skips_results_that_report_a_truncation_state() {
        let dir = tempfile::tempdir().unwrap();
        for state in [true, false] {
            let input = ToolResult::text("one\ntwo")
                .with_metadata(meta(vec![("truncated", Value::Bool(state)), ("source", Value::String("tool".into()))]));
            assert_eq!(truncate(input.clone(), 2_000, 51_200, dir.path()), input);
        }
    }

    #[test]
    fn marks_results_that_fit_without_changing_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let result = truncate(ToolResult::text("small"), MAX_LINES, MAX_BYTES, dir.path());
        assert_eq!(result.metadata, Some(meta(vec![("truncated", Value::Bool(false))])));
        assert_eq!(result.content, vec![text("small")]);
    }

    #[test]
    fn does_not_count_a_trailing_newline_as_another_line() {
        let dir = tempfile::tempdir().unwrap();
        let result = truncate(ToolResult::text("one\ntwo\n"), 2, 1_000, dir.path());
        assert_eq!(result.metadata, Some(meta(vec![("truncated", Value::Bool(false))])));
        assert_eq!(result.content, vec![text("one\ntwo\n")]);
    }

    #[test]
    fn cleanup_removes_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let out = directory(dir.path());
        std::fs::create_dir_all(&out).unwrap();
        let old = out.join("tool_0123456789abXYZ");
        let other = out.join("keep.txt");
        std::fs::write(&old, "x").unwrap();
        std::fs::write(&other, "x").unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(past).unwrap();
        std::fs::File::options().write(true).open(&other).unwrap().set_modified(past).unwrap();
        cleanup(dir.path());
        assert!(!old.exists());
        assert!(other.exists());
    }
}
