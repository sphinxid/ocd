//! `read` (`core/src/tool/plugin/read.ts`, `core/src/tool/read-filesystem.ts`).

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use base64::Engine;
use oc_schema::ToolContent;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::environment::MachineEnv;
use crate::file_access::{self, Target};
use crate::tool::{DefinitionContext, ErrorCause, Tool, ToolContext, ToolDefinition, ToolError, ToolOptions, ToolResult, decode, meta};
use crate::util::{self, js};

pub const MAX_READ_LINES: usize = 2_000;
pub const MAX_READ_BYTES: usize = 50 * 1024;
pub const MAX_MEDIA_INGEST_BYTES: u64 = 20 * 1024 * 1024;
const FIRST_CHUNK: usize = 256 * 1024;
/// The largest chunk read while skipping lines before the page (2.4.1, #65611).
const MAX_SCAN_CHUNK: usize = 4 * 1024 * 1024;
/// Lines an offset past the end returns from the file's end.
const TAIL_LINES: usize = 100;
/// The characters shown of a line too large for a page (2.4.3, #66927).
pub const EXCERPT_CHARS: usize = 2_000;
pub const MEDIA_MIMES: [&str; 5] = ["image/png", "image/jpeg", "image/gif", "image/webp", "application/pdf"];

pub const DESCRIPTION: &str = "Read the contents of a file or directory. Supports text files, images, and PDFs. Each text line is prefixed by its 1-based line number as <line>: <content>. The prefix is for reference and is not part of the file content. Directory entries are returned one per line. Use offset and limit to read large files or directories in sections. Prefer one larger read over many small slices, and use grep to find specific content in large files.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListType {
    File,
    Directory,
    Symlink,
}

/// A line with more bytes than a page holds (`OversizedLine`, 2.4.3): never returned whole; a page starting on it
/// carries only it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Oversized {
    pub line: usize,
    pub bytes: usize,
    pub excerpt: String,
}

/// Structured read output (`ReadToolFileSystem.Output`, 2.3.1): text with its first line number and line count, a
/// directory page, or media whose bytes travel beside the reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutput {
    /// Whole-file content keeps its final newline; a page's selected trailing blank line is an empty last line, so
    /// `line_count` decides which pieces are lines. Neither the line count nor `oversized` is in the tool output
    /// (2.4.3, #65732).
    Text { content: String, offset: usize, line_count: usize, next: Option<usize>, oversized: Option<Oversized> },
    Directory { entries: Vec<String>, next: Option<usize> },
    Media { uri: String, mime: String, name: String, bytes: Vec<u8> },
}

impl ReadOutput {
    /// The tool's structured output; media leaves its bytes out. Small fields come before the large content
    /// (2.4.1).
    pub fn to_json(&self) -> Value {
        match self {
            ReadOutput::Text { content, offset, next, .. } => {
                let mut v = json!({"type": "text", "offset": offset});
                if let Some(next) = next {
                    v["next"] = json!(next);
                }
                v["content"] = json!(content);
                v
            }
            ReadOutput::Directory { entries, next } => {
                let mut v = json!({"type": "directory"});
                if let Some(next) = next {
                    v["next"] = json!(next);
                }
                v["entries"] = json!(entries);
                v
            }
            ReadOutput::Media { uri, mime, name, .. } => json!({"type": "media", "mime": mime, "name": name, "uri": uri}),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    NotFound,
    Failed(String),
    /// A machine's own failure: its message is what the model sees.
    Machine(String),
    Binary { resource: String },
    MediaLimit { resource: String },
    PathKind { resource: String, expected: &'static str },
    DirectoryOffset { resource: String },
}

impl ReadError {
    pub fn message(&self) -> String {
        match self {
            ReadError::NotFound => "File not found".into(),
            ReadError::Failed(m) | ReadError::Machine(m) => m.clone(),
            ReadError::Binary { resource } => format!("Cannot read binary file: {resource}"),
            ReadError::MediaLimit { resource } => {
                format!("Media exceeds {MAX_MEDIA_INGEST_BYTES} byte ingestion limit: {resource}")
            }
            ReadError::PathKind { resource, expected } => format!("Path is not {expected}: {resource}"),
            ReadError::DirectoryOffset { resource } => {
                format!("A negative offset only works for files, and {resource} is a directory")
            }
        }
    }
}

/// `PageInput`: a negative `offset` counts back from the file's last line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Page {
    pub offset: Option<i64>,
    pub limit: Option<usize>,
}

impl Page {
    /// `page.offset || 1`.
    fn start(&self) -> i64 {
        self.offset.filter(|o| *o != 0).unwrap_or(1)
    }

    /// `Math.min(page.limit || MAX_READ_LINES, MAX_READ_LINES)`.
    fn lines(&self) -> usize {
        self.limit.filter(|l| *l != 0).unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES)
    }

    /// `Math.min(page.limit || TAIL_LINES, TAIL_LINES)`.
    fn tail(&self) -> usize {
        self.limit.filter(|l| *l != 0).unwrap_or(TAIL_LINES).min(TAIL_LINES)
    }
}

/// `new TextDecoder().decode(bytes)`: lossy, strips one leading BOM.
fn text_decode(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{FEFF}').map(String::from).unwrap_or_else(|| text.into_owned())
}

fn nth_newline(bytes: &[u8], count: usize) -> Option<usize> {
    let mut found = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'\n' {
            continue;
        }
        found += 1;
        if found == count {
            return Some(index + 1);
        }
    }
    None
}

/// `textOffset(tree, newline)`: the byte after the `newline`-th newline, or the end.
fn text_offset(bytes: &[u8], newline: usize) -> usize {
    if newline == 0 { 0 } else { nth_newline(bytes, newline).unwrap_or(bytes.len()) }
}

/// A trailing newline ends the last line instead of starting an empty one.
fn line_count(newlines: usize, last: Option<u8>) -> usize {
    newlines + usize::from(!(last.is_none() || last == Some(b'\n')))
}

struct PageResult {
    entries: Vec<String>,
    offset: usize,
    next: Option<usize>,
    consumed: usize,
    oversized: Option<Oversized>,
}

impl PageResult {
    /// Line numbers of a page read from a slice that starts after `lines` lines.
    fn shift(self, lines: usize) -> PageResult {
        PageResult {
            offset: self.offset + lines,
            next: self.next.map(|n| n + lines),
            oversized: self.oversized.map(|o| Oversized { line: o.line + lines, ..o }),
            ..self
        }
    }
}

fn oversized(line: usize, raw: &[u8], text: &str) -> Oversized {
    Oversized { line, bytes: raw.len(), excerpt: js::utf16_prefix(text, EXCERPT_CHARS).to_string() }
}

/// Lines are whole (2.4.3, #66927): a line of more than [`MAX_READ_BYTES`] ends a page that has lines, and a page
/// starting on it carries only it, as an excerpt.
fn text_page(bytes: &[u8], eof: bool, page: Page) -> Option<PageResult> {
    let offset = page.start().max(1) as usize;
    let limit = page.lines();
    let decoded = text_decode(bytes);
    let split: Vec<&str> = decoded.split('\n').collect();
    // The raw bytes of each line, for its size (a line's byte length includes its `\r`, and the first line's BOM).
    let raw: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    let complete: &[&str] = if eof {
        if split.last() == Some(&"") { &split[..split.len() - 1] } else { &split[..] }
    } else {
        &split[..split.len() - 1]
    };
    let available: Vec<&str> = complete.iter().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();

    let mut entries: Vec<String> = Vec::new();
    let mut size = 0usize;
    // An offset past the end returns the file's last lines that fit, ending at the last line: the lines after the
    // last one too large for a page, or that line alone when it is the last.
    if eof && offset > available.len().max(1) {
        let from = available.len().saturating_sub(page.tail());
        let mut first = available.len() + 1;
        let mut shown = None;
        for (index, value) in available.iter().enumerate().skip(from).rev() {
            if raw[index].len() > MAX_READ_BYTES {
                if entries.is_empty() {
                    shown = Some(oversized(index + 1, raw[index], complete[index]));
                    first = index + 1;
                }
                break;
            }
            let line_size = value.len() + usize::from(!entries.is_empty());
            if !entries.is_empty() && size + line_size > MAX_READ_BYTES {
                break;
            }
            size += line_size;
            entries.insert(0, value.to_string());
            first = index + 1;
        }
        return Some(PageResult { entries, offset: first, next: None, consumed: bytes.len(), oversized: shown });
    }
    let mut next: Option<usize> = None;
    let mut shown: Option<Oversized> = None;
    for (index, value) in available.iter().enumerate().skip(offset - 1) {
        let line = index + 1;
        if entries.len() >= limit || size >= MAX_READ_BYTES {
            next = Some(line);
            break;
        }
        if raw[index].len() > MAX_READ_BYTES {
            if entries.is_empty() {
                shown = Some(oversized(line, raw[index], complete[index]));
                if !eof || line < available.len() {
                    next = Some(line + 1);
                }
            } else {
                next = Some(line);
            }
            break;
        }
        let line_size = value.len() + usize::from(!entries.is_empty());
        if !entries.is_empty() && size + line_size > MAX_READ_BYTES {
            next = Some(line);
            break;
        }
        entries.push(value.to_string());
        size += line_size;
    }
    if next.is_none() && shown.is_none() && entries.len() >= limit && (!eof || offset - 1 + entries.len() < available.len()) {
        next = Some(offset + entries.len());
    }
    // An unfinished line already too large for a page ends one that has lines, without reading the rest of it.
    if !eof
        && next.is_none()
        && shown.is_none()
        && !entries.is_empty()
        && offset - 1 + entries.len() == available.len()
        && raw.last().is_some_and(|rest| rest.len() > MAX_READ_BYTES)
    {
        next = Some(available.len() + 1);
    }
    if !eof && next.is_none() {
        return None;
    }
    let consumed_lines = match next {
        None => available.len(),
        Some(n) => n - 1,
    };
    let consumed = if consumed_lines == 0 { 0 } else { nth_newline(bytes, consumed_lines).unwrap_or(bytes.len()) };
    let offset = shown.as_ref().map_or(offset, |o| o.line);
    Some(PageResult { entries, offset, next, consumed, oversized: shown })
}

fn make_text_page(resource: &str, result: PageResult, binary: bool) -> Result<ReadOutput, ReadError> {
    if binary {
        return Err(ReadError::Binary { resource: resource.to_string() });
    }
    Ok(ReadOutput::Text {
        content: result.entries.join("\n"),
        offset: result.offset,
        line_count: result.entries.len(),
        next: result.next,
        oversized: result.oversized,
    })
}

fn io_error(error: std::io::Error) -> ReadError {
    if error.kind() == std::io::ErrorKind::NotFound { ReadError::NotFound } else { ReadError::Failed(error.to_string()) }
}

/// Directory listing entries (lstat types, `other` dropped).
pub fn list_dir(path: &Path) -> Result<Vec<(String, ListType)>, ReadError> {
    let entries = std::fs::read_dir(path).map_err(io_error)?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let kind = if kind.is_symlink() {
            ListType::Symlink
        } else if kind.is_dir() {
            ListType::Directory
        } else if kind.is_file() {
            ListType::File
        } else {
            continue;
        };
        out.push((entry.file_name().to_string_lossy().into_owned(), kind));
    }
    Ok(out)
}

/// `list(items, page, sep)`: directories end in `sep` (`path.sep`, or `/` for `skill://` files).
fn list(items: Vec<(String, ListType)>, page: Page, sep: char) -> ReadOutput {
    let offset = page.start().max(1) as usize;
    let limit = page.lines();
    let mut visible: Vec<(String, bool)> = items
        .into_iter()
        .map(|(name, kind)| {
            let directory = kind == ListType::Directory;
            (if directory { format!("{name}{sep}") } else { name }, directory)
        })
        .collect();
    visible.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| js::locale_compare(&a.0, &b.0)));
    let start = (offset - 1).min(visible.len());
    let end = (offset - 1 + limit).min(visible.len());
    let entries: Vec<String> = visible[start..end].iter().map(|(name, _)| name.clone()).collect();
    let next = (offset - 1 + entries.len() < visible.len()).then_some(offset + entries.len());
    ReadOutput::Directory { entries, next }
}

fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path).map(|u| u.to_string()).unwrap_or_else(|_| format!("file://{}", path.to_string_lossy()))
}

fn read_range(file: &mut impl std::io::Read, length: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buffer = Vec::with_capacity(length);
    file.take(length as u64).read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// How a read file names itself in [`ReadOutput::Media`]: its `uri` and `name`.
struct FileName {
    uri: String,
    name: String,
}

/// `ReadToolFileSystem.read`.
pub fn read(path: &Path, resource: &str, page: Page) -> Result<ReadOutput, ReadError> {
    let metadata = std::fs::metadata(path).map_err(io_error)?;
    if metadata.is_dir() {
        if page.offset.is_some_and(|o| o < 0) {
            return Err(ReadError::DirectoryOffset { resource: resource.to_string() });
        }
        return Ok(list(list_dir(path)?, page, std::path::MAIN_SEPARATOR));
    }
    if !metadata.is_file() {
        return Err(ReadError::PathKind { resource: resource.to_string(), expected: "a file or directory" });
    }
    let file = std::fs::File::open(path).map_err(io_error)?;
    let name = FileName { uri: file_uri(path), name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() };
    let mut file = file;
    // Every read here completes at once, so the pages are settled without a runtime.
    futures::executor::block_on(read_file(
        |length| std::future::ready(read_range(&mut file, length)),
        metadata.len(),
        || std::future::ready(std::fs::read(path).map_err(io_error)),
        name,
        resource,
        page,
    ))
}

/// `ReadToolFileSystem.read` over a machine's files: the first chunk is read first, and a directory is listed instead.
pub async fn read_remote(machine: &crate::environment::MachineEnv, path: &str, resource: &str, page: Page) -> Result<ReadOutput, ReadError> {
    use oc_machine::driver::FileError as Remote;
    use oc_machine::wire::FileType;
    let remote = |error: Remote| match error {
        Remote::NotFound { .. } => ReadError::NotFound,
        Remote::Failed { cause: Some(cause), .. } => ReadError::Machine(cause.to_string()),
        Remote::Failed { message, .. } => ReadError::Failed(message),
        Remote::WrongKind { .. } => ReadError::PathKind { resource: resource.to_string(), expected: "a file or directory" },
    };
    let (info, first) = match machine.driver.read(path, Some((0, FIRST_CHUNK as u64))).await {
        Ok(read) => read,
        Err(Remote::WrongKind { actual: FileType::Directory, .. }) => {
            if page.offset.is_some_and(|o| o < 0) {
                return Err(ReadError::DirectoryOffset { resource: resource.to_string() });
            }
            let entries = machine.driver.list(path).await.map_err(remote)?;
            let items = entries
                .into_iter()
                .filter_map(|entry| {
                    let kind = match entry.kind {
                        FileType::File => ListType::File,
                        FileType::Directory => ListType::Directory,
                        FileType::Symlink => ListType::Symlink,
                        FileType::Other => return None,
                    };
                    Some((entry.name, kind))
                })
                .collect();
            // Entries end in this server's separator, as upstream lists with its own `path.sep`.
            return Ok(list(items, page, std::path::MAIN_SEPARATOR));
        }
        Err(error) => return Err(remote(error)),
    };
    let rules = machine.rules();
    let name = FileName { uri: file_uri(Path::new(path)), name: rules.basename(path) };
    let offset = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(first.len() as u64));
    let mut first = Some(first);
    let driver = machine.driver.clone();
    let file = path.to_string();
    let range = |length: usize| {
        let first = first.take();
        let (driver, file, offset) = (driver.clone(), file.clone(), offset.clone());
        async move {
            if let Some(first) = first {
                return Ok(first);
            }
            let at = offset.load(std::sync::atomic::Ordering::SeqCst);
            let (_, bytes) = driver.read(&file, Some((at, length as u64))).await.map_err(|e| std::io::Error::other(e.to_string()))?;
            offset.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::SeqCst);
            Ok(bytes)
        }
    };
    let whole = || async { machine.read_all(path).await.map_err(remote) };
    read_file(range, info.size, whole, name, resource, page).await
}

/// The file half of `ReadToolFileSystem.read`: `range(length)` reads the next `length` bytes of the file in order
/// and `size` is its length.
async fn read_file<R, W>(
    mut range: impl FnMut(usize) -> R,
    size: u64,
    whole: impl FnOnce() -> W,
    name: FileName,
    resource: &str,
    page: Page,
) -> Result<ReadOutput, ReadError>
where
    R: std::future::Future<Output = std::io::Result<Vec<u8>>>,
    W: std::future::Future<Output = Result<Vec<u8>, ReadError>>,
{
    let first = range(FIRST_CHUNK).await.map_err(io_error)?;
    // 2.4.6 (#68388): the audio and video formats Gemini documents are read as media too.
    if let Some(media) = crate::mime::detect_media(&first).filter(|media| MEDIA_MIMES.contains(media) || crate::mime::is_audio_video(media)) {
        if size > MAX_MEDIA_INGEST_BYTES {
            return Err(ReadError::MediaLimit { resource: resource.to_string() });
        }
        return Ok(ReadOutput::Media { uri: name.uri, mime: media.to_string(), name: name.name, bytes: whole().await? });
    }
    let paged = size as usize > MAX_READ_BYTES || page.offset.is_some() || page.limit.is_some();
    if !paged {
        if first.contains(&0) {
            return Err(ReadError::Binary { resource: resource.to_string() });
        }
        // Small files are whole unless they exceed the default line or byte limit (#63810); a final separator ends
        // the last physical line and stays in the content. Lines are never cut (2.4.3, #66927).
        let content = text_decode(&first);
        let lines = content.split('\n').count();
        let count = if content.ends_with('\n') || content.is_empty() { lines - 1 } else { lines };
        if count <= MAX_READ_LINES && content.len() <= MAX_READ_BYTES {
            return Ok(ReadOutput::Text { content, offset: 1, line_count: count, next: None, oversized: None });
        }
    }
    if first.len() as u64 >= size {
        return complete_page(resource, &first, page);
    }

    let offset = page.start();
    let limit = page.lines();
    let mut chunk = first.len();
    let mut bytes = first;
    let mut newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    let mut ended = false;
    loop {
        let eof = ended || bytes.len() as u64 >= size;
        let total = line_count(newlines, bytes.last().copied());
        if eof && offset > total as i64 {
            let skipped = total.saturating_sub(page.tail());
            // Decode from the newline ending the last skipped line, so a byte order mark starting the tail stays
            // content. That empty first line is never in the tail.
            let start = text_offset(&bytes, skipped).saturating_sub(1);
            let Some(tail) = text_page(&bytes[start..], true, page) else {
                return Err(ReadError::Failed("Read page did not settle for a complete file".into()));
            };
            return make_text_page(resource, tail.shift(skipped.saturating_sub(1)), bytes.contains(&0));
        }
        if eof || (offset > 0 && newlines as i64 >= offset - 1) {
            // A negative offset only resolves at EOF, counting back from the last line.
            let from = if offset < 0 { (total as i64 + offset + 1).max(1) as usize } else { offset as usize };
            let start = text_offset(&bytes, from - 1);
            // Decode only the requested lines plus one byte, enough to tell whether more follow.
            let end = bytes.len().min(text_offset(&bytes, from - 1 + limit) + 1);
            let eof_page = eof && end == bytes.len();
            if let Some(result) = text_page(&bytes[start..end], eof_page, Page { offset: None, limit: Some(limit) }) {
                let translated = PageResult { consumed: start + result.consumed, ..result.shift(from - 1) };
                let binary = bytes[..translated.consumed.min(bytes.len())].contains(&0);
                return make_text_page(resource, translated, binary);
            }
        }
        // Grow only while skipping lines; keep page reads (including an unfinished selected line) small.
        let length = if offset > 0 && newlines as i64 >= offset - 1 {
            FIRST_CHUNK
        } else {
            FIRST_CHUNK.max((chunk * 4).min(MAX_SCAN_CHUNK))
        };
        let next = range(length.min(size.saturating_sub(bytes.len() as u64) as usize)).await.map_err(io_error)?;
        if next.is_empty() {
            ended = true;
            continue;
        }
        chunk = next.len();
        newlines += next.iter().filter(|&&b| b == b'\n').count();
        bytes.extend_from_slice(&next);
    }
}

/// `completePage`: a file whose first chunk holds all of it.
fn complete_page(resource: &str, bytes: &[u8], page: Page) -> Result<ReadOutput, ReadError> {
    let total = line_count(bytes.iter().filter(|&&b| b == b'\n').count(), bytes.last().copied());
    let page = match page.offset {
        Some(offset) if offset < 0 => Page { offset: Some((total as i64 + offset + 1).max(1)), ..page },
        _ => page,
    };
    let Some(result) = text_page(bytes, true, page) else {
        return Err(ReadError::Failed("Read page did not settle for a complete file".into()));
    };
    let binary = bytes[..result.consumed.min(bytes.len())].contains(&0);
    make_text_page(resource, result, binary)
}

/// The in-memory files a `skill://` read sees (upstream writes them to a memory driver): `SKILL.md` and the
/// skill's virtual files, by path from the skill's root.
pub struct VirtualFiles {
    files: Vec<(String, Vec<u8>)>,
}

impl VirtualFiles {
    pub fn new(content: &str, extra: &[(String, String)]) -> Self {
        let mut files = vec![("SKILL.md".to_string(), content.as_bytes().to_vec())];
        for (rel, text) in extra {
            match files.iter_mut().find(|(p, _)| p == rel) {
                Some(slot) => slot.1 = text.as_bytes().to_vec(),
                None => files.push((rel.clone(), text.as_bytes().to_vec())),
            }
        }
        VirtualFiles { files }
    }

    /// Files by path from the skill's root, as loaded.
    pub fn from_files(files: Vec<(String, Vec<u8>)>) -> Self {
        VirtualFiles { files }
    }

    /// The directory `dir` ("" for the root): its children, or `None` when no file lies under it.
    fn list(&self, dir: &str) -> Option<Vec<(String, ListType)>> {
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let mut out: Vec<(String, ListType)> = Vec::new();
        let mut found = dir.is_empty();
        for (path, _) in &self.files {
            let Some(rest) = path.strip_prefix(&prefix) else { continue };
            found = true;
            let (name, kind) = match rest.split_once('/') {
                Some((name, _)) => (name, ListType::Directory),
                None => (rest, ListType::File),
            };
            if !out.iter().any(|(n, _)| n == name) {
                out.push((name.to_string(), kind));
            }
        }
        found.then_some(out)
    }

    /// `ReadToolFileSystem.read` over the memory driver; `target` is `/` or `/<path>`.
    pub fn read(&self, target: &str, resource: &str, page: Page) -> Result<ReadOutput, ReadError> {
        let rel = target.trim_start_matches('/');
        if let Some((_, bytes)) = self.files.iter().find(|(p, _)| p == rel) {
            let base = rel.rsplit('/').next().unwrap_or(rel);
            let name = FileName { uri: resource.to_string(), name: base.to_string() };
            let whole = bytes.clone();
            let mut reader = std::io::Cursor::new(bytes.as_slice());
            return futures::executor::block_on(read_file(
                |length| std::future::ready(read_range(&mut reader, length)),
                bytes.len() as u64,
                move || std::future::ready(Ok(whole)),
                name,
                resource,
                page,
            ));
        }
        let Some(items) = self.list(rel) else { return Err(ReadError::NotFound) };
        if page.offset.is_some_and(|o| o < 0) {
            return Err(ReadError::DirectoryOffset { resource: resource.to_string() });
        }
        Ok(list(items, page, '/'))
    }
}

