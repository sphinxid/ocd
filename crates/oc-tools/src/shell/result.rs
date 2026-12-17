//! Shell result text (`core/src/shell/result.ts`).

use oc_schema::Metadata;
use oc_schema::message::{ShellInfo, ShellStatus};
use serde_json::{Value, json};

pub const MISSING: &str = "Shell command output is no longer available.";

/// `ShellResult.noOutput`: what the model reads for a command that printed nothing; the output itself stays empty
/// (2.4.5, #68162). A failed exit has its own notice.
pub fn no_output(exit: Option<i64>) -> &'static str {
    if exit == Some(0) { "(no output, exit code 0)" } else { "(no output)" }
}

/// Captured tail (`capture`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Capture {
    pub output: String,
    pub truncated: bool,
    /// Why a command was killed when no exit code or signal of its own tells, e.g. the process daemon stopped.
    pub killed: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellResult {
    pub info: ShellInfo,
    pub capture: Option<Capture>,
}

/// `ShellResult.output` shape.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Output {
    pub output: String,
    pub truncated: bool,
    pub exit: Option<i64>,
    pub signal: Option<String>,
    pub timeout: Option<bool>,
    pub killed: Option<String>,
}

pub fn output(result: &ShellResult) -> Output {
    Output {
        output: result.capture.as_ref().map(|c| c.output.clone()).unwrap_or_else(|| MISSING.into()),
        truncated: result.capture.as_ref().is_some_and(|c| c.truncated),
        exit: result.info.exit,
        signal: result.info.signal.clone(),
        timeout: (result.info.status == ShellStatus::Timeout).then_some(true),
        killed: result.capture.as_ref().and_then(|c| c.killed.clone()),
    }
}

/// What the model gets for a command stopped because the user interrupted its call (`ShellResult.interrupted`,
/// 2.3.0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    /// The output so far, as a finished call would show it.
    pub output: String,
    /// Where the full output is and the shell ID, even when the output fits (which `output` leaves unsaid).
    pub notice: String,
    /// `output` and `notice` joined: the call's failure text.
    pub message: String,
}

pub fn interrupted(result: &ShellResult) -> Interrupted {
    let stopping = if result.info.status == ShellStatus::Running { "; it is still being stopped" } else { "" };
    let stopped = format!("Command interrupted by the user (shell ID: {}){stopping}.", result.info.id);
    let (output, notice) = match &result.capture {
        None => (MISSING.to_string(), stopped),
        Some(capture) if capture.truncated => (capture.output.clone(), stopped),
        Some(capture) if capture.output.is_empty() => {
            (String::new(), format!("[no output; output file: {}]\n\n{stopped}", result.info.file))
        }
        Some(capture) => (
            capture.output.strip_suffix('\n').unwrap_or(&capture.output).to_string(),
            format!("[full output saved to {}]\n\n{stopped}", result.info.file),
        ),
    };
    let message = if output.is_empty() { notice.clone() } else { format!("{output}\n\n{notice}") };
    Interrupted { output, notice, message }
}

/// `ShellResult.notice(output, timeout)`: how the command ended, for the model. `timeout` is the limit in ms that
/// applied (none or 0 leaves out how long it waited).
pub fn notice(output: &Output, timeout: Option<u64>) -> Option<String> {
    if let Some(killed) = &output.killed {
        return Some(killed.clone());
    }
    if output.timeout == Some(true) {
        let waited = match timeout.filter(|t| *t > 0) {
            Some(t) => format!(" after {} seconds", crate::util::js::number(t as f64 / 1_000.0)),
            None => String::new(),
        };
        return Some(format!(
            "Command timed out{waited}. If it needs longer and isn't waiting for input, rerun with a larger timeout.\nExit code: {}",
            exit_code(output)
        ));
    }
    if output.signal.is_some() || output.exit.is_some_and(|code| code != 0) {
        return Some(format!("Exit code: {}", exit_code(output)));
    }
    None
}

