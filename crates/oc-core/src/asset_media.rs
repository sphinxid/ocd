//! The images, videos, audio files and documents that sessions show, and the files a reply names (2.6.4
//! `util/src/media.ts`, #69730). Shared by the session asset index ([`crate::session_asset`]), so it and clients agree
//! on what counts as an asset and which file a mention means. Text files, as Markdown, plain text and code, are not
//! assets.

use std::collections::HashSet;
use std::sync::LazyLock;

use fancy_regex::Regex as Fancy;
use oc_machine::path::Rules;

/// `AssetType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetType {
    Image,
    Video,
    Audio,
    Document,
}

impl AssetType {
    pub fn as_str(self) -> &'static str {
        match self {
            AssetType::Image => "image",
            AssetType::Video => "video",
            AssetType::Audio => "audio",
            AssetType::Document => "document",
        }
    }

    pub fn parse(text: &str) -> Option<AssetType> {
        match text {
            "image" => Some(AssetType::Image),
            "video" => Some(AssetType::Video),
            "audio" => Some(AssetType::Audio),
            "document" => Some(AssetType::Document),
            _ => None,
        }
    }
}

/// `ASSET_EXTENSIONS`, in upstream's order.
pub const ASSET_EXTENSIONS: &[(&str, &str)] = &[
    (".avif", "image/avif"),
    (".bmp", "image/bmp"),
    (".gif", "image/gif"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".ico", "image/x-icon"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".webp", "image/webp"),
    (".avi", "video/x-msvideo"),
    (".m4v", "video/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp4", "video/mp4"),
    (".ogv", "video/ogg"),
    (".webm", "video/webm"),
    (".aac", "audio/aac"),
    (".aif", "audio/aiff"),
    (".aiff", "audio/aiff"),
    (".caf", "audio/x-caf"),
    (".flac", "audio/flac"),
    (".m4a", "audio/mp4"),
    (".mp3", "audio/mpeg"),
    (".oga", "audio/ogg"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg"),
    (".wav", "audio/wav"),
    (".weba", "audio/webm"),
    (".doc", "application/msword"),
    (".docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    (".epub", "application/epub+zip"),
    (".key", "application/vnd.apple.keynote"),
    (".numbers", "application/vnd.apple.numbers"),
    (".odp", "application/vnd.oasis.opendocument.presentation"),
    (".ods", "application/vnd.oasis.opendocument.spreadsheet"),
    (".odt", "application/vnd.oasis.opendocument.text"),
    (".pages", "application/vnd.apple.pages"),
    (".pdf", "application/pdf"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (".pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
    (".rtf", "application/rtf"),
    (".xls", "application/vnd.ms-excel"),
    (".xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
    (".zip", "application/zip"),
];

/// The document types, and the other names some senders give them.
static DOCUMENT_MIMES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    let mut set: HashSet<&'static str> =
        ASSET_EXTENSIONS.iter().map(|(_, mime)| *mime).filter(|mime| mime.starts_with("application/")).collect();
    set.extend([
        "application/x-iwork-pages-sffpages",
        "application/x-iwork-numbers-sffnumbers",
        "application/x-iwork-keynote-sffkey",
        "application/x-iwork-keynote-sffkeynote",
        "application/x-zip-compressed",
        "text/rtf",
    ]);
    set
});

/// A line is only tokenized when it holds one of these, so most reply lines cost one test.
static ASSET_EXTENSION: LazyLock<Fancy> = LazyLock::new(|| {
    let alternatives: Vec<&str> = ASSET_EXTENSIONS.iter().map(|(extension, _)| &extension[1..]).collect();
    Fancy::new(&format!(r"(?i)\.(?:{})(?![\p{{L}}\p{{N}}_])", alternatives.join("|"))).unwrap()
});

/// The path rules of the machine this server runs on (Node's default `path`).
pub fn host_flavor() -> Rules {
    Rules { windows: cfg!(windows) }
}

/// `path.extname`: the last dot of the last segment, never a leading one.
fn extname(flavor: Rules, name: &str) -> String {
    let base = flavor.basename(name);
    match base.rfind('.') {
        Some(index) if index > 0 => base[index..].to_string(),
        _ => String::new(),
    }
}

/// `assetMime`: the asset type a name's extension means, in `flavor`'s path rules.
pub fn asset_mime(name: &str, flavor: Rules) -> Option<&'static str> {
    let extension = extname(flavor, name).to_lowercase();
    ASSET_EXTENSIONS.iter().find(|(known, _)| *known == extension).map(|(_, mime)| *mime)
}

/// `assetType`: the type from the mime type, or from the name's extension (in this server's path rules) when the mime
/// type is missing or generic.
pub fn asset_type(mime: &str, name: Option<&str>) -> Option<AssetType> {
    // Parameters, as in `audio/ogg; codecs=opus`, don't change the type.
    let kind = mime.split(';').next().unwrap_or_default().trim().to_lowercase();
    if kind.starts_with("image/") {
        return Some(AssetType::Image);
    }
    if kind.starts_with("video/") {
        return Some(AssetType::Video);
    }
    if kind.starts_with("audio/") {
        return Some(AssetType::Audio);
    }
    if DOCUMENT_MIMES.contains(kind.as_str()) {
        return Some(AssetType::Document);
    }
    if !kind.is_empty() && kind != "application/octet-stream" {
        return None;
    }
    let sniffed = name.filter(|name| !name.is_empty()).and_then(|name| asset_mime(name, host_flavor()))?;
    asset_type(sniffed, None)
}

/// One media file a reply names, with the server paths it may mean, most likely first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    /// The path as the reply wrote it.
    pub text: String,
    pub mime: &'static str,
    pub candidates: Vec<String>,
}

/// `pathFlavor`: the path rules of a server's paths, which follow its own OS, judged from one of its absolute paths.
pub fn path_flavor(directory: &str) -> Rules {
    let b = directory.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    Rules { windows: drive || directory.starts_with("\\\\") }
}

/// `networkPath`: a UNC or device path or a protocol-relative URL, one that names another host, which a check would
/// contact.
pub fn network_path(file: &str) -> bool {
    let b = file.as_bytes();
    b.len() >= 2 && matches!(b[0], b'\\' | b'/') && matches!(b[1], b'\\' | b'/')
}

/// `decodeURIComponent`, or nothing for a malformed escape.
pub fn decode_uri_component(text: &str) -> Option<String> {
    if !text.contains('%') {
        return Some(text.to_string());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `fileURLPath`: the server path a `file://` URL names, or nothing for one with a host, a fragment or a malformed
/// escape.
pub fn file_url_path(mention: &str) -> Option<String> {
    let url = url::Url::parse(mention).ok()?;
    // A fragment, as in `README.md#.mp4`, is not part of the file's name.
    if url.scheme() != "file" || url.fragment().is_some_and(|f| !f.is_empty()) || url.host_str().is_some_and(|h| !h.is_empty()) {
        return None;
    }
    // WHATWG keeps every slash after the empty host (`file:////host/x` is the path `//host/x`), where `url` keeps one.
    let rest = &mention["file:".len()..];
    let slashes = rest.bytes().take_while(|b| *b == b'/' || *b == b'\\').count();
    let raw = url.path();
    let raw = if slashes > 3 { format!("{}{}", "/".repeat(slashes - 2), raw.trim_start_matches('/')) } else { raw.to_string() };
    let path = decode_uri_component(&raw)?;
    let b = path.as_bytes();
    if b.len() >= 4 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' && b[3] == b'/' {
        return Some(path[1..].to_string());
    }
    Some(path)
}

/// Node's `path.relative(from, to)` for absolute paths, in `flavor`'s rules (Windows compares without case and
/// answers `to` across drives).
pub fn relative(flavor: Rules, from: &str, to: &str) -> String {
    let from = flavor.normalize(from);
    let to = flavor.normalize(to);
    let fold = |value: &str| if flavor.windows { value.to_lowercase() } else { value.to_string() };
    let (from_root, to_root) = (flavor.root(&from), flavor.root(&to));
    if flavor.windows && fold(&from_root) != fold(&to_root) {
        return to.trim_end_matches(['\\', '/']).to_string();
    }
    let split = |value: &str, root: &str| -> Vec<String> {
        value[root.len().min(value.len())..]
            .split(|c| c == '/' || (flavor.windows && c == '\\'))
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (a, b) = (split(&from, &from_root), split(&to, &to_root));
    let common = a.iter().zip(&b).take_while(|(x, y)| fold(x) == fold(y)).count();
    let mut parts: Vec<String> = vec!["..".to_string(); a.len() - common];
    parts.extend(b[common..].iter().cloned());
    parts.join(&flavor.sep().to_string())
}

/// Whether `file` is `directory` or inside it: `!relative.startsWith("..") && !isAbsolute(relative)`.
pub fn inside(flavor: Rules, directory: &str, file: &str) -> bool {
    let relative = relative(flavor, directory, file);
    !relative.starts_with("..") && !flavor.is_absolute(&relative)
}

/// `path.join(base, ...parts)`.
fn join_all(flavor: Rules, base: &str, parts: &[&str]) -> String {
    let parts: Vec<&str> = parts.iter().copied().filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return flavor.normalize(base);
    }
    flavor.join(base, &parts.join(&flavor.sep().to_string()))
}

/// The project-rooted and project-folder forms of a path, as the desktop's media lookup tries them. An absolute path
/// already inside the project has none.
fn stitched(file: &str, directory: &str, flavor: Rules) -> Vec<String> {
    let absolute = flavor.is_absolute(file);
    if absolute && inside(flavor, directory, file) {
        return Vec::new();
    }
    let b = file.as_bytes();
    let undriven = if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' { &file[2..] } else { file };
    let parts: Vec<&str> = undriven.split(['\\', '/']).filter(|part| !part.is_empty() && *part != ".").collect();
    let name = flavor.basename(directory);
    let project = parts[..parts.len().saturating_sub(1)].iter().rposition(|part| *part == name);
    let mut out = Vec::new();
    if absolute {
        out.push(join_all(flavor, directory, &parts));
    }
    if let Some(project) = project {
        out.push(join_all(flavor, directory, &parts[project + 1..]));
    }
    out
}

static FENCED_CODE: LazyLock<Fancy> =
    LazyLock::new(|| Fancy::new(r"(?m)^(`{3,}|~{3,})[^\n]*\n[\s\S]*?(?:^\1[^\n]*$|(?![\s\S]))").unwrap());

// A span in backticks, quotes, or a link target may hold spaces; a link's label is skipped. A quote inside a word, as
// in "it's", opens no span. Groups 1-3 are quoted spans, 4 and 5 link targets.
const SPAN: &str = r#"`([^`\n]+)`|(?<![\p{L}\p{N}_])"([^"\n]+)"(?![\p{L}\p{N}_])|(?<![\p{L}\p{N}_])'([^'\n]+)'(?![\p{L}\p{N}_])|\[[^\[\]\n]*\]\((?:<([^<>\n]+)>|([^()\n]*(?:\([^()\n]*\)[^()\n]*)*))\)"#;
// A word ends at whitespace or a delimiter, and parens wrap it unless they pair inside it, as in demo(1).mp4.
const WORD: &str = r#"\(?((?:[^\s`"'()\[\]<>]|\([^\s`"'()\[\]<>]*\))+)\)?"#;

static WORD_RE: LazyLock<Fancy> = LazyLock::new(|| Fancy::new(WORD).unwrap());
// No repeat runs past a delimiter it needs, so matching takes linear time. Group 6 is a word.
static MENTION_RE: LazyLock<Fancy> = LazyLock::new(|| Fancy::new(&format!("{SPAN}|{WORD}")).unwrap());

fn has_folder_tick(line: &str) -> bool {
    line.contains("/`") || line.contains("\\`")
}

/// The paths a line's link targets, words and spans may be. A span with spaces may also hold several, as in `ffmpeg -i
/// in.mov out.mp4`, so its words count too, and only as words: nothing in a span is decoded or read as a link. A line
/// with no media extension is only read for a folder.
fn mentions(line: &str) -> Vec<String> {
    if !ASSET_EXTENSION.is_match(line).unwrap_or(false) && !has_folder_tick(line) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for found in MENTION_RE.captures_iter(line) {
        let Ok(found) = found else { break };
        let group = |n: usize| found.get(n).map(|m| m.as_str());
        // A link target is one URL: a title may follow it, and a path in it may be %-escaped. A file: URL is decoded
        // once it is parsed, and a URL of another scheme names no server file whether decoded or not.
        let target = match (group(4), group(5)) {
            (Some(target), _) => Some(target.to_string()),
            (None, Some(target)) => Some(strip_title(target)),
            _ => None,
        };
        if let Some(target) = target {
            let target = target.trim().to_string();
            if starts_with_ignore_case(&target, "file:") {
                out.push(target);
            } else {
                out.push(decode_uri_component(&target).unwrap_or(target));
            }
            continue;
        }
        let quoted = group(1);
        let span = quoted.or(group(2)).or(group(3)).or(group(6)).unwrap_or_default().trim();
        if !span.chars().any(char::is_whitespace) {
            out.push(if quoted.is_some() { span.to_string() } else { word(span) });
            continue;
        }
        out.push(span.to_string());
        for part in WORD_RE.captures_iter(span) {
            let Ok(part) = part else { break };
            out.push(word(part.get(1).map(|m| m.as_str()).unwrap_or_default()));
        }
    }
    out
}

/// `target.replace(/\s"[^"\n]*"$/, "")`: a link title after the URL.
fn strip_title(target: &str) -> String {
    if target.ends_with('"') {
        let body = &target[..target.len() - 1];
        if let Some(open) = body.rfind('"') {
            let title = &body[open + 1..];
            let before = &body[..open];
            if !title.contains('\n') && before.chars().last().is_some_and(char::is_whitespace) {
                let space = before.chars().last().unwrap().len_utf8();
                return before[..before.len() - space].to_string();
            }
        }
    }
    target.to_string()
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

const SENTENCE_END: &[char] = &['.', ',', ';', ':', '!', '?', '。', '、', '，', '．', '；', '：', '！', '？', '…'];

/// A word ends before a sentence's punctuation, may be wrapped in `*` emphasis, and names the value of a `key=value`
/// flag such as `--output=out.mp4`.
fn word(text: &str) -> String {
    let bare = text.trim_end_matches(SENTENCE_END);
    // Emphasis may open or close on another word. Closing `*`s go; opening ones too, unless a glob's `*/` or `*.` follows.
    let bare = bare.trim_end_matches('*');
    let stars = bare.len() - bare.trim_start_matches('*').len();
    let bare = match bare[stars..].chars().next() {
        Some(next) if stars > 0 && !matches!(next, '*' | '/' | '.' | '\\') => &bare[stars..],
        _ => bare,
    };
    // `^[\w-]+=`
    let flag = bare.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-').count();
    if flag > 0 && bare.as_bytes().get(flag) == Some(&b'=') {
        return bare[flag + 1..].to_string();
    }
    bare.to_string()
}

fn mention_path(mention: &str, flavor: Rules, home: Option<&str>) -> Option<String> {
    // A glob, or a URL's query, names no one file; `@shot.png` is a mention of an attachment and `-o.mp4` a flag.
    if mention.contains(['*', '?']) || mention.starts_with(['@', '-']) {
        return None;
    }
    let file = if starts_with_ignore_case(mention, "file:") { file_url_path(mention)? } else { mention.to_string() };
    if file.is_empty() || network_path(&file) {
        return None;
    }
    let b = file.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
        return flavor.windows.then_some(file);
    }
    // Other schemes, such as http:, data:, and media:, name no server file. `gpu:/x.png` names a paired machine's.
    if is_scheme(&file) {
        return None;
    }
    if file.starts_with("~/") || file.starts_with("~\\") {
        let home = home.filter(|home| !home.is_empty())?;
        let joined = flavor.join(home, &file[2..]);
        return (!joined.is_empty()).then_some(joined);
    }
    Some(file)
}

/// `/^[a-z][a-z\d+.-]*:/i`.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')) {
            return false;
        }
    }
    false
}