/// `size(bytes)` of a line too large for a page.
fn size_text(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// `tooLarge(line, next)`: a script gets exact file text, so a line too large for a page fails its read instead.
fn too_large(line: &Oversized, next: Option<usize>) -> String {
    let mut message = format!(
        "Line {} is {}, more than the {} one read returns, so it isn't shown.",
        line.line,
        size_text(line.bytes),
        size_text(MAX_READ_BYTES)
    );
    if let Some(next) = next {
        message.push_str(&format!(" Continue reading with offset: {next}."));
    }
    message
}

/// `mediaKind`: how a read media file is named in its success line.
fn media_kind(mime: &str) -> &'static str {
    if mime == "application/pdf" {
        "PDF"
    } else if mime.starts_with("audio/") {
        "Audio"
    } else if mime.starts_with("video/") {
        "Video"
    } else {
        "Image"
    }
}

/// `toModelContent(path, offset, output)`.
pub fn to_model_content(path: &str, offset: Option<i64>, output: &ReadOutput) -> Vec<ToolContent> {
    let continuation = |next: &Option<usize>| next.map(|next| format!("[Output truncated. Continue reading with offset: {next}]"));
    match output {
        ReadOutput::Media { mime, bytes, .. } => vec![
            // The path and type go with the bytes, so a model that sees only the text still knows what it read (2.6.4,
            // #72418).
            ToolContent::Text { text: format!("{} read successfully: {path} [{mime}]", media_kind(mime)) },
            ToolContent::File {
                uri: format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)),
                mime: mime.clone(),
                name: Some(path.to_string()),
            },
        ],
        ReadOutput::Directory { entries, next } => {
            let start = offset.filter(|o| *o != 0).unwrap_or(1);
            let mut lines = vec![if entries.is_empty() {
                format!("Read directory {path}, 0 entries")
            } else {
                format!("Read directory {path}, entries {start}-{}", start + entries.len() as i64 - 1)
            }];
            lines.extend(entries.iter().cloned());
            lines.extend(continuation(next));
            vec![ToolContent::Text { text: lines.join("\n") }]
        }
        ReadOutput::Text { offset: start, oversized: Some(Oversized { line, bytes, excerpt }), next, .. } => {
            let past_end = offset.is_some_and(|o| (*start as i64) < o);
            let mut header = format!("Read file {path}, line {line}");
            if let Some(offset) = offset.filter(|_| past_end) {
                let unit = if *line == 1 { "line" } else { "lines" };
                header.push_str(&format!(" (offset {offset} is past the end; the file has {line} {unit})"));
            }
            let mut lines = vec![
                header,
                format!("{line}: [line {line} is {}; only its first 2,000 characters are shown below]", size_text(*bytes)),
                excerpt.clone(),
            ];
            lines.extend(continuation(next));
            vec![ToolContent::Text { text: lines.join("\n") }]
        }
        ReadOutput::Text { content, offset: start, line_count, next, .. } => {
            let start = *start;
            let items: Vec<&str> = if *line_count == 0 { Vec::new() } else { content.split('\n').take(*line_count).collect() };
            // A page that starts before the requested offset is the file's tail, returned for an offset past the end.
            let total = (start + items.len()) as i64 - 1;
            let past_end = offset.is_some_and(|o| (start as i64) < o);
            let mut header = if items.is_empty() {
                format!("Read file {path}, 0 lines")
            } else {
                format!("Read file {path}, lines {start}-{total}")
            };
            if let Some(offset) = offset.filter(|_| past_end) {
                let unit = if total == 1 { "line" } else { "lines" };
                header.push_str(&format!(" (offset {offset} is past the end; the file has {total} {unit})"));
            }
            let mut lines = vec![header];
            lines.extend(items.iter().enumerate().map(|(i, l)| format!("{}: {l}", start + i)));
            lines.extend(continuation(next));
            vec![ToolContent::Text { text: lines.join("\n") }]
        }
    }
}

#[derive(Deserialize)]
struct Input {
    path: String,
    offset: Option<i64>,
    limit: Option<usize>,
}

pub struct ReadTool;

fn canonical(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    name.nfc()
        .map(|c| match c {
            '\u{00a0}' | '\u{202f}' => ' ',
            '\u{2018}' | '\u{2019}' => '\'',
            other => other,
        })
        .collect()
}

fn alternate_path(absolute: &Path) -> Option<PathBuf> {
    let base = canonical(&absolute.file_name()?.to_string_lossy());
    let dir = util::dirname(absolute);
    let matches: Vec<String> = list_dir(&dir)
        .ok()?
        .into_iter()
        .filter(|(name, kind)| *kind == ListType::File && canonical(name) == base)
        .map(|(name, _)| name)
        .collect();
    if matches.len() != 1 {
        return None;
    }
    Some(dir.join(&matches[0]))
}

/// The environment's directory listing, classified like upstream's `listing`: `ENOENT`/`ENOTDIR` mean the folder
/// is missing, anything else (a file, a permission error) is unknown.
enum Listing {
    Found(Vec<String>),
    Missing,
    Unknown,
}

fn listing(path: &Path) -> Listing {
    let missing = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(20);
    match std::fs::metadata(path) {
        Err(e) if missing(&e) => return Listing::Missing,
        Err(_) => return Listing::Unknown,
        Ok(m) if !m.is_dir() => return Listing::Unknown,
        Ok(_) => {}
    }
    match std::fs::read_dir(path) {
        Ok(entries) => Listing::Found(entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()),
        Err(e) if missing(&e) => Listing::Missing,
        Err(_) => Listing::Unknown,
    }
}

/// Node's `path.extname` of a file name (its `preDotState` scan): from the last `.`, except for names like
/// `.bashrc` and `..`.
fn extname(name: &str) -> &str {
    let bytes = name.as_bytes();
    let mut start_dot: Option<usize> = None;
    let mut pre_dot_state = 0i8;
    for index in (0..bytes.len()).rev() {
        if bytes[index] == b'.' {
            if start_dot.is_none() {
                start_dot = Some(index);
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot.is_some() {
            pre_dot_state = -1;
        }
    }
    match start_dot {
        Some(dot) if pre_dot_state != 0 && !(pre_dot_state == 1 && dot + 1 == bytes.len() && dot == 1) => &name[dot..],
        _ => "",
    }
}

/// `stem(name)`: the name without its extension, or the whole name when that would leave nothing.
fn stem(name: &str) -> &str {
    let base = &name[..name.len() - extname(name).len()];
    if base.is_empty() { name } else { base }
}

/// Levenshtein distance over UTF-16 code units (`editDistance`).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut current = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            current[j] = (previous[j] + 1).min(current[j - 1] + 1).min(previous[j - 1] + usize::from(a[i - 1] != b[j - 1]));
        }
        previous = current;
    }
    previous[b.len()]
}

/// Ranks a folder's entries against a missing name: same name ignoring case, then same stem with another
/// extension, then one containing the other, then a typo in the stem (`similar`).
fn similar(names: &[String], requested: &str) -> Vec<String> {
    let name = requested.to_lowercase();
    let wanted = stem(&name);
    let wanted_len = js::utf16_len(wanted);
    let typos = if wanted_len < 3 {
        0
    } else if wanted_len < 5 {
        1
    } else {
        2
    };
    let tier = |candidate: &str| -> Option<u8> {
        if candidate == name {
            return Some(1);
        }
        // Names that only differ in look-alike characters are what alternatePath recovers or deliberately skips.
        if canonical(candidate) == canonical(&name) {
            return None;
        }
        let found = stem(candidate);
        if found == wanted {
            return Some(2);
        }
        let found_len = js::utf16_len(found);
        if found_len.min(wanted_len) >= 3
            && (candidate.contains(name.as_str()) || name.contains(candidate) || found.contains(wanted) || wanted.contains(found))
        {
            return Some(3);
        }
        // Folders can be huge, so skip the distance when the lengths alone rule out a typo.
        if typos > 0 && found_len.abs_diff(wanted_len) <= typos && edit_distance(found, wanted) <= typos {
            return Some(4);
        }
        None
    };
    let mut ranked: Vec<(&String, u8, usize)> = names
        .iter()
        .filter(|entry| entry.as_str() != requested)
        .filter_map(|entry| {
            let lower = entry.to_lowercase();
            tier(&lower).map(|rank| (entry, rank, edit_distance(&lower, &name)))
        })
        .collect();
    ranked.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)).then_with(|| js::locale_compare(a.0, b.0)));
    ranked.into_iter().take(3).map(|(entry, _, _)| entry.clone()).collect()
}

/// Node's `path.isAbsolute` for the platform.
fn is_absolute(input: &str) -> bool {
    Path::new(input).is_absolute() || (cfg!(windows) && (input.starts_with('/') || input.starts_with('\\')))
}

/// A path written from the wrong root, such as /Users/me/src/a.ts for a location at /Users/me/repo, usually means
/// <location>/src/a.ts, so check that one path and nothing else (`reroot`).
async fn reroot(ctx: &ToolContext, input: &str, requested: &Target) -> Vec<String> {
    let root = &ctx.directory;
    let parent = util::dirname(root);
    if util::contains(root, &requested.absolute) || !util::contains(&parent, &requested.absolute) {
        return Vec::new();
    }
    let candidate = root.join(util::relative(&parent, &requested.absolute));
    let target = file_access::resolve(ctx, &candidate.to_string_lossy(), None);
    if std::fs::metadata(&target.absolute).is_err() {
        return Vec::new();
    }
    let request = ctx.permission("read", vec![target.resource.clone()], Some(vec!["*".into()]), None);
    if !ctx.host.permission_allows(request).await {
        return Vec::new();
    }
    vec![if is_absolute(input) || input.starts_with("~/") { target.absolute.to_string_lossy().into_owned() } else { target.resource }]
}

/// `alternatePath` on a machine: the one file in the same folder whose name differs only in look-alike characters.
async fn alternate_remote(machine: &MachineEnv, absolute: &str) -> Option<String> {
    let rules = machine.rules();
    let base = canonical(&rules.basename(absolute));
    let dir = rules.dirname(absolute);
    let entries = machine.driver.list(&dir).await.ok()?;
    let matches: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry.kind == oc_machine::wire::FileType::File && canonical(&entry.name) == base)
        .map(|entry| entry.name)
        .collect();
    if matches.len() != 1 {
        return None;
    }
    Some(rules.join(&dir, &matches[0]))
}

/// `listing` through a machine's files: a missing folder, its names, or unknown.
async fn listing_remote(machine: &MachineEnv, path: &str) -> Listing {
    match machine.driver.list(path).await {
        Ok(entries) => Listing::Found(entries.into_iter().map(|entry| entry.name).collect()),
        Err(oc_machine::driver::FileError::NotFound { .. }) => Listing::Missing,
        Err(_) => Listing::Unknown,
    }
}

/// `missing` for a machine's path: its folders are the machine's, by its own path rules, and nothing is rerooted.
async fn missing_remote(machine: &MachineEnv, input: &str, absolute: &str) -> ToolError {
    let rules = machine.rules();
    let folder = rules.dirname(absolute);
    match listing_remote(machine, &folder).await {
        Listing::Missing => {
            let mut child = folder.clone();
            let mut parent = rules.dirname(&folder);
            while parent != child {
                match listing_remote(machine, &parent).await {
                    Listing::Unknown => break,
                    Listing::Found(names) => {
                        let suggestions: Vec<String> =
                            similar(&names, &rules.basename(&child)).into_iter().map(|entry| rules.join(&parent, &entry)).collect();
                        let mut parts = vec![
                            format!("File not found: {input}"),
                            format!("The folder {child} does not exist. The nearest folder that does is {parent}."),
                        ];
                        parts.extend(did_you_mean(&suggestions));
                        return ToolError::new(parts.join("\n\n"));
                    }
                    Listing::Missing => {
                        child = parent.clone();
                        parent = rules.dirname(&parent);
                    }
                }
            }
            ToolError::new(format!("File not found: {input}"))
        }
        listing => {
            let suggestions: Vec<String> = match listing {
                Listing::Found(names) => {
                    similar(&names, &rules.basename(input)).into_iter().map(|entry| rules.join(&rules.dirname(input), &entry)).collect()
                }
                _ => Vec::new(),
            };
            let mut parts = vec![format!("File not found: {input}")];
            parts.extend(did_you_mean(&suggestions));
            ToolError::new(parts.join("\n\n"))
        }
    }
}