/// A signal reads as the shell's 128 + signal number convention, followed by its name (`exitCode`).
fn exit_code(output: &Output) -> String {
    if let Some(exit) = output.exit {
        return exit.to_string();
    }
    match output.signal.as_deref().and_then(signal_number) {
        Some(number) => format!("{} ({})", 128 + number, output.signal.as_deref().unwrap_or_default()),
        None => "unknown".into(),
    }
}

/// `os.constants.signals` of the platform, in the order libuv names a signal number (its first name wins).
fn signals() -> &'static [(&'static str, i32)] {
    #[cfg(unix)]
    {
        &[
            ("SIGHUP", libc::SIGHUP),
            ("SIGINT", libc::SIGINT),
            ("SIGQUIT", libc::SIGQUIT),
            ("SIGILL", libc::SIGILL),
            ("SIGTRAP", libc::SIGTRAP),
            ("SIGABRT", libc::SIGABRT),
            ("SIGIOT", libc::SIGIOT),
            ("SIGBUS", libc::SIGBUS),
            ("SIGFPE", libc::SIGFPE),
            ("SIGKILL", libc::SIGKILL),
            ("SIGUSR1", libc::SIGUSR1),
            ("SIGSEGV", libc::SIGSEGV),
            ("SIGUSR2", libc::SIGUSR2),
            ("SIGPIPE", libc::SIGPIPE),
            ("SIGALRM", libc::SIGALRM),
            ("SIGTERM", libc::SIGTERM),
            ("SIGCHLD", libc::SIGCHLD),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            ("SIGSTKFLT", libc::SIGSTKFLT),
            ("SIGCONT", libc::SIGCONT),
            ("SIGSTOP", libc::SIGSTOP),
            ("SIGTSTP", libc::SIGTSTP),
            ("SIGTTIN", libc::SIGTTIN),
            ("SIGTTOU", libc::SIGTTOU),
            ("SIGURG", libc::SIGURG),
            ("SIGXCPU", libc::SIGXCPU),
            ("SIGXFSZ", libc::SIGXFSZ),
            ("SIGVTALRM", libc::SIGVTALRM),
            ("SIGPROF", libc::SIGPROF),
            ("SIGWINCH", libc::SIGWINCH),
            ("SIGIO", libc::SIGIO),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            ("SIGPOLL", libc::SIGPOLL),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            ("SIGPWR", libc::SIGPWR),
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            ("SIGINFO", libc::SIGINFO),
            ("SIGSYS", libc::SIGSYS),
        ]
    }
    #[cfg(not(unix))]
    {
        &[
            ("SIGHUP", 1),
            ("SIGINT", 2),
            ("SIGILL", 4),
            ("SIGABRT", 22),
            ("SIGFPE", 8),
            ("SIGKILL", 9),
            ("SIGSEGV", 11),
            ("SIGTERM", 15),
            ("SIGBREAK", 21),
            ("SIGWINCH", 28),
        ]
    }
}

/// `os.constants.signals[name]`.
pub fn signal_number(name: &str) -> Option<i32> {
    signals().iter().find(|(n, _)| *n == name).map(|(_, number)| *number)
}

/// The name a process killed by signal `number` reports (libuv's `signo_string`), or `SIG<number>`.
pub fn signal_name(number: i32) -> String {
    signals().iter().find(|(_, n)| *n == number).map(|(name, _)| name.to_string()).unwrap_or_else(|| format!("SIG{number}"))
}

pub fn metadata(output: &Output) -> Metadata {
    let mut map = Metadata::new();
    map.insert("truncated".into(), json!(output.truncated));
    if let Some(exit) = output.exit {
        map.insert("exit".into(), json!(exit));
    }
    if let Some(signal) = &output.signal {
        map.insert("signal".into(), json!(signal));
    }
    if let Some(timeout) = output.timeout {
        map.insert("timeout".into(), json!(timeout));
    }
    if output.killed.is_some() {
        map.insert("killed".into(), json!(true));
    }
    map
}