/// `mentionedAssets`: the media files each of `texts`, the text parts of one reply in order, names: one list per text,
/// each file once in it, first mention first. Each comes with the server paths, in the path flavor of `directory`, it
/// may mean: as written (absolute, `file://`, `~/` given `home`, or relative to `directory`), then the forms agents get
/// wrong. A bare name after an absolute folder that ends in a slash is looked for in that folder first, in the same
/// text or a later one; an absolute path may be rooted at the project (`/out/a.png`); and either may repeat the
/// project's folder (`project/out/a.png`, `/workspace/project/out/a.png`).
pub fn mentioned_assets(texts: &[&str], directory: &str, home: Option<&str>) -> Vec<Vec<Mention>> {
    let flavor = path_flavor(directory);
    // The last absolute folder named, as in "saved to `~/renders/`: `a.png`, `b.png`".
    let mut folder: Option<String> = None;
    texts
        .iter()
        .map(|text| {
            let mut found: Vec<(String, Mention)> = Vec::new();
            // Code blocks hold commands and output, not files the reply shows.
            let text = FENCED_CODE.replace_all(text, "");
            for line in text.split('\n') {
                for mention in mentions(line) {
                    let Some(file) = mention_path(&mention, flavor, home) else { continue };
                    let Some(mime) = asset_mime(&file, flavor) else {
                        if flavor.is_absolute(&file) && mention.ends_with(['\\', '/']) {
                            folder = Some(file);
                        }
                        continue;
                    };
                    if found.iter().any(|(known, _)| *known == file) || network_path(&file) {
                        continue;
                    }
                    let mut candidates = Vec::new();
                    if let Some(folder) = &folder
                        && !flavor.is_absolute(&file)
                    {
                        candidates.push(flavor.join(folder, &file));
                    }
                    candidates.push(flavor.resolve(directory, &file));
                    candidates.extend(stitched(&file, directory, flavor));
                    let mut seen = HashSet::new();
                    candidates.retain(|candidate| seen.insert(candidate.clone()));
                    found.push((file, Mention { text: mention, mime, candidates }));
                }
            }
            found.into_iter().map(|(_, mention)| mention).collect()
        })
        .collect()
}