/// The largest instruction file loaded; anything larger is not guidance (`SessionInstructions.MAX_BYTES`).
pub const MAX_INSTRUCTION_BYTES: u64 = 512 * 1024;

/// `SessionInstructions.discover` for a machine's read: walks up the machine's folders from the read target, stopping
/// before the session's cwd there and at the machine's home when the target is inside it, and loads the first
/// instruction file of each folder through the machine's files (2.4.5, #67038).
async fn discover_remote(ctx: &ToolContext, machine: &MachineEnv, absolute: &str, is_directory: bool) {
    let rules = machine.rules();
    let names = instruction_filenames(ctx.config.instructions_claude);
    let resolved = rules.resolve(absolute, "");
    let start = if is_directory { resolved.clone() } else { rules.dirname(&resolved) };
    let exclusive = ctx.host.environments().and_then(|envs| envs.cwd).filter(|cwd| cwd.environment == machine.id).map(|cwd| cwd.absolute);
    let inclusive = machine.home().ok().filter(|home| rules.contains(home, &start));
    let mut walked = Vec::new();
    let mut current = start;
    loop {
        if exclusive.as_ref().is_some_and(|stop| rules.contains(&current, stop)) {
            break;
        }
        walked.push(current.clone());
        if inclusive.as_ref().is_some_and(|home| rules.contains(home, &current) && rules.contains(&current, home)) {
            break;
        }
        let parent = rules.dirname(&current);
        if parent == current {
            break;
        }
        current = parent;
    }
    let mut files = Vec::new();
    for dir in walked {
        // The read file itself, when it is the folder's own instructions, is neither loaded again nor replaced.
        if !is_directory && rules.join(&dir, names[0]) == resolved {
            continue;
        }
        for name in names {
            let candidate = rules.join(&dir, name);
            if !is_directory && candidate == resolved {
                continue;
            }
            match machine.driver.read(&candidate, Some((0, MAX_INSTRUCTION_BYTES + 1))).await {
                Ok((info, bytes)) if info.size <= MAX_INSTRUCTION_BYTES && bytes.len() as u64 <= MAX_INSTRUCTION_BYTES => {
                    files.push((oc_machine::path::format(&machine.id, &candidate), String::from_utf8_lossy(&bytes).into_owned()));
                    break;
                }
                _ => continue,
            }
        }
    }
    if !files.is_empty() {
        let _ = ctx.host.load_instruction_files(&ctx.session_id, files).await;
    }
}

fn did_you_mean(suggestions: &[String]) -> Option<String> {
    (!suggestions.is_empty()).then(|| format!("Did you mean one of these?\n{}", suggestions.iter().take(3).cloned().collect::<Vec<_>>().join("\n")))
}

/// A missing folder usually means a removed worktree, a moved directory, or a relative path resolved from the
/// wrong place, so name the first missing folder and its nearest existing parent.
fn missing_folder(input: &str, folder: &Path, moved: Vec<String>) -> ToolError {
    let mut child = folder.to_path_buf();
    let mut parent = util::dirname(folder);
    while parent != child {
        match listing(&parent) {
            Listing::Unknown => break,
            Listing::Found(names) => {
                let child_name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut suggestions = moved;
                suggestions.extend(similar(&names, &child_name).into_iter().map(|entry| parent.join(entry).to_string_lossy().into_owned()));
                let mut parts = vec![
                    format!("File not found: {input}"),
                    format!("The folder {} does not exist. The nearest folder that does is {}.", child.display(), parent.display()),
                ];
                parts.extend(did_you_mean(&suggestions));
                return ToolError::new(parts.join("\n\n"));
            }
            Listing::Missing => {
                child = parent.clone();
                parent = util::dirname(&parent);
            }
        }
    }
    let mut parts = vec![format!("File not found: {input}")];
    parts.extend(did_you_mean(&moved));
    ToolError::new(parts.join("\n\n"))
}

/// `missing`: the not-found failure with the suggestions that might be meant (the rerooted path first).
fn missing_with(input: &str, absolute: &Path, moved: Vec<String>) -> ToolError {
    let folder = util::dirname(absolute);
    let mut suggestions = moved;
    match listing(&folder) {
        Listing::Missing => return missing_folder(input, &folder, suggestions),
        Listing::Found(names) => {
            let input_dir = util::dirname_str(input);
            // Node's `path` is win32's on Windows: `\` separates there too.
            let (name, join): (String, fn(&str, &str) -> String) = if cfg!(windows) {
                let name = Path::new(input).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                (name, |dir, entry| Path::new(dir).join(entry).to_string_lossy().into_owned())
            } else {
                (util::basename(input), util::join_str)
            };
            suggestions.extend(similar(&names, &name).into_iter().map(|entry| join(&input_dir, &entry)));
        }
        Listing::Unknown => {}
    }
    let mut parts = vec![format!("File not found: {input}")];
    parts.extend(did_you_mean(&suggestions));
    ToolError::new(parts.join("\n\n"))
}

async fn missing(ctx: &ToolContext, input: &str, requested: &Target) -> ToolError {
    let moved = reroot(ctx, input, requested).await;
    missing_with(input, &requested.absolute, moved)
}

fn map_read_error(error: ReadError, input_path: &str) -> ToolError {
    if let ReadError::Machine(message) = error {
        return crate::environment::machine_error(format!("Unable to read {input_path}"), crate::environment::Failed::machine(message));
    }
    match &error {
        ReadError::Binary { .. } | ReadError::MediaLimit { .. } | ReadError::PathKind { .. } | ReadError::DirectoryOffset { .. } => {
            let message = error.message();
            ToolError::with_cause(message.clone(), ErrorCause::Error(message))
        }
        other => ToolError::with_cause(format!("Unable to read {input_path}"), ErrorCause::Error(other.message())),
    }
}

/// `SkillDiscovery.isSafeSegment`.
fn safe_segment(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains('/') && !value.contains('\\') && !value.contains('\0')
}

/// A parsed `skill://<id>[/<file>]` URI: the skill, the file's path in its memory filesystem, and the canonical URI
/// that permission rules match (so `skill://id/file/` can't slip past a rule for `skill://id/file`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SkillUri {
    pub(crate) id: String,
    target: String,
    uri: String,
}

/// `Skill.parseAddress`: `None` for anything but a safe `skill://<id>[/<file>]` URI.
pub(crate) fn parse_skill_uri(value: &str) -> Option<SkillUri> {
    let trimmed = value.strip_prefix("skill://")?.trim_end_matches('/');
    let (id, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
    if !safe_segment(id) || (!rest.is_empty() && !rest.split('/').all(safe_segment)) {
        return None;
    }
    Some(SkillUri {
        id: id.to_string(),
        target: format!("/{rest}"),
        uri: if rest.is_empty() { format!("skill://{id}") } else { format!("skill://{id}/{rest}") },
    })
}

/// `InstructionDiscovery.filenames`: CLAUDE.md stands in for AGENTS.md in a directory that has none.
pub fn instruction_filenames(claude: bool) -> &'static [&'static str] {
    if claude { &["AGENTS.md", "CLAUDE.md"] } else { &["AGENTS.md"] }
}

/// `InstructionDiscovery.preferAgents`: drops each CLAUDE.md whose directory also has an AGENTS.md among `found`.
pub fn prefer_agents(found: Vec<PathBuf>) -> Vec<PathBuf> {
    let agents: Vec<PathBuf> = found.iter().filter(|f| f.file_name().is_some_and(|n| n == "AGENTS.md")).cloned().collect();
    found
        .into_iter()
        .filter(|file| file.file_name().is_none_or(|n| n != "CLAUDE.md") || !agents.contains(&util::dirname(file).join("AGENTS.md")))
        .collect()
}

/// Discover nested AGENTS.md (or CLAUDE.md, with `claude`) files between the read target and the Location root.
fn discover_agents(target: &Path, directory: &Path, listing: bool, claude: bool) -> Vec<PathBuf> {
    let resolved = PathBuf::from(crate::file_mutation::fs_resolve(target));
    let root = PathBuf::from(crate::file_mutation::fs_resolve(directory));
    let mut current = if listing { resolved.clone() } else { util::dirname(&resolved) };
    let mut found = Vec::new();
    loop {
        for name in instruction_filenames(claude) {
            let candidate = current.join(name);
            if candidate.is_file() {
                found.push(candidate);
            }
        }
        if current == root {
            break;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => break,
        }
    }
    prefer_agents(found)
        .into_iter()
        .map(|f| PathBuf::from(crate::file_mutation::fs_resolve(&f)))
        .filter(|file| !util::contains(&util::dirname(file), &root) && *file != resolved)
        .collect()
}

fn result(shown: &str, offset: Option<i64>, output: ReadOutput, codemode: bool) -> Result<ToolResult, ToolError> {
    if let ReadOutput::Text { oversized: Some(line), next, .. } = &output
        && codemode
    {
        return Err(ToolError::new(too_large(line, *next)));
    }
    let truncated = match &output {
        ReadOutput::Media { .. } => false,
        ReadOutput::Text { next, oversized, .. } => next.is_some() || oversized.is_some(),
        ReadOutput::Directory { next, .. } => next.is_some(),
    };
    Ok(ToolResult {
        content: to_model_content(shown, offset, &output),
        output: Some(output.to_json()),
        metadata: Some(meta(vec![("truncated", Value::Bool(truncated))])),
    })
}

impl ReadTool {
    /// A read of a machine's file (`machines` on): through the machine's own files and path rules, recovering a
    /// look-alike name in the same folder, and then the AGENTS.md files above it on that machine.
    async fn read_on(&self, ctx: &ToolContext, input: &Input, page: Page, requested: Target, machine: &MachineEnv) -> Result<ToolResult, ToolError> {
        let leaf = format!("Unable to read {}", input.path);
        let rules = machine.rules();
        let (output, target, shown) = match read_remote(machine, &requested.path(), &requested.resource, page).await {
            Ok(output) => (output, requested.clone(), input.path.clone()),
            Err(ReadError::NotFound) => {
                let Some(alternate) = alternate_remote(machine, &requested.path()).await else {
                    return Err(missing_remote(machine, &input.path, &requested.path()).await);
                };
                let target = file_access::authorize_read_at(ctx, &alternate, Some(&requested)).await.map_err(|e| e.into_tool_error(leaf.clone()))?;
                let read_again = match &target.machine {
                    Some(machine) => read_remote(machine, &target.path(), &target.resource, page).await,
                    None => read(&target.absolute, &target.resource, page),
                };
                match read_again {
                    Ok(ReadOutput::Directory { .. }) | Err(ReadError::NotFound) => return Err(missing_remote(machine, &input.path, &requested.path()).await),
                    // Shown as written, by the rules of the machine the file is on.
                    Ok(output) => (output, target, rules.join(&rules.dirname(&input.path), &rules.basename(&alternate))),
                    Err(error) => return Err(map_read_error(error, &input.path)),
                }
            }
            Err(error) => return Err(map_read_error(error, &input.path)),
        };
        // Discovery failures never fail the read.
        if let Some(machine) = &target.machine {
            discover_remote(ctx, machine, &target.path(), matches!(output, ReadOutput::Directory { .. })).await;
        }
        result(&shown, input.offset, output, ctx.codemode)
    }