pub struct Notification {
    pub text: String,
    pub metadata: Metadata,
}

/// `ShellResult.notification`.
pub fn notification(shell_id: &str, job_id: Option<&str>, command: &str, state: &str, text: &str, output: Option<&Output>) -> Notification {
    let mut meta = Metadata::new();
    meta.insert("source".into(), json!("shell"));
    meta.insert("shellID".into(), json!(shell_id));
    if let Some(job) = job_id {
        meta.insert("jobID".into(), json!(job));
    }
    meta.insert("state".into(), json!(state));
    if let Some(output) = output {
        for (k, v) in metadata(output) {
            meta.insert(k, v);
        }
    }
    Notification {
        text: crate::background_result::render(
            &format!("kind=\"shell\" id=\"{}\" state=\"{state}\" command=\"{command}\"", job_id.unwrap_or(shell_id)),
            text,
        ),
        metadata: meta,
    }
}

/// `ShellResult.userNotification` (shell commands run by the user).
pub fn user_notification(result: &ShellResult) -> Notification {
    let captured = output(result);
    let killed = result.info.status == ShellStatus::Killed;
    let status = if killed {
        Some("Cancelled".to_string())
    } else if captured.exit == Some(0) {
        None
    } else {
        Some(notice(&captured, None).unwrap_or_else(|| "Exit code: unknown".into()))
    };
    let shown = if captured.output.is_empty() { no_output(captured.exit).to_string() } else { captured.output.clone() };
    let text = [Some(shown), status].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    let message = notification(&result.info.id, None, &result.info.command, if killed { "cancelled" } else { "completed" }, &text, Some(&captured));
    Notification { text: format!("The following shell command was executed by the user:\n{}", message.text), metadata: message.metadata }
}

/// `ShellCapture.MAX_RESULT_BYTES`: the most of an output one result reads, whatever `tool_output.max_bytes` says.
pub const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;

/// `COUNT_NEWLINES_LIMIT`: the largest file whose lines a result counts when nothing reported them.
pub const COUNT_NEWLINES_LIMIT: u64 = 16 * 1024 * 1024;

/// What is known of a command's output file when its capture is taken (`ShellCapture.OutputStore`).
pub struct Store<'a> {
    /// Bytes written so far.
    pub written: u64,
    /// Newlines written, when known (a daemon command reports them only at its exit).
    pub newlines: Option<u64>,
    /// `outputError`: why the file stopped early.
    pub error: Option<String>,
    /// Whether the command is still running, so its output may stop mid-character.
    pub running: bool,
    /// The file's bytes in `[start, start + length)`.
    pub read: &'a dyn Fn(u64, u64) -> Vec<u8>,
    /// The location's secret redactor while `env_secrets` is on (2.5.1 #68325): the capture never shows a secret.
    pub redactor: Option<&'a crate::redact::Redactor>,
}

/// `formatSize`: bytes under 1 KB, whole KB, or MB with one decimal (JS `toFixed(1)`, which rounds ties up).
fn format_size(bytes: u64) -> String {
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

fn newlines_in(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|b| **b == b'\n').count() as u64
}

/// `countNewlines`: only when nothing reported the line count. Gives up on files over [`COUNT_NEWLINES_LIMIT`].
fn count_newlines(read: &dyn Fn(u64, u64) -> Vec<u8>, size: u64) -> Option<u64> {
    if size == 0 {
        return Some(0);
    }
    if size > COUNT_NEWLINES_LIMIT {
        return None;
    }
    let mut count = 0;
    let mut offset = 0;
    while offset < size {
        let chunk = read(offset, (256 * 1024).min(size - offset));
        if chunk.is_empty() {
            return None;
        }
        count += newlines_in(&chunk);
        offset += 256 * 1024;
    }
    Some(count)
}