    /// A `skill://` URI reads the skill's in-memory files after the `skill` and `read` approvals; nothing is
    /// discovered around it.
    async fn read_skill(&self, input: &Input, ctx: &ToolContext, page: Page) -> Result<ToolResult, ToolError> {
        let leaf = format!("Unable to read {}", input.path);
        let not_found = || ToolError::new(format!("File not found: {}", input.path));
        let Some(parsed) = parse_skill_uri(&input.path) else { return Err(not_found()) };
        let skill = match ctx.host.get_skill(&parsed.id).await {
            Ok(Some(skill)) if skill.path.to_string_lossy().starts_with("skill://") => skill,
            Ok(_) => return Err(not_found()),
            Err(message) => return Err(ToolError::with_cause(leaf, ErrorCause::Error(message))),
        };
        let (resources, save) = skill.approval();
        super::assert(ctx, "skill", resources, Some(save), None).await.map_err(super::perm(leaf.clone()))?;
        super::assert(ctx, "read", vec![parsed.uri.clone()], Some(vec!["*".into()]), None).await.map_err(super::perm(leaf))?;
        // Only the requested file is loaded (an MCP skill's files load on demand); the rest stay empty, which is enough
        // for directory listings.
        let requested = parsed.target.trim_start_matches('/');
        let mut files: Vec<(String, Vec<u8>)> = vec![("SKILL.md".to_string(), Vec::new())];
        for (file, _) in &skill.files {
            if !files.iter().any(|(path, _)| path == file) {
                files.push((file.clone(), Vec::new()));
            }
        }
        if let Some(slot) = files.iter_mut().find(|(path, _)| path == requested) {
            slot.1 = match ctx.host.skill_file(&skill, requested).await {
                Ok(bytes) => bytes,
                Err(crate::host::SkillFileError::Load(message)) => return Err(ToolError::new(format!("Unable to read {}: {message}", input.path))),
                Err(crate::host::SkillFileError::NotFound) => return Err(not_found()),
            };
        }
        let output = match VirtualFiles::from_files(files).read(&parsed.target, &input.path, page) {
            Ok(output) => output,
            Err(ReadError::NotFound) => return Err(not_found()),
            Err(error) => return Err(map_read_error(error, &input.path)),
        };
        result(&input.path, input.offset, output, ctx.codemode)
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn options(&self) -> ToolOptions {
        ToolOptions::direct()
    }

    fn definition(&self, _ctx: &DefinitionContext) -> ToolDefinition {
        super::definition("read", DESCRIPTION, include_str!("../../schemas/read.json"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let input: Input = decode(input)?;
        if input.limit == Some(0) {
            return Err(ToolError::new("Limit must be a positive integer"));
        }
        let page = Page { offset: input.offset, limit: input.limit };
        if input.path.starts_with("skill://") {
            return self.read_skill(&input, &ctx, page).await;
        }
        let leaf = format!("Unable to read {}", input.path);
        let requested = file_access::authorize_read_at(&ctx, &input.path, None).await.map_err(|e| e.into_tool_error(leaf.clone()))?;
        if let Some(machine) = requested.machine.clone() {
            return self.read_on(&ctx, &input, page, requested, &machine).await;
        }
        let (output, target, shown): (ReadOutput, Target, String) = match read(&requested.absolute, &requested.resource, page) {
            Ok(output) => (output, requested.clone(), input.path.clone()),
            Err(ReadError::NotFound) => {
                let Some(alternate) = alternate_path(&requested.absolute) else {
                    return Err(missing(&ctx, &input.path, &requested).await);
                };
                let target = file_access::authorize_read_at(&ctx, &alternate.to_string_lossy(), Some(&requested))
                    .await
                    .map_err(|e| e.into_tool_error(leaf.clone()))?;
                let read_again = match &target.machine {
                    None => read(&target.absolute, &target.resource, page),
                    Some(machine) => read_remote(machine, &target.path(), &target.resource, page).await,
                };
                match read_again {
                    Ok(ReadOutput::Directory { .. }) | Err(ReadError::NotFound) => return Err(missing(&ctx, &input.path, &requested).await),
                    Ok(output) => {
                        let shown = util::join_str(&util::dirname_str(&input.path), &util::basename(&alternate.to_string_lossy()));
                        (output, target, shown)
                    }
                    Err(error) => return Err(map_read_error(error, &input.path)),
                }
            }
            Err(error) => return Err(map_read_error(error, &input.path)),
        };
        if target.external_directory.is_none() {
            let candidates = discover_agents(&target.absolute, &ctx.directory, matches!(output, ReadOutput::Directory { .. }), ctx.config.instructions_claude);
            if !candidates.is_empty() {
                let _ = ctx.host.load_instructions(&ctx.session_id, candidates).await;
            }
        }
        result(&shown, input.offset, output, ctx.codemode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(output: &ReadOutput, path: &str, offset: Option<i64>) -> String {
        match &to_model_content(path, offset, output)[0] {
            ToolContent::Text { text } => text.clone(),
            _ => panic!(),
        }
    }

    /// Writes `content` to `name` in `dir` and reads it like the tool would show it.
    fn lines_of(dir: &Path, name: &str, content: impl AsRef<[u8]>, page: Page) -> Vec<String> {
        let file = dir.join(name);
        std::fs::write(&file, content).unwrap();
        let out = read(&file, name, page).unwrap();
        text(&out, name, page.offset).split('\n').map(String::from).collect()
    }

    fn numbered(lines: &[String], from: usize, to: usize) -> Vec<String> {
        lines[from - 1..to].iter().enumerate().map(|(i, l)| format!("{}: {l}", from + i)).collect()
    }

    /// `${index + 1}`.padEnd(width, fill)
    fn padded(count: usize, width: usize, fill: char) -> Vec<String> {
        (1..=count).map(|i| i.to_string()).map(|s| format!("{s}{}", fill.to_string().repeat(width - s.len()))).collect()
    }

    fn page(offset: Option<i64>, limit: Option<usize>) -> Page {
        Page { offset, limit }
    }

    #[test]
    fn small_file_unpaged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\ntwo\r\nthree\n").unwrap();
        let out = read(&file, "a.txt", Page::default()).unwrap();
        assert_eq!(text(&out, "a.txt", None), "Read file a.txt, lines 1-3\n1: one\n2: two\r\n3: three");
        std::fs::write(&file, "").unwrap();
        let out = read(&file, "a.txt", Page::default()).unwrap();
        assert_eq!(text(&out, "a.txt", None), "Read file a.txt, 0 lines");
    }

    #[test]
    fn paged_reading() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let body: String = (1..=10).map(|i| format!("line{i}\r\n")).collect();
        std::fs::write(&file, &body).unwrap();
        let out = read(&file, "a.txt", page(Some(3), Some(2))).unwrap();
        assert_eq!(
            text(&out, "a.txt", Some(3)),
            "Read file a.txt, lines 3-4\n3: line3\n4: line4\n[Output truncated. Continue reading with offset: 5]"
        );
        let out = read(&file, "a.txt", page(Some(9), None)).unwrap();
        assert_eq!(text(&out, "a.txt", Some(9)), "Read file a.txt, lines 9-10\n9: line9\n10: line10");
        let out = read(&file, "a.txt", page(Some(10), Some(1))).unwrap();
        assert!(matches!(out, ReadOutput::Text { next: None, .. }));
    }

    #[test]
    fn large_file_paging_across_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let body: String = (1..=60_000).map(|i| format!("row {i}\n")).collect();
        std::fs::write(&file, &body).unwrap();
        let out = read(&file, "big.txt", Page::default()).unwrap();
        let ReadOutput::Text { next, line_count, offset, .. } = &out else { panic!() };
        assert_eq!((*offset, *line_count, *next), (1, 2000, Some(2001)));
        let out = read(&file, "big.txt", page(Some(59_999), None)).unwrap();
        assert_eq!(text(&out, "big.txt", Some(59_999)), "Read file big.txt, lines 59999-60000\n59999: row 59999\n60000: row 60000");
        let out = read(&file, "big.txt", page(Some(70_000), Some(2))).unwrap();
        assert_eq!(
            text(&out, "big.txt", Some(70_000)),
            "Read file big.txt, lines 59999-60000 (offset 70000 is past the end; the file has 60000 lines)\n59999: row 59999\n60000: row 60000"
        );
    }

    /// tool-read-filesystem.test.ts "returns the last lines when the offset is past the end" (#62147).
    #[test]
    fn past_end_returns_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(
            lines_of(d, "short.txt", "one\ntwo\nthree\nfour\nfive\n", page(Some(9), Some(2))),
            ["Read file short.txt, lines 4-5 (offset 9 is past the end; the file has 5 lines)", "4: four", "5: five"]
        );
        assert_eq!(
            lines_of(d, "empty.txt", "", page(Some(5), None)),
            ["Read file empty.txt, 0 lines (offset 5 is past the end; the file has 0 lines)"]
        );
        // The 50 KB cap keeps the last 51 of 100 tail lines, still ending at the last line.
        let long = padded(1_800, 1_000, 'x');
        let tail = lines_of(d, "long.txt", long.join("\n"), page(Some(2_000), Some(2_000)));
        assert_eq!(
            [tail[0].clone(), tail.last().unwrap().clone()],
            [
                "Read file long.txt, lines 1750-1800 (offset 2000 is past the end; the file has 1800 lines)".to_string(),
                format!("1800: {}", long.last().unwrap()),
            ]
        );
    }

    /// "returns the last lines of a file larger than the first chunk when the offset is past the end".
    #[test]
    fn past_end_of_a_file_larger_than_the_first_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let lines = padded(3_000, 100, 'x');
        let expected = |from: usize| numbered(&lines, from, 3_000);
        let with = |header: &str, from: usize| [vec![header.to_string()], expected(from)].concat();
        assert_eq!(
            lines_of(d, "lf.txt", lines.join("\n") + "\n", page(Some(5_000), None)),
            with("Read file lf.txt, lines 2901-3000 (offset 5000 is past the end; the file has 3000 lines)", 2_901)
        );
        assert_eq!(
            lines_of(d, "unterminated.txt", lines.join("\n"), page(Some(3_001), None)),
            with("Read file unterminated.txt, lines 2901-3000 (offset 3001 is past the end; the file has 3000 lines)", 2_901)
        );
        assert_eq!(
            lines_of(d, "crlf.txt", lines.join("\r\n") + "\r\n", page(Some(3_001), Some(5))),
            with("Read file crlf.txt, lines 2996-3000 (offset 3001 is past the end; the file has 3000 lines)", 2_996)
        );
        assert_eq!(
            lines_of(d, "crlf-unterminated.txt", lines.join("\r\n"), page(Some(4_000), Some(1))),
            with("Read file crlf-unterminated.txt, lines 3000-3000 (offset 4000 is past the end; the file has 3000 lines)", 3_000)
        );
        // A mid-file byte order mark is line content, not a decoder signature.
        let marked: Vec<String> = lines.iter().enumerate().map(|(i, l)| if i == 2_900 { format!("\u{FEFF}{l}") } else { l.clone() }).collect();
        assert_eq!(lines_of(d, "bom.txt", marked.join("\n"), page(Some(3_001), None))[1], format!("2901: \u{FEFF}{}", lines[2_900]));

        let huge = lines_of(d, "huge-last.txt", format!("{}\n{}", lines[..10].join("\n"), "z".repeat(300 * 1024)), page(Some(12), None));
        assert_eq!(
            huge,
            [
                "Read file huge-last.txt, line 11 (offset 12 is past the end; the file has 11 lines)".to_string(),
                "11: [line 11 is 300 KB; only its first 2,000 characters are shown below]".to_string(),
                "z".repeat(2_000),
            ]
        );

        // Each line is 3001 bytes with its separator, so 17 of them fit in the 50 KB cap.
        let wide = padded(200, 3_000, 'w');
        let capped = lines_of(d, "wide.txt", wide.join("\n") + "\n", page(Some(201), None));
        assert_eq!(capped[0], "Read file wide.txt, lines 184-200 (offset 201 is past the end; the file has 200 lines)");
        let whole: Vec<String> = wide[183..].iter().enumerate().map(|(i, l)| format!("{}: {l}", 184 + i)).collect();
        assert_eq!(capped[1..], whole[..]);

        // Matches whole-file reads: a null byte anywhere in the file rejects a past-end read.
        let mut early = lines.join("\n").into_bytes();
        early[10] = 0;
        let file = d.join("early-nul.txt");
        std::fs::write(&file, early).unwrap();
        assert_eq!(read(&file, "early-nul.txt", page(Some(3_001), None)).unwrap_err(), ReadError::Binary { resource: "early-nul.txt".into() });
    }

    /// "starts a negative offset that many lines before the end" (#62147).
    #[test]
    fn negative_offset_counts_back_from_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let small = "one\ntwo\nthree\nfour\nfive\n";
        assert_eq!(lines_of(d, "small.txt", small, page(Some(-3), None)), ["Read file small.txt, lines 3-5", "3: three", "4: four", "5: five"]);
        assert_eq!(
            lines_of(d, "all.txt", small, page(Some(-50), None)),
            ["Read file all.txt, lines 1-5", "1: one", "2: two", "3: three", "4: four", "5: five"]
        );
        assert_eq!(
            lines_of(d, "limited.txt", small, page(Some(-4), Some(2))),
            ["Read file limited.txt, lines 2-3", "2: two", "3: three", "[Output truncated. Continue reading with offset: 4]"]
        );
        assert_eq!(lines_of(d, "crlf.txt", "one\r\ntwo\r\nthree\r\n", page(Some(-2), None)), ["Read file crlf.txt, lines 2-3", "2: two", "3: three"]);
        assert_eq!(lines_of(d, "unterminated.txt", "one\ntwo\nthree", page(Some(-1), None)), ["Read file unterminated.txt, lines 3-3", "3: three"]);
        assert_eq!(lines_of(d, "empty.txt", "", page(Some(-5), None)), ["Read file empty.txt, 0 lines"]);
    }

    /// "starts a negative offset from the end of a file larger than the first chunk".
    #[test]
    fn negative_offset_in_a_file_larger_than_the_first_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let lines = padded(3_000, 100, 'x');
        let with = |header: &str, from: usize, to: usize| [vec![header.to_string()], numbered(&lines, from, to)].concat();
        assert_eq!(lines_of(d, "lf.txt", lines.join("\n") + "\n", page(Some(-50), None)), with("Read file lf.txt, lines 2951-3000", 2_951, 3_000));
        let mut window = with("Read file window.txt, lines 2951-2960", 2_951, 2_960);
        window.push("[Output truncated. Continue reading with offset: 2961]".into());
        assert_eq!(lines_of(d, "window.txt", lines.join("\n") + "\n", page(Some(-50), Some(10))), window);
        assert_eq!(lines_of(d, "crlf.txt", lines.join("\r\n"), page(Some(-3), None)), with("Read file crlf.txt, lines 2998-3000", 2_998, 3_000));
        // 3000 lines of 101 bytes exceed the 50 KB cap, so reading from line 1 stops after 506 like any read.
        let whole = lines_of(d, "whole.txt", lines.join("\n") + "\n", page(Some(-5_000), None));
        assert_eq!(
            [&whole[0], &whole[whole.len() - 2], &whole[whole.len() - 1]],
            ["Read file whole.txt, lines 1-506", &format!("506: {}", lines[505]), "[Output truncated. Continue reading with offset: 507]"]
        );
        let wide = padded(200, 3_000, 'w');
        let clipped = lines_of(d, "wide.txt", wide.join("\n") + "\n", page(Some(-100), None));
        assert_eq!(
            [&clipped[0], clipped.last().unwrap()],
            ["Read file wide.txt, lines 101-117", "[Output truncated. Continue reading with offset: 118]"]
        );
        let huge = lines_of(d, "huge.txt", format!("{}\n{}", lines[..10].join("\n"), "z".repeat(300 * 1024)), page(Some(-20), None));
        let mut want = with("Read file huge.txt, lines 1-10", 1, 10);
        want.push("[Output truncated. Continue reading with offset: 11]".into());
        assert_eq!(huge, want);
    }

    /// A synthetic file of `size` bytes whose reads are recorded: `(page, (offset, length) of every read)`.
    fn synthetic(size: usize, slice: impl Fn(usize, usize) -> Vec<u8>, maximum: usize, page: Page) -> (ReadOutput, Vec<(usize, usize)>) {
        let mut calls = Vec::new();
        let mut position = 0;
        let name = FileName { uri: "file:///synthetic.txt".into(), name: "synthetic.txt".into() };
        let read = read_file(
            |length| {
                calls.push((position, length));
                let bytes = slice(position, length.min(maximum).min(size - position));
                position += bytes.len();
                std::future::ready(Ok(bytes))
            },
            size as u64,
            // Never called: a synthetic text file has no media.
            std::future::pending,
            name,
            "synthetic.txt",
            page,
        );
        let output = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(read).unwrap();
        (output, calls)
    }

    /// tool-read-filesystem.test.ts "ReadToolFileSystem scan ranges" (2.4.1, #65611): reads grow while skipping
    /// lines, up to 4 MiB, and stay at 256 KiB once the page is reached.
    #[test]
    fn scan_ranges() {
        let line = format!("{}\n", "x".repeat(127));
        let lines = |offset: usize, length: usize| line.as_bytes().iter().cycle().skip(offset % 128).take(length).copied().collect::<Vec<u8>>();
        for (page, offset, count, next, calls) in [
            (Page { offset: Some(163_741), limit: Some(10) }, 163_741, 10, Some(163_751), 7),
            (Page { offset: Some(-100), limit: None }, 163_741, 100, None, 7),
            (Page { offset: Some(163_841), limit: None }, 163_741, 100, None, 7),
            (Page { offset: Some(1), limit: Some(10) }, 1, 10, Some(11), 1),
        ] {
            let (output, reads) = synthetic(20 * 1024 * 1024, lines, usize::MAX, page);
            let content = vec!["x".repeat(127); count].join("\n");
            assert_eq!(output, ReadOutput::Text { content, offset, line_count: count, next, oversized: None }, "{page:?}");
            assert_eq!(reads.len(), calls, "{page:?}: {reads:?}");
            assert_eq!(reads[0], (0, 256 * 1024));
            assert!(reads.iter().all(|(_, length)| *length <= 4 * 1024 * 1024));
        }

        // Bounds reads to 256 KiB after reaching the requested page.
        let boundary = 1024 * 1024 + 256 * 1024;
        let marked = |offset: usize, length: usize| {
            let mut bytes = vec![b'x'; length];
            if offset < boundary && offset + length >= boundary {
                bytes[boundary - offset - 5..boundary - offset].copy_from_slice(b"\none\n");
            }
            bytes
        };
        let (output, reads) = synthetic(boundary + 2 * 256 * 1024 + 5, marked, usize::MAX, Page { offset: Some(2), limit: Some(2) });
        // Line 3 is too large for a page, so the page ends before it without reading the rest of it (2.4.3).
        assert_eq!(output, ReadOutput::Text { content: "one".into(), offset: 2, line_count: 1, next: Some(3), oversized: None });
        assert_eq!((reads[0].1, reads[1].1), (256 * 1024, 1024 * 1024));
        assert!(reads[2..].iter().all(|(_, length)| *length <= 256 * 1024), "{reads:?}");

        // Keeps scan requests at least 256 KiB after a short read.
        let content = format!("{}target\n", "x\n".repeat(4_000)).into_bytes();
        let size = content.len();
        let (output, reads) =
            synthetic(size, |offset, length| content[offset..offset + length].to_vec(), 1_024, Page { offset: Some(4_001), limit: Some(1) });
        assert_eq!(output, ReadOutput::Text { content: "target".into(), offset: 4_001, line_count: 1, next: None, oversized: None });
        assert!(reads.iter().all(|(offset, length)| offset + length == size || *length >= 256 * 1024), "{reads:?}");
    }

    /// "reads the end of a file many chunks long" (2.3.0, #63030).
    #[test]
    fn reads_the_end_of_a_file_many_chunks_long() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // 60,000 lines of 51 bytes span 12 chunks.
        let lines = padded(60_000, 50, 'x');
        let content = lines.join("\n") + "\n";
        let with = |header: &str, from: usize, to: usize| [vec![header.to_string()], numbered(&lines, from, to)].concat();
        assert_eq!(
            lines_of(d, "negative.txt", &content, page(Some(-5), None)),
            with("Read file negative.txt, lines 59996-60000", 59_996, 60_000)
        );
        assert_eq!(
            lines_of(d, "past.txt", &content, page(Some(70_000), Some(3))),
            with("Read file past.txt, lines 59998-60000 (offset 70000 is past the end; the file has 60000 lines)", 59_998, 60_000)
        );
        let mut deep = with("Read file deep.txt, lines 45000-45001", 45_000, 45_001);
        deep.push("[Output truncated. Continue reading with offset: 45002]".into());
        assert_eq!(lines_of(d, "deep.txt", &content, page(Some(45_000), Some(2))), deep);
        // Far from the end, a negative offset still reads from the line it counts back to.
        let mut far = with("Read file far.txt, lines 50001-50003", 50_001, 50_003);
        far.push("[Output truncated. Continue reading with offset: 50004]".into());
        assert_eq!(lines_of(d, "far.txt", &content, page(Some(-10_000), Some(3))), far);

        // A null byte in an earlier scanned chunk still marks the file as binary.
        let mut early = content.into_bytes();
        early[10] = 0;
        let file = d.join("early-nul.txt");
        std::fs::write(&file, &early).unwrap();
        assert!(matches!(read(&file, "early-nul.txt", page(Some(-5), None)), Err(ReadError::Binary { .. })));
        assert!(matches!(read(&file, "early-nul.txt", page(Some(70_000), None)), Err(ReadError::Binary { .. })));
    }

    /// "ignores a NUL after a chunked page but rejects it for a past-end offset" (2.3.0, #63030).
    #[test]
    fn ignores_a_nul_after_a_chunked_page_but_rejects_it_for_a_past_end_offset() {
        let dir = tempfile::tempdir().unwrap();
        // Upstream names it `nul.txt`, but Windows (before 11) maps any `NUL.*` name to its null device, which takes
        // the writes and fails the read (`Incorrect function`).
        let file = dir.path().join("late-nul.txt");
        std::fs::write(&file, format!("{}\nselected\n\0\ntail", "x".repeat(256 * 1024))).unwrap();
        for offset in [2, -3] {
            match read(&file, "late-nul.txt", page(Some(offset), Some(1))).unwrap() {
                other => assert_eq!(other, ReadOutput::Text { content: "selected".into(), offset: 2, line_count: 1, next: Some(3), oversized: None }),
            }
        }
        assert!(matches!(read(&file, "late-nul.txt", page(Some(5), Some(1))), Err(ReadError::Binary { .. })));
    }

    /// "keeps a split byte order mark in a past-end tail and strips it at a negative offset" (2.3.0, #63030).
    #[test]
    fn keeps_a_split_bom_in_a_past_end_tail_and_strips_it_at_a_negative_offset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("marked.txt");
        // The first byte of the three-byte UTF-8 mark is the last byte of the first chunk.
        std::fs::write(&file, format!("{}\n\u{FEFF}selected", "x".repeat(256 * 1024 - 2))).unwrap();
        let page_of = |offset: i64| read(&file, "marked.txt", page(Some(offset), Some(1))).unwrap();
        assert_eq!(page_of(3), ReadOutput::Text { content: "\u{FEFF}selected".into(), offset: 2, line_count: 1, next: None, oversized: None });
        assert_eq!(page_of(-1), ReadOutput::Text { content: "selected".into(), offset: 2, line_count: 1, next: None, oversized: None });
    }

    /// "rejects a negative offset for a directory".
    #[test]
    fn negative_offset_for_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        let error = read(dir.path(), "src", page(Some(-1), None)).unwrap_err();
        assert_eq!(error.message(), "A negative offset only works for files, and src is a directory");
        assert_eq!(map_read_error(error, "src").model_message(), "A negative offset only works for files, and src is a directory");
    }

    #[test]
    fn byte_cap_with_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wide.txt");
        let long = "x".repeat(2500);
        let body: String = (0..40).map(|_| format!("{long}\n")).collect();
        std::fs::write(&file, &body).unwrap();
        let out = read(&file, "wide.txt", Page::default()).unwrap();
        let ReadOutput::Text { content, next, .. } = &out else { panic!() };
        let lines: Vec<&str> = content.split('\n').collect();
        assert_eq!(lines[0], long);
        // Each line is 2501 bytes with its separator: 20 lines fit in 51200.
        assert_eq!(lines.len(), 20);
        assert_eq!(*next, Some(21));
    }

    /// "returns long lines whole and a line too large for a page alone" (2.4.3, #66927).
    #[test]
    fn long_lines_are_whole_and_a_line_too_large_for_a_page_is_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("long.txt");
        std::fs::write(&file, format!("{}😀tail", "a".repeat(1_999))).unwrap();
        let out = read(&file, "long.txt", page(None, Some(1))).unwrap();
        assert_eq!(
            out,
            ReadOutput::Text { content: format!("{}😀tail", "a".repeat(1_999)), offset: 1, line_count: 1, next: None, oversized: None }
        );
        std::fs::write(&file, format!("one\n{}\nthree\n", "z".repeat(60 * 1024))).unwrap();
        let out = read(&file, "long.txt", page(Some(2), None)).unwrap();
        let oversized = Oversized { line: 2, bytes: 60 * 1024, excerpt: "z".repeat(2_000) };
        assert_eq!(
            out,
            ReadOutput::Text { content: String::new(), offset: 2, line_count: 0, next: Some(3), oversized: Some(oversized.clone()) }
        );
        assert_eq!(out.to_json(), json!({"type": "text", "offset": 2, "next": 3, "content": ""}));
        assert_eq!(
            text(&out, "long.txt", Some(2)),
            format!(
                "Read file long.txt, line 2\n2: [line 2 is 60 KB; only its first 2,000 characters are shown below]\n{}\n[Output truncated. Continue reading with offset: 3]",
                "z".repeat(2_000)
            )
        );
        // The page before it ends there; the one after it goes on.
        assert_eq!(
            read(&file, "long.txt", Page::default()).unwrap(),
            ReadOutput::Text { content: "one".into(), offset: 1, line_count: 1, next: Some(2), oversized: None }
        );
        assert_eq!(
            read(&file, "long.txt", page(Some(3), None)).unwrap(),
            ReadOutput::Text { content: "three".into(), offset: 3, line_count: 1, next: None, oversized: None }
        );
        // A script gets exact file text, so the read fails instead.
        assert_eq!(
            too_large(&oversized, Some(3)),
            "Line 2 is 60 KB, more than the 50 KB one read returns, so it isn't shown. Continue reading with offset: 3."
        );
        assert_eq!(size_text(3 * 1024 * 1024 + 1), "3.0 MB");
        // The last line, too large for a page, ends without a continuation.
        std::fs::write(&file, format!("one\n{}\n", "é".repeat(30 * 1024))).unwrap();
        let ReadOutput::Text { oversized: Some(last), next: None, offset: 2, .. } = read(&file, "long.txt", page(Some(2), None)).unwrap() else {
            panic!()
        };
        assert_eq!((last.bytes, last.excerpt.chars().count()), (60 * 1024, 2_000));
    }

    #[test]
    fn binary_and_media() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bin");
        std::fs::write(&file, b"ab\0cd").unwrap();
        assert_eq!(read(&file, "bin", Page::default()).unwrap_err().message(), "Cannot read binary file: bin");
        let png = dir.path().join("i.png");
        std::fs::write(&png, [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2]).unwrap();
        let out = read(&png, "i.png", Page::default()).unwrap();
        let content = to_model_content("i.png", None, &out);
        assert_eq!(content[0], ToolContent::Text { text: "Image read successfully: i.png [image/png]".into() });
        assert!(matches!(&content[1], ToolContent::File { mime, name: Some(n), .. } if mime == "image/png" && n == "i.png"));
    }

    #[test]
    fn directory_listing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("zdir")).unwrap();
        std::fs::create_dir(dir.path().join("adir")).unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();
        std::fs::write(dir.path().join("A.txt"), "").unwrap();
        let out = read(dir.path(), "x", Page::default()).unwrap();
        // Directories end in the platform separator (`path.sep`).
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(text(&out, "x", None), format!("Read directory x, entries 1-4\nadir{sep}\nzdir{sep}\nA.txt\nb.txt"));
        let out = read(dir.path(), "x", page(Some(2), Some(2))).unwrap();
        assert_eq!(text(&out, "x", Some(2)), format!("Read directory x, entries 2-3\nzdir{sep}\nA.txt\n[Output truncated. Continue reading with offset: 4]"));
        let out = read(dir.path(), "x", page(Some(9), None)).unwrap();
        assert_eq!(text(&out, "x", Some(9)), "Read directory x, 0 entries");
    }

    #[test]
    fn missing_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "").unwrap();
        std::fs::write(dir.path().join("other.md"), "").unwrap();
        let err = missing_with("src/config", &dir.path().join("config"), vec![]);
        // `path.join` normalizes to the platform separator.
        let suggestion = if cfg!(windows) { "src\\config.json" } else { "src/config.json" };
        assert_eq!(err.message, format!("File not found: src/config\n\nDid you mean one of these?\n{suggestion}"));
        let err = missing_with("zzz", &dir.path().join("zzz"), vec![]);
        assert_eq!(err.message, "File not found: zzz");
        std::fs::write(dir.path().join("it’s.txt"), "x").unwrap();
        assert_eq!(alternate_path(&dir.path().join("it's.txt")).unwrap(), dir.path().join("it’s.txt"));
    }

    /// tool-read.test.ts "ranks same-folder suggestions and shows at most three" (#62147).
    #[test]
    fn ranks_suggestions() {
        let mut names: Vec<String> = ["confix.ts", "config.test.ts", "config.json", "Config.ts"].map(String::from).to_vec();
        assert_eq!(similar(&names, "config.ts"), ["Config.ts", "config.json", "config.test.ts"]);
        names.retain(|n| n != "Config.ts");
        assert_eq!(similar(&names, "config.ts"), ["config.json", "config.test.ts", "confix.ts"]);
        // "suggests close names from the same folder"
        assert_eq!(similar(&["config.ts".into(), "db.ts".into()], "conifg.ts"), ["config.ts"]);
        assert_eq!(similar(&["config.yaml".into()], "config.yml"), ["config.yaml"]);
        assert!(similar(&["db.ts", "io.ts", "api.ts", "build.ts"].map(String::from), "ui.ts").is_empty());
        // The old ordering test (#60688): the same stem first, then containment ties by locale order.
        let names = ["copy___missing_read_target__.txt", "__missing_read_target__.txt.bak", "old___missing_read_target__.txt"].map(String::from);
        assert_eq!(
            similar(&names, "__missing_read_target__.txt"),
            ["__missing_read_target__.txt.bak", "old___missing_read_target__.txt", "copy___missing_read_target__.txt"]
        );
        // Look-alike names are what the alternate path recovers or skips, never a suggestion.
        assert!(similar(&["it’s.txt".into()], "it's.txt").is_empty());
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!((extname("..x"), extname(".bashrc"), extname(".."), extname("a."), extname("...")), (".x", "", "", ".", "."));
        assert_eq!((stem("a.b.c"), stem(".bashrc")), ("a.b", ".bashrc"));
    }

    /// tool-read.test.ts "names the first missing folder and its nearest existing parent" (#60688) and "suggests
    /// close folder names from the nearest existing folder".
    #[test]
    fn missing_folder_names_the_nearest_existing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("__missing_read_folder__-old")).unwrap();
        std::fs::write(root.join("unrelated"), "").unwrap();
        let requested = "__missing_read_folder__/src/file.ts";
        let err = missing_with(requested, &root.join(requested), vec![]);
        assert_eq!(
            err.message,
            [
                format!("File not found: {requested}"),
                format!(
                    "The folder {} does not exist. The nearest folder that does is {}.",
                    root.join("__missing_read_folder__").display(),
                    root.display()
                ),
                format!("Did you mean one of these?\n{}", root.join("__missing_read_folder__-old").display()),
            ]
            .join("\n\n")
        );
        // Without a similar entry the suggestion block is left out.
        let err = missing_with("gone/file.ts", &root.join("gone/file.ts"), vec![]);
        assert_eq!(
            err.message,
            format!("File not found: gone/file.ts\n\nThe folder {} does not exist. The nearest folder that does is {}.", root.join("gone").display(), root.display())
        );
        // A parent that is a file cannot be listed, so the walk stops with the plain message.
        let err = missing_with("unrelated/sub/file.ts", &root.join("unrelated/sub/file.ts"), vec![]);
        assert_eq!(err.message, "File not found: unrelated/sub/file.ts");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let err = missing_with("libs/x.ts", &root.join("libs/x.ts"), vec![]);
        assert_eq!(
            err.message,
            format!(
                "File not found: libs/x.ts\n\nThe folder {} does not exist. The nearest folder that does is {}.\n\nDid you mean one of these?\n{}",
                root.join("libs").display(),
                root.display(),
                root.join("lib").display()
            )
        );
    }

    #[test]
    fn skill_uris() {
        let parsed = parse_skill_uri("skill://guide/references/style.md/").unwrap();
        assert_eq!(parsed, SkillUri { id: "guide".into(), target: "/references/style.md".into(), uri: "skill://guide/references/style.md".into() });
        assert_eq!(parse_skill_uri("skill://guide/").unwrap(), SkillUri { id: "guide".into(), target: "/".into(), uri: "skill://guide".into() });
        for bad in ["skill://", "skill://guide/../SKILL.md", "skill://./x", "skill://a//b", "skill://a/b\\c"] {
            assert_eq!(parse_skill_uri(bad), None, "{bad}");
        }
        let files = VirtualFiles::new("# Guide\nRead references/style.md", &[("references/style.md".into(), "Line 1\nLine 2".into())]);
        let out = files.read("/references/style.md", "skill://guide/references/style.md", page(Some(2), Some(1))).unwrap();
        assert_eq!(text(&out, "skill://guide/references/style.md", Some(2)), "Read file skill://guide/references/style.md, lines 2-2\n2: Line 2");
        let out = files.read("/", "skill://guide/", Page::default()).unwrap();
        assert_eq!(text(&out, "skill://guide/", None), "Read directory skill://guide/, entries 1-2\nreferences/\nSKILL.md");
        let out = files.read("/SKILL.md", "skill://guide/SKILL.md", Page::default()).unwrap();
        assert_eq!(out.to_json(), json!({"type": "text", "content": "# Guide\nRead references/style.md", "offset": 1}));
        // tool-read.test.ts (2.3.1): a skill's PDF is media named after its file, without its bytes in the output.
        let files = VirtualFiles::new("# Guide", &[("references/guide.pdf".into(), "%PDF-1.7\nguide".into())]);
        let out = files.read("/references/guide.pdf", "skill://guide/references/guide.pdf", Page::default()).unwrap();
        assert_eq!(
            out.to_json(),
            json!({"type": "media", "uri": "skill://guide/references/guide.pdf", "mime": "application/pdf", "name": "guide.pdf"})
        );
        assert_eq!(
            to_model_content("skill://guide/references/guide.pdf", None, &out)[1],
            ToolContent::File {
                uri: format!("data:application/pdf;base64,{}", base64::engine::general_purpose::STANDARD.encode("%PDF-1.7\nguide")),
                mime: "application/pdf".into(),
                name: Some("skill://guide/references/guide.pdf".into()),
            }
        );
        assert_eq!(files.read("/missing.md", "x", Page::default()), Err(ReadError::NotFound));
        assert_eq!(files.read("/SKILL.md/x", "x", Page::default()), Err(ReadError::NotFound));
        assert_eq!(files.read("/references", "r", page(Some(-1), None)), Err(ReadError::DirectoryOffset { resource: "r".into() }));
    }

    #[test]
    fn agents_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "root").unwrap();
        std::fs::write(root.join("a/AGENTS.md"), "a").unwrap();
        std::fs::write(root.join("a/b/x.txt"), "x").unwrap();
        let found = discover_agents(&root.join("a/b/x.txt"), root, false, true);
        assert_eq!(found, vec![PathBuf::from(crate::file_mutation::fs_resolve(&root.join("a/AGENTS.md")))]);
        assert!(discover_agents(&root.join("a/AGENTS.md"), root, false, true).is_empty());
    }

    /// session-instructions.test.ts (2.3.1, #64474): CLAUDE.md stands in where a directory above a read has no
    /// AGENTS.md, and only then; `instructions.claude: false` leaves it out.
    #[test]
    fn claude_md_fallback_above_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::write(root.join("sub/AGENTS.md"), "sub-agents").unwrap();
        std::fs::write(root.join("sub/CLAUDE.md"), "sub-claude").unwrap();
        std::fs::write(root.join("sub/deep/CLAUDE.md"), "deep-claude").unwrap();
        std::fs::write(root.join("sub/deep/file.txt"), "content").unwrap();
        let resolved = |p: &str| PathBuf::from(crate::file_mutation::fs_resolve(&root.join(p)));
        assert_eq!(discover_agents(&root.join("sub/deep/file.txt"), root, false, true), vec![resolved("sub/deep/CLAUDE.md"), resolved("sub/AGENTS.md")]);
        assert_eq!(discover_agents(&root.join("sub/deep/file.txt"), root, false, false), vec![resolved("sub/AGENTS.md")]);
        assert_eq!(discover_agents(&root.join("sub/deep"), root, true, true), vec![resolved("sub/deep/CLAUDE.md"), resolved("sub/AGENTS.md")]);
        assert_eq!(instruction_filenames(true), ["AGENTS.md", "CLAUDE.md"]);
        assert_eq!(instruction_filenames(false), ["AGENTS.md"]);
    }

    /// tool-read-filesystem.test.ts "ReadTool text serialization" (2.3.1, #63809, #63811, #64361).
    #[test]
    fn text_serialization() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lines.txt");
        let cases: [(&str, Page, Value, &str); 14] = [
            ("GIF8 is text", page(None, None), json!({"type": "text", "content": "GIF8 is text", "offset": 1}), "Read file lines.txt, lines 1-1\n1: GIF8 is text"),
            (
                "alpha\n\nomega\n",
                page(Some(1), Some(2)),
                json!({"type": "text", "content": "alpha\n", "offset": 1, "next": 3}),
                "Read file lines.txt, lines 1-2\n1: alpha\n2: \n[Output truncated. Continue reading with offset: 3]",
            ),
            (
                "before\nalpha\n\n\nomega\n",
                page(Some(2), Some(3)),
                json!({"type": "text", "content": "alpha\n\n", "offset": 2, "next": 5}),
                "Read file lines.txt, lines 2-4\n2: alpha\n3: \n4: \n[Output truncated. Continue reading with offset: 5]",
            ),
            ("alpha\n\n", page(None, Some(2)), json!({"type": "text", "content": "alpha\n", "offset": 1}), "Read file lines.txt, lines 1-2\n1: alpha\n2: "),
            (
                "alpha\n\nomega\n",
                page(None, Some(3)),
                json!({"type": "text", "content": "alpha\n\nomega", "offset": 1}),
                "Read file lines.txt, lines 1-3\n1: alpha\n2: \n3: omega",
            ),
            (
                "alpha\n\nomega\n",
                page(None, Some(1)),
                json!({"type": "text", "content": "alpha", "offset": 1, "next": 2}),
                "Read file lines.txt, lines 1-1\n1: alpha\n[Output truncated. Continue reading with offset: 2]",
            ),
            ("alpha\n\n", page(None, None), json!({"type": "text", "content": "alpha\n\n", "offset": 1}), "Read file lines.txt, lines 1-2\n1: alpha\n2: "),
            ("alpha\n", page(None, None), json!({"type": "text", "content": "alpha\n", "offset": 1}), "Read file lines.txt, lines 1-1\n1: alpha"),
            ("alpha", page(None, None), json!({"type": "text", "content": "alpha", "offset": 1}), "Read file lines.txt, lines 1-1\n1: alpha"),
            ("", page(None, None), json!({"type": "text", "content": "", "offset": 1}), "Read file lines.txt, 0 lines"),
            ("", page(None, Some(2)), json!({"type": "text", "content": "", "offset": 1}), "Read file lines.txt, 0 lines"),
            ("\n", page(None, Some(1)), json!({"type": "text", "content": "", "offset": 1}), "Read file lines.txt, lines 1-1\n1: "),
            ("\n", page(None, None), json!({"type": "text", "content": "\n", "offset": 1}), "Read file lines.txt, lines 1-1\n1: "),
            (
                "alpha\n\nomega\n",
                page(Some(2), Some(1)),
                json!({"type": "text", "content": "", "offset": 2, "next": 3}),
                "Read file lines.txt, lines 2-2\n2: \n[Output truncated. Continue reading with offset: 3]",
            ),
        ];
        for (content, page, output, model) in cases {
            std::fs::write(&file, content).unwrap();
            let result = read(&file, "lines.txt", page).unwrap();
            assert_eq!(result.to_json(), output, "{content:?} {page:?}");
            assert_eq!(text(&result, "lines.txt", page.offset), model, "{content:?} {page:?}");
        }
        std::fs::write(&file, "alpha\n\n").unwrap();
        let result = read(&file, "lines.txt", page(Some(9), Some(1))).unwrap();
        assert_eq!(result.to_json(), json!({"type": "text", "content": "", "offset": 2}));
        assert_eq!(text(&result, "lines.txt", Some(9)), "Read file lines.txt, lines 2-2 (offset 9 is past the end; the file has 2 lines)\n2: ");
    }

    /// "applies the default line limit to small files at physical line boundaries" (2.3.1, #63810).
    #[test]
    fn small_files_take_the_default_line_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dense.txt");
        let prefix = "x\r\n".repeat(1_999);
        for ending in ["last", "last\n", "last\r\n", "\n"] {
            let content = format!("{prefix}{ending}");
            std::fs::write(&file, &content).unwrap();
            assert_eq!(read(&file, "dense.txt", Page::default()).unwrap(), ReadOutput::Text { content, offset: 1, line_count: 2_000, next: None, oversized: None });
        }
        std::fs::write(&file, format!("{prefix}\r\nlast")).unwrap();
        let out = read(&file, "dense.txt", Page::default()).unwrap();
        assert_eq!(out, ReadOutput::Text { content: "x\n".repeat(1_999), offset: 1, line_count: 2_000, next: Some(2_001), oversized: None });
        assert!(text(&out, "dense.txt", None).ends_with("2000: \n[Output truncated. Continue reading with offset: 2001]"));
        assert_eq!(
            read(&file, "dense.txt", page(Some(2_001), None)).unwrap(),
            ReadOutput::Text { content: "last".into(), offset: 2_001, line_count: 1, next: None, oversized: None }
        );
    }

    /// "applies the byte limit to the returned content of small files" (2.3.1, #63810).
    #[test]
    fn small_files_take_the_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bytes.txt");
        let exact = format!("{}x\n", "é".repeat(799)).repeat(32);
        std::fs::write(&file, &exact).unwrap();
        assert_eq!(read(&file, "bytes.txt", Page::default()).unwrap(), ReadOutput::Text { content: exact, offset: 1, line_count: 32, next: None, oversized: None });
        // Each invalid byte decodes to a three-byte replacement character.
        std::fs::write(&file, [vec![0xffu8; 1_000], vec![b'\n']].concat().repeat(25)).unwrap();
        let ReadOutput::Text { content, offset, line_count, next, oversized: None } = read(&file, "bytes.txt", Page::default()).unwrap() else { panic!() };
        assert_eq!((offset, line_count, next), (1, 17, Some(18)));
        assert!(content.len() <= MAX_READ_BYTES);
    }

    /// "reads extensionless and renamed GIFs as images" (2.3.1, #63811) and PDFs as media without their bytes in
    /// the structured output.
    #[test]
    fn gifs_and_pdfs_are_media() {
        let dir = tempfile::tempdir().unwrap();
        let tail: Vec<u8> = (0..58).step_by(2).map(|i| u8::from_str_radix(&"01000100800000000000ffffff2c00000000010001000002024401003b"[i..i + 2], 16).unwrap()).collect();
        for (version, name) in [("GIF87a", "pixel"), ("GIF89a", "pixel.txt")] {
            let bytes = [version.as_bytes(), &tail].concat();
            let file = dir.path().join(name);
            std::fs::write(&file, &bytes).unwrap();
            assert_eq!(
                read(&file, name, Page::default()).unwrap(),
                ReadOutput::Media { uri: file_uri(&file), mime: "image/gif".into(), name: name.into(), bytes }
            );
        }
        let file = dir.path().join("document.pdf");
        std::fs::write(&file, "%PDF-1.7\ncontent").unwrap();
        let out = read(&file, "document.pdf", Page::default()).unwrap();
        assert_eq!(out.to_json(), json!({"type": "media", "uri": file_uri(&file), "mime": "application/pdf", "name": "document.pdf"}));
        assert_eq!(to_model_content("document.pdf", None, &out)[0], ToolContent::Text { text: "PDF read successfully: document.pdf [application/pdf]".into() });
        // A directory page lists names only.
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        let listing = read(dir.path(), "dir", Page::default()).unwrap();
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            listing.to_json(),
            json!({"type": "directory", "entries": [format!("folder{sep}"), "document.pdf", "pixel", "pixel.txt"]})
        );
    }

    /// tool-read.test.ts (2.4.6, #68388): "returns audio as native media"; video too, while a Matroska file (not a
    /// Gemini format) stays binary.
    #[test]
    fn audio_and_video_are_media() {
        let dir = tempfile::tempdir().unwrap();
        let m4a = b"\0\0\0\x18ftypM4A \0\0\0\0M4A isom".to_vec();
        let file = dir.path().join("clip.m4a");
        std::fs::write(&file, &m4a).unwrap();
        let out = read(&file, "clip.m4a", Page::default()).unwrap();
        assert_eq!(out, ReadOutput::Media { uri: file_uri(&file), mime: "audio/mp4".into(), name: "clip.m4a".into(), bytes: m4a.clone() });
        assert_eq!(
            to_model_content("clip.m4a", None, &out),
            vec![
                ToolContent::Text { text: "Audio read successfully: clip.m4a [audio/mp4]".into() },
                ToolContent::File {
                    uri: format!("data:audio/mp4;base64,{}", base64::engine::general_purpose::STANDARD.encode(&m4a)),
                    mime: "audio/mp4".into(),
                    name: Some("clip.m4a".into()),
                },
            ]
        );
        let webm = [0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42, 0x86, 0x81, 0x01, 0x42, 0x82, 0x84, b'w', b'e', b'b', b'm', 0, 0];
        let file = dir.path().join("clip.webm");
        std::fs::write(&file, webm).unwrap();
        let out = read(&file, "clip.webm", Page::default()).unwrap();
        assert_eq!(to_model_content("clip.webm", None, &out)[0], ToolContent::Text { text: "Video read successfully: clip.webm [video/webm]".into() });
        let mkv = [0x1a, 0x45, 0xdf, 0xa3, 0xa3, 0x42, 0x86, 0x81, 0x01, 0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k', b'a', 0];
        let file = dir.path().join("clip.mkv");
        std::fs::write(&file, mkv).unwrap();
        assert!(matches!(read(&file, "clip.mkv", Page::default()), Err(ReadError::Binary { .. })));
    }
}