/// The capture of a command's output (the `Shell.result` capture, 2.4.5 #67159): output within the limits whole, and
/// longer output as its start and its end, each up to half of both limits, around a note on what was cut and where
/// the full output is. A command that printed nothing captures nothing (#68162).
pub fn capture(store: &Store<'_>, max_lines: usize, max_bytes: usize, file: &str) -> Capture {
    let read = store.read;
    let max_bytes = max_bytes.min(MAX_RESULT_BYTES) as u64;
    let written = store.written;
    // Output within the byte limit is read once; longer output only at its two ends.
    let all = (written <= max_bytes + 3).then(|| read(0, written));
    // A running command can stop mid-character; the rest of it is still to come, so leave it out.
    let size = if store.running {
        let ending = match &all {
            Some(all) => all.clone(),
            None => read(written.saturating_sub(4), written.min(4)),
        };
        let kept = super::service::split_character(&ending, ending.len(), true).map_or(ending.len(), |split| split.start);
        (written + kept as u64).saturating_sub(ending.len() as u64)
    } else {
        written
    };
    let whole = all.as_deref().filter(|_| size <= max_bytes).map(|all| &all[..(size as usize).min(all.len())]);
    let stopped_early = || match &store.error {
        Some(error) => format!("\n\n[output file {file} stopped early: {error}]"),
        None => String::new(),
    };
    if let Some(whole) = whole
        && newlines_in(whole) + u64::from(!(whole.last() == Some(&b'\n') || whole.is_empty())) <= max_lines as u64
    {
        let stopped_early = stopped_early();
        let raw = String::from_utf8_lossy(whole);
        let text = match store.redactor.filter(|r| r.active()) {
            Some(redactor) => std::borrow::Cow::Owned(redactor.text(&raw)),
            None => raw,
        };
        // One blank line before the notice, whether or not the output ended with a newline.
        let shown = if !stopped_early.is_empty() { text.strip_suffix('\n').unwrap_or(&text) } else { &text };
        let output = if shown.is_empty() { stopped_early.trim_start().to_string() } else { format!("{shown}{stopped_early}") };
        return Capture { output, truncated: false, killed: None };
    }
    let newlines = store.newlines.or_else(|| match whole {
        Some(whole) => Some(newlines_in(whole)),
        None => count_newlines(read, size),
    });
    // Each end is read with up to 3 bytes more, to cut on whole characters and see the line breaks next to the cut.
    let tail_from = size.saturating_sub(max_bytes / 2 + 3);
    let (head, tail) = match whole {
        Some(whole) => (whole.to_vec(), whole[(tail_from as usize).min(whole.len())..].to_vec()),
        None => (read(0, size.min(max_bytes.div_ceil(2) + 3)), read(tail_from, size - tail_from)),
    };
    let stopped_early = stopped_early();
    let ends = keep_ends(&head, &tail, tail_from, size, max_bytes, max_lines as u64);
    let total = match newlines {
        Some(newlines) if !(size > 0 && tail.is_empty()) => Some(newlines + u64::from(tail.last() != Some(&b'\n'))),
        _ => None,
    };
    let mut start_text = String::from_utf8_lossy(ends.start).into_owned();
    let mut end_text = String::from_utf8_lossy(ends.end).into_owned();
    if let Some(redactor) = store.redactor.filter(|r| r.active()) {
        // Each end is scrubbed with the bytes next to its cut, so a secret the cut splits is still redacted.
        let overlap = redactor.max_needle_length() as u64;
        let start_suffix_len = (size - ends.start.len() as u64).min(overlap);
        let end_abs_start = size - ends.end.len() as u64;
        let end_prefix_start = end_abs_start.saturating_sub(overlap);
        let start_suffix = if start_suffix_len > 0 { read(ends.start.len() as u64, start_suffix_len) } else { Vec::new() };
        let end_prefix = if end_abs_start > end_prefix_start { read(end_prefix_start, end_abs_start - end_prefix_start) } else { Vec::new() };
        start_text = redactor.window("", &start_text, &String::from_utf8_lossy(&start_suffix), true);
        end_text = redactor.window(&String::from_utf8_lossy(&end_prefix), &end_text, "", true);
    }
    let output = [start_text, cut_note(&ends, total, file), end_text]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(|part| {
            let part = part.strip_suffix('\n').map_or(part.as_str(), |rest| rest.strip_suffix('\r').unwrap_or(rest));
            part.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Capture { output: output + &stopped_early, truncated: true, killed: None }
}

/// The kept ends of an output too long for the limits (`keepEnds`).
struct Ends<'a> {
    start: &'a [u8],
    end: &'a [u8],
    /// Whether the end starts inside a line, part of which was cut.
    end_cuts_line: bool,
    /// The bytes cut between them.
    cut: u64,
}

/// `keepEnds`: the start and end of an output too long for the limits, each up to half of both. `head` holds its first
/// bytes and `tail` its last ones from `tail_from`.
fn keep_ends<'a>(head: &'a [u8], tail: &'a [u8], tail_from: u64, size: u64, max_bytes: u64, max_lines: u64) -> Ends<'a> {
    let head_size = size.min(max_bytes.div_ceil(2));
    let tail_start = size.saturating_sub(max_bytes / 2);
    let start = &head[..start_end(head, head_size as usize, max_lines.div_ceil(2), head_size == size, tail_start as usize)];
    let from = end_start(tail, tail_start.saturating_sub(tail_from) as usize, max_lines / 2);
    let end = &tail[from..];
    let end_cuts_line = !end.is_empty() && tail_from + from as u64 > 0 && (from == 0 || tail[from - 1] != b'\n');
    Ends { start, end, end_cuts_line, cut: size.saturating_sub((start.len() + end.len()) as u64) }
}

/// `cutNote`: "[lines 1001-2000 of 3000 cut (10 KB); …]", "part of …" when a cut falls inside a line, or only the size
/// when the line count is unknown.
fn cut_note(ends: &Ends<'_>, total: Option<u64>, file: &str) -> String {
    let size = format_size(ends.cut);
    let Some(total) = total else { return format!("[{size} cut; full output saved to {file}]") };
    let first = newlines_in(ends.start) as i64 + 1;
    let end_lines = newlines_in(ends.end) as i64 + i64::from(!ends.end.is_empty() && ends.end.last() != Some(&b'\n'));
    let last = total as i64 - end_lines + i64::from(ends.end_cuts_line);
    let partly = (!ends.start.is_empty() && ends.start.last() != Some(&b'\n')) || ends.end_cuts_line;
    let range = if first == last { format!("line {first}") } else { format!("lines {first}-{last}") };
    format!("[{}{range} of {total} cut ({size}); full output saved to {file}]", if partly { "part of " } else { "" })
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
                return super::service::split_character(bytes, bound, false).map_or(bound, |split| split.start);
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
            return super::service::split_character(bytes, min_from, false).and_then(|split| split.end).unwrap_or(min_from);
        }
        start = previous;
    }
    (start + 1) as usize
}

pub fn value(output: &Output) -> Value {
    let mut v = json!({"output": output.output, "truncated": output.truncated});
    if let Some(exit) = output.exit {
        v["exit"] = json!(exit);
    }
    if let Some(signal) = &output.signal {
        v["signal"] = json!(signal);
    }
    if let Some(timeout) = output.timeout {
        v["timeout"] = json!(timeout);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The capture of a whole file `content` of an exited command, as the service reads it.
    fn capture_of(content: &[u8], max_lines: usize, max_bytes: usize) -> Capture {
        let read = |start: u64, length: u64| content[start as usize..(start + length) as usize].to_vec();
        let store = Store { written: content.len() as u64, newlines: Some(newlines_in(content)), error: None, running: false, read: &read, redactor: None };
        capture(&store, max_lines, max_bytes, "/f")
    }

    /// 2.5.1 (#68325, `env_secrets`): a whole capture is scrubbed; a cut one scrubs each end with the bytes past its
    /// cut, so a secret the cut splits shows as redacted at both ends, never as a fragment.
    #[test]
    fn scrubs_secrets_from_whole_and_cut_output() {
        let redactor = crate::redact::Redactor::new([("API_KEY", "secret_value_42")], []);
        let content = b"key=secret_value_42\n";
        let read = |start: u64, length: u64| content[start as usize..(start + length) as usize].to_vec();
        let store = Store { written: content.len() as u64, newlines: Some(1), error: None, running: false, read: &read, redactor: Some(&redactor) };
        assert_eq!(capture(&store, 2000, 51200, "/f").output, "key=[REDACTED:API_KEY]\n");
        // One long line: 8 bytes kept at each end, the secret split by both cuts.
        let content = b"aaaasecret_value_42zzzzsecret_value_42bb";
        let read = |start: u64, length: u64| content[start as usize..(start + length) as usize].to_vec();
        let store = Store { written: content.len() as u64, newlines: Some(0), error: None, running: false, read: &read, redactor: Some(&redactor) };
        let output = capture(&store, 2000, 16, "/f").output;
        assert!(!output.contains("secret") && !output.contains("_42"), "{output}");
        assert!(output.starts_with("aaaa[REDACTED:API_KEY]\n\n["), "{output}");
        assert!(output.ends_with("]\n\n[REDACTED:API_KEY]bb"), "{output}");
    }

    #[test]
    fn whole_and_empty_output() {
        assert_eq!(capture_of(b"a\nb\n", 2000, 51200), Capture { output: "a\nb\n".into(), truncated: false, killed: None });
        // An empty result stays empty; the model reads `noOutput` instead (2.4.5, #68162).
        assert_eq!(capture_of(b"", 2000, 51200), Capture { output: String::new(), truncated: false, killed: None });
        assert_eq!((no_output(Some(0)), no_output(Some(1)), no_output(None)), ("(no output, exit code 0)", "(no output)", "(no output)"));
        let c = capture_of(b"1\n2\n3\n4\n", 2, 51200);
        assert_eq!(c, Capture { output: "1\n\n[lines 2-3 of 4 cut (4 bytes); full output saved to /f]\n\n4".into(), truncated: true, killed: None });
        // tool-shell.test.ts "truncates by line count": one line kept at each end.
        assert_eq!(capture_of(b"one\ntwo\nthree\n", 2, 51200).output, "one\n\n[line 2 of 3 cut (4 bytes); full output saved to /f]\n\nthree");
        assert_eq!(capture_of(b"x", 0, 51200).output, "[line 1 of 1 cut (1 byte); full output saved to /f]");
    }

    /// tool-shell.test.ts "keeps whole lines at both ends so the truncation note counts only whole lines" (#67159).
    #[test]
    fn keeps_whole_lines_at_both_ends() {
        let lines: Vec<String> = (1..=10).map(|i| format!("{i}{}", "x".repeat(10 * 1024 - i.to_string().len()))).collect();
        let c = capture_of((lines.join("\n") + "\n").as_bytes(), 2000, 51200);
        assert!(c.output.starts_with(&format!("{}\n{}\n\n[lines 3-8 of 10 cut (60 KB); full output saved to ", lines[0], lines[1])));
        assert!(c.output.ends_with(&format!("]\n\n{}\n{}", lines[8], lines[9])));
        assert!(c.truncated);
    }

    /// "keeps the start and end of a single long line".
    #[test]
    fn keeps_the_start_and_end_of_a_single_long_line() {
        let content = format!("head\n{}", "x".repeat(200 * 1024));
        let c = capture_of(content.as_bytes(), 2000, 51200);
        assert!(c.output.starts_with(&format!("head\n{}\n\n[part of line 2 of 2 cut (150 KB); ", "x".repeat(51200 / 2 - 5))));
        assert!(c.output.ends_with(&format!("]\n\n{}", "x".repeat(51200 / 2))));
        assert_eq!((format_size(1536 * 1024), format_size(1280 * 1024), format_size(3 * 1024 * 1024 + 1)), ("1.5 MB".into(), "1.3 MB".into(), "3.0 MB".into()));
        assert_eq!((format_size(511), format_size(512), format_size(1024 * 1024)), ("511 bytes".into(), "512 bytes".into(), "1024 KB".into()));
        assert_eq!((format_size(1), format_size(0), format_size(1024), format_size(1536)), ("1 byte".into(), "0 bytes".into(), "1 KB".into(), "2 KB".into()));
    }

    /// "cuts both ends on whole UTF-8 characters": each euro sign straddles a cut.
    #[test]
    fn cuts_both_ends_on_whole_characters() {
        let content = format!("{}€b€{}", "a".repeat(51200 / 2 - 1), "c".repeat(51200 / 2 - 2));
        let c = capture_of(content.as_bytes(), 2000, 51200);
        assert!(c.output.starts_with(&format!("{}\n\n[part of line 1 of 1 cut (7 bytes); ", "a".repeat(51200 / 2 - 1))), "{}", &c.output[..100]);
        assert!(c.output.ends_with(&format!("]\n\n{}", "c".repeat(51200 / 2 - 2))));
        assert!(!c.output.contains('\u{FFFD}'));
    }

    /// "numbers lines exactly when the line limit truncates".
    #[test]
    fn numbers_lines_exactly() {
        let lines: Vec<String> = (1..=2500).map(|i| format!("line {i}")).collect();
        let c = capture_of((lines.join("\n") + "\n").as_bytes(), 2000, 51200);
        assert!(c.output.starts_with("line 1\n"));
        assert!(c.output.contains("line 1000\n\n[lines 1001-1500 of 2500 cut (5 KB); full output saved to "));
        assert!(c.output.ends_with(&format!("]\n\nline 1501\n{}", lines[1501..].join("\n"))));
    }

    /// A running command's output that stops mid-character leaves the partial character out; a file the daemon has
    /// not counted and that is too big to count names only the size cut.
    #[test]
    fn running_output_and_unknown_line_counts() {
        let content = "ab€".as_bytes();
        let read = |start: u64, length: u64| content[start as usize..(start + length) as usize].to_vec();
        let partial = Store { written: 4, newlines: Some(0), error: None, running: true, read: &read, redactor: None };
        assert_eq!(capture(&partial, 2000, 51200, "/f").output, "ab");
        let big = format!("{}\n{}", "y".repeat(17 * 1024 * 1024), "line\n".repeat(10));
        let read = |start: u64, length: u64| big.as_bytes()[start as usize..(start + length) as usize].to_vec();
        let store = Store { written: big.len() as u64, newlines: None, error: Some("disk full".into()), running: true, read: &read, redactor: None };
        let output = capture(&store, 2000, 51200, "/f").output;
        assert!(output.contains("y\n\n[17.0 MB cut; full output saved to /f]\n\ny"));
        assert!(output.ends_with("line\n\n[output file /f stopped early: disk full]"), "{}", &output[output.len() - 80..]);
        // Nothing written but a write error: only the notice.
        let read = |_: u64, _: u64| Vec::new();
        let store = Store { written: 0, newlines: Some(0), error: Some("disk full".into()), running: false, read: &read, redactor: None };
        assert_eq!(capture(&store, 2000, 51200, "/f").output, "[output file /f stopped early: disk full]");
    }

    /// tool-shell.test.ts "formats exit notices" (#62141).
    #[test]
    fn notices() {
        let out = |exit: Option<i64>, signal: Option<&str>, timeout: bool| Output {
            exit,
            signal: signal.map(String::from),
            timeout: timeout.then_some(true),
            ..Default::default()
        };
        assert_eq!(notice(&out(Some(7), None, false), None).unwrap(), "Exit code: 7");
        assert_eq!(notice(&out(Some(143), None, false), None).unwrap(), "Exit code: 143");
        assert_eq!(notice(&out(None, Some("SIGTERM"), false), None).unwrap(), "Exit code: 143 (SIGTERM)");
        assert_eq!(notice(&out(None, Some("SIGKILL"), false), None).unwrap(), "Exit code: 137 (SIGKILL)");
        assert_eq!(notice(&out(None, Some("SIGNOPE"), false), None).unwrap(), "Exit code: unknown");
        assert_eq!(
            notice(&out(None, Some("SIGTERM"), true), Some(120_000)).unwrap(),
            "Command timed out after 120 seconds. If it needs longer and isn't waiting for input, rerun with a larger timeout.\nExit code: 143 (SIGTERM)"
        );
        assert_eq!(
            notice(&out(None, None, true), None).unwrap(),
            "Command timed out. If it needs longer and isn't waiting for input, rerun with a larger timeout.\nExit code: unknown"
        );
        assert_eq!(
            notice(&out(None, None, true), Some(50)).unwrap(),
            "Command timed out after 0.05 seconds. If it needs longer and isn't waiting for input, rerun with a larger timeout.\nExit code: unknown"
        );
        assert!(notice(&out(Some(0), None, false), None).is_none());
        assert_eq!((signal_name(15), signal_name(9), signal_number("SIGTERM")), ("SIGTERM".to_string(), "SIGKILL".to_string(), Some(15)));
        let n = notification("sh_1", Some("sh_1"), "ls", "completed", "out", None);
        assert_eq!(n.text, "<background-result kind=\"shell\" id=\"sh_1\" state=\"completed\" command=\"ls\">\nout\n</background-result>");
    }
    // shell-result.test.ts (2.3.0): `ShellResult.interrupted`.
    fn stopped_info(status: ShellStatus) -> ShellInfo {
        ShellInfo {
            id: "sh_result".into(),
            status,
            command: "work".into(),
            cwd: "/tmp".into(),
            shell: "/bin/sh".into(),
            file: "/tmp/sh_result.out".into(),
            pid: None,
            exit: None,
            signal: None,
            metadata: Metadata::new(),
            time: oc_schema::message::ShellTime { started: 0, completed: Some(1) },
        }
    }

    #[test]
    fn interrupted_names_the_output_file_and_the_shell_even_when_the_output_fits() {
        let result = ShellResult {
            info: stopped_info(ShellStatus::Killed),
            capture: Some(Capture { output: "partial\n".into(), truncated: false, killed: None }),
        };
        assert_eq!(
            interrupted(&result),
            Interrupted {
                output: "partial".into(),
                notice: "[full output saved to /tmp/sh_result.out]\n\nCommand interrupted by the user (shell ID: sh_result).".into(),
                message: "partial\n\n[full output saved to /tmp/sh_result.out]\n\nCommand interrupted by the user (shell ID: sh_result).".into(),
            }
        );
    }

    #[test]
    fn interrupted_keeps_a_truncated_tails_own_notice() {
        let output = "tail\n\n[showing lines 9-10 of 10; full output saved to /tmp/sh_result.out]";
        let result = ShellResult { info: stopped_info(ShellStatus::Killed), capture: Some(Capture { output: output.into(), truncated: true, killed: None }) };
        assert_eq!(
            interrupted(&result),
            Interrupted {
                output: output.into(),
                notice: "Command interrupted by the user (shell ID: sh_result).".into(),
                message: format!("{output}\n\nCommand interrupted by the user (shell ID: sh_result)."),
            }
        );
    }

    #[test]
    fn interrupted_says_once_there_was_no_output_and_that_a_command_still_stopping_is_not_done() {
        let result = ShellResult {
            info: stopped_info(ShellStatus::Running),
            capture: Some(Capture { output: String::new(), truncated: false, killed: None }),
        };
        let notice = "[no output; output file: /tmp/sh_result.out]\n\nCommand interrupted by the user (shell ID: sh_result); it is still being stopped.";
        assert_eq!(interrupted(&result), Interrupted { output: String::new(), notice: notice.into(), message: notice.into() });
    }
}

