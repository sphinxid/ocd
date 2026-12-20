//! Images history and the stash keep as files (2.5.1, #69123/#69213, the TUI parts): `persistablePrompt`,
//! `prunePromptMedia` and `keepPromptMedia` (`src/prompt/history.tsx`), and `readKeptAttachments` and
//! `keptVideoExtension` (`src/component/prompt/local-attachment.ts`). A pasted image without a file of its own is
//! saved under `<state>/prompt-media`, named for its content, and history and the stash name it by a `file://` uri and
//! its `path`; putting the prompt back in the composer and sending it read the bytes again. Kept files no entry names
//! are pruned once they are a day old. (Videos are `rich_media`'s, which ocd does not port.)

use super::{PromptInfo, is_server_file, prompt_media_directory};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// `MAX_LOCAL_ATTACHMENT_BYTES`.
pub const MAX_LOCAL_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

/// `PROMPT_MEDIA_GRACE_MS`: long enough for a draft in another window to reach history or the stash.
pub const PROMPT_MEDIA_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// The image and video entries of Bun 1.4's extension table (`Bun.file(path).type`), sorted by extension.
const BUN_MEDIA_TYPES: &[(&str, &str)] = &[
    ("3ds", "image/x-3ds"), ("3g2", "video/3gpp2"), ("3gp", "video/3gpp"), ("3gpp", "video/3gpp"),
    ("apng", "image/apng"), ("asf", "video/x-ms-asf"), ("asx", "video/x-ms-asf"), ("avci", "image/avci"),
    ("avcs", "image/avcs"), ("avi", "video/x-msvideo"), ("avif", "image/avif"),
    ("azv", "image/vnd.airzip.accelerator.azv"), ("b16", "image/vnd.pco.b16"), ("bmp", "image/x-ms-bmp"),
    ("btif", "image/prs.btif"), ("cgm", "image/cgm"), ("cmx", "image/x-cmx"), ("dds", "image/vnd.ms-dds"),
    ("djv", "image/vnd.djvu"), ("djvu", "image/vnd.djvu"), ("drle", "image/dicom-rle"), ("dvb", "video/vnd.dvb.file"),
    ("dwg", "image/vnd.dwg"), ("dxf", "image/vnd.dxf"), ("emf", "image/emf"), ("exr", "image/aces"),
    ("f4v", "video/x-f4v"), ("fbs", "image/vnd.fastbidsheet"), ("fh", "image/x-freehand"), ("fh4", "image/x-freehand"),
    ("fh5", "image/x-freehand"), ("fh7", "image/x-freehand"), ("fhc", "image/x-freehand"), ("fits", "image/fits"),
    ("fli", "video/x-fli"), ("flv", "video/x-flv"), ("fpx", "image/vnd.fpx"), ("fst", "image/vnd.fst"),
    ("fvt", "video/vnd.fvt"), ("g3", "image/g3fax"), ("gif", "image/gif"), ("h261", "video/h261"),
    ("h263", "video/h263"), ("h264", "video/h264"), ("heic", "image/heic"), ("heics", "image/heic-sequence"),
    ("heif", "image/heif"), ("heifs", "image/heif-sequence"), ("hej2", "image/hej2k"), ("ico", "image/x-icon"),
    ("ief", "image/ief"), ("jhc", "image/jphc"), ("jls", "image/jls"), ("jng", "image/x-jng"), ("jp2", "image/jp2"),
    ("jpe", "image/jpeg"), ("jpeg", "image/jpeg"), ("jpf", "image/jpx"), ("jpg", "image/jpeg"), ("jpg2", "image/jp2"),
    ("jpgm", "video/jpm"), ("jpgv", "video/jpeg"), ("jph", "image/jph"), ("jpm", "video/jpm"), ("jpx", "image/jpx"),
    ("jxr", "image/jxr"), ("jxra", "image/jxra"), ("jxrs", "image/jxrs"), ("jxs", "image/jxs"), ("jxsc", "image/jxsc"),
    ("jxsi", "image/jxsi"), ("jxss", "image/jxss"), ("ktx", "image/ktx"), ("ktx2", "image/ktx2"),
    ("m1v", "video/mpeg"), ("m2v", "video/mpeg"), ("m4s", "video/iso.segment"), ("m4u", "video/vnd.mpegurl"),
    ("m4v", "video/x-m4v"), ("mdi", "image/vnd.ms-modi"), ("mj2", "video/mj2"), ("mjp2", "video/mj2"),
    ("mk3d", "video/x-matroska"), ("mks", "video/x-matroska"), ("mkv", "video/x-matroska"),
    ("mmr", "image/vnd.fujixerox.edmics-mmr"), ("mng", "video/x-mng"), ("mov", "video/quicktime"),
    ("movie", "video/x-sgi-movie"), ("mp4", "video/mp4"), ("mp4v", "video/mp4"), ("mpe", "video/mpeg"),
    ("mpeg", "video/mpeg"), ("mpg", "video/mpeg"), ("mpg4", "video/mp4"), ("mxu", "video/vnd.mpegurl"),
    ("npx", "image/vnd.net-fpx"), ("ogv", "video/ogg"), ("pbm", "image/x-portable-bitmap"), ("pct", "image/x-pict"),
    ("pcx", "image/x-pcx"), ("pgm", "image/x-portable-graymap"), ("pic", "image/x-pict"), ("png", "image/png"),
    ("pnm", "image/x-portable-anymap"), ("ppm", "image/x-portable-pixmap"), ("psd", "image/vnd.adobe.photoshop"),
    ("pti", "image/prs.pti"), ("pyv", "video/vnd.ms-playready.media.pyv"), ("qt", "video/quicktime"),
    ("ras", "image/x-cmu-raster"), ("rgb", "image/x-rgb"), ("rlc", "image/vnd.fujixerox.edmics-rlc"),
    ("sgi", "image/sgi"), ("sid", "image/x-mrsid-image"), ("smv", "video/x-smv"), ("svg", "image/svg+xml"),
    ("svgz", "image/svg+xml"), ("t38", "image/t38"), ("tap", "image/vnd.tencent.tap"), ("tfx", "image/tiff-fx"),
    ("tga", "image/x-tga"), ("tif", "image/tiff"), ("tiff", "image/tiff"), ("uvg", "image/vnd.dece.graphic"),
    ("uvh", "video/vnd.dece.hd"), ("uvi", "image/vnd.dece.graphic"), ("uvm", "video/vnd.dece.mobile"),
    ("uvp", "video/vnd.dece.pd"), ("uvs", "video/vnd.dece.sd"), ("uvu", "video/vnd.uvvu.mp4"),
    ("uvv", "video/vnd.dece.video"), ("uvvg", "image/vnd.dece.graphic"), ("uvvh", "video/vnd.dece.hd"),
    ("uvvi", "image/vnd.dece.graphic"), ("uvvm", "video/vnd.dece.mobile"), ("uvvp", "video/vnd.dece.pd"),
    ("uvvs", "video/vnd.dece.sd"), ("uvvu", "video/vnd.uvvu.mp4"), ("uvvv", "video/vnd.dece.video"),
    ("viv", "video/vnd.vivo"), ("vob", "video/x-ms-vob"), ("vtf", "image/vnd.valve.source.texture"),
    ("wbmp", "image/vnd.wap.wbmp"), ("wdp", "image/vnd.ms-photo"), ("webm", "video/webm"), ("webp", "image/webp"),
    ("wm", "video/x-ms-wm"), ("wmf", "image/wmf"), ("wmv", "video/x-ms-wmv"), ("wmx", "video/x-ms-wmx"),
    ("wvx", "video/x-ms-wvx"), ("xbm", "image/x-xbitmap"), ("xif", "image/vnd.xiff"), ("xpm", "image/x-xpixmap"),
    ("xwd", "image/x-xwindowdump"),
];

/// The `local-attachment.ts` paste table that `keptVideoExtension` names files from, in its key order.
const PASTE_TYPES: &[(&str, &str)] = &[
    (".avif", "image/avif"),
    (".gif", "image/gif"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".m4v", "video/x-m4v"),
    (".mov", "video/quicktime"),
    (".mp4", "video/mp4"),
    (".pdf", "application/pdf"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".webp", "image/webp"),
];

/// `Bun.file(path).type` for an image or a video: the type of the path's extension, any case; `None` for any other
/// file.
pub fn media_type(path: &str) -> Option<&'static str> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = base.rfind('.').map(|i| base[i + 1..].to_ascii_lowercase())?;
    BUN_MEDIA_TYPES.binary_search_by(|(k, _)| (*k).cmp(ext.as_str())).ok().map(|i| BUN_MEDIA_TYPES[i].1)
}

/// `keptVideoExtension`: the extension a kept file of type `mime` is named with, which [`media_type`] reads back.
pub fn kept_extension(mime: &str) -> String {
    let mime = mime.to_lowercase();
    if let Some((ext, _)) = PASTE_TYPES.iter().find(|(_, t)| *t == mime) {
        return ext.to_string();
    }
    // `type.slice("video/".length)`: an image type's prefix is as long.
    let rest: String = mime.chars().skip(6).filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-')).collect();
    format!(".{rest}")
}

/// Node's `Buffer.from(s, "base64")`: both alphabets, other characters skipped, stops at `=`.
fn decode_base64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// Restarts a kept file's grace window (`utimesSync(file, now, now)`); a failure is ignored.
fn touch(file: &Path) {
    let now = SystemTime::now();
    let times = std::fs::FileTimes::new().set_accessed(now).set_modified(now);
    let open = std::fs::File::options().write(true).open(file).or_else(|_| std::fs::File::open(file));
    if let Ok(f) = open {
        let _ = f.set_times(times);
    }
}

fn is_kept_directory(path: &str, state: &Path) -> bool {
    Path::new(path).parent() == Some(prompt_media_directory(state).as_path())
}

/// `writeVideo`: named for its content, written once (a file already there is touched). A file that cannot be
/// written keeps its bytes rather than being dropped (`None`).
fn write_kept(directory: &Path, base64: &str, mime: &str) -> Option<PathBuf> {
    use sha2::Digest;
    let bytes = decode_base64(base64);
    let hash: String = sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let file = directory.join(format!("{hash}{}", kept_extension(mime)));
    if file.exists() {
        touch(&file);
        return Some(file);
    }
    let mut name = file.as_os_str().to_os_string();
    name.push(format!(".{}.tmp", super::uuid_like()));
    let temporary = PathBuf::from(name);
    let result = std::fs::create_dir_all(directory).and_then(|_| std::fs::write(&temporary, &bytes)).and_then(|_| std::fs::rename(&temporary, &file));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
        return None;
    }
    Some(file)
}

/// `persistablePrompt`'s part for one file: an image given as bytes keeps its local file as a `file://` uri, and one
/// without a file gets one under `state` now (a kept file pruned since its bytes were read back is written again).
/// Anything else, and an image whose file can't be written, stays as it was.
pub fn persistable_file(file: Value, state: &Path) -> Value {
    let Some(uri) = file.get("uri").and_then(|u| u.as_str()) else { return file };
    static IMAGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^data:(image/[^;,]+);base64,").unwrap());
    let Some(caps) = IMAGE.captures(uri) else { return file };
    let (head, mime) = (caps[0].len(), caps[1].to_string());
    let path = match file.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) => Some(p.clone()),
        // `pathToFileURL` of anything else throws in upstream; leave it.
        Some(_) => return file,
    };
    let gone = path.as_deref().is_some_and(|p| !p.is_empty() && is_kept_directory(p, state) && !Path::new(p).exists());
    let local = match path.filter(|_| !gone) {
        Some(p) => p,
        None => match write_kept(&prompt_media_directory(state), &uri[head..], &mime) {
            Some(p) => p.to_string_lossy().into_owned(),
            None => return file,
        },
    };
    if local.is_empty() {
        return file;
    }
    let mut file = file;
    file["uri"] = json!(crate::util::paths::path_to_file_url(&local));
    file["path"] = json!(local);
    file
}

/// `keepPromptMedia`: restarts the grace window of each kept file `prompt` names, for a prompt put back in the
/// composer (the stash entry it came from may have been the last to name them).
pub fn keep_prompt_media(prompt: &PromptInfo, state: &Path) {
    for file in &prompt.files {
        if let Some(p) = file.get("path").and_then(|p| p.as_str()).filter(|p| !p.is_empty())
            && is_kept_directory(p, state)
        {
            touch(Path::new(p));
        }
    }
}

/// `prunePromptMedia`: deletes the kept files that no history or stash entry names. A file is named for its content,
/// so its name in either file's text is a reference. A file written within the grace window may belong to another
/// window's draft and stays, and nothing is deleted when either file can't be read.
pub fn prune_prompt_media(state: &Path) {
    let directory = prompt_media_directory(state);
    let Ok(entries) = std::fs::read_dir(&directory) else { return };
    let names: Vec<String> = entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    if names.is_empty() {
        return;
    }
    let read = |name: &str| match std::fs::read(state.join(name)) {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(_) => None,
    };
    let (Some(history), Some(stash)) = (read("prompt-history.jsonl"), read("prompt-stash.jsonl")) else { return };
    let now = SystemTime::now();
    for name in names.iter().filter(|n| !history.contains(n.as_str()) && !stash.contains(n.as_str())) {
        let file = directory.join(name);
        let Ok(info) = std::fs::metadata(&file) else { continue };
        let young = info.modified().ok().is_none_or(|m| now.duration_since(m).unwrap_or_default() < PROMPT_MEDIA_GRACE);
        if !info.is_file() || young {
            continue;
        }
        let _ = std::fs::remove_file(&file);
    }
}

/// `isKeptAttachment` as a release build has it (no `rich_media`, so no server to check): a `file:` file with a local
/// path, which a draft, history or the stash kept.
pub fn is_kept_attachment(file: &Value) -> bool {
    file.get("uri").and_then(|u| u.as_str()).is_some_and(|u| u.starts_with("file:"))
        && file.get("path").is_some_and(|p| match p {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
            _ => true,
        })
}

/// `readFileBounded`: the whole file, refused past `MAX_LOCAL_ATTACHMENT_BYTES`.
fn read_bounded(path: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_LOCAL_ATTACHMENT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_ATTACHMENT_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_LOCAL_ATTACHMENT_BYTES).then_some(bytes)
}

/// `readKeptAttachments`: the files a draft, history or the stash kept as local paths, read again as `data:` uris.
/// Returns the files (others as they were, unreadable ones left out) and the names of the unreadable ones.
pub fn read_kept_attachments(files: &[Value]) -> (Vec<Value>, Vec<String>) {
    use base64::Engine;
    let (mut read, mut unreadable) = (Vec::new(), Vec::new());
    for file in files {
        if !is_kept_attachment(file) {
            read.push(file.clone());
            continue;
        }
        let path = file.get("path").and_then(|p| p.as_str()).unwrap_or("");
        let name = file.get("name").and_then(|n| n.as_str()).map(str::to_string).unwrap_or_else(|| {
            let base = path.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or("");
            base.to_string()
        });
        let Some(bytes) = (!path.is_empty()).then(|| read_bounded(path)).flatten() else {
            unreadable.push(name);
            continue;
        };
        let mime = media_type(path).map(str::to_string).unwrap_or_else(|| {
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let ext = base.rfind('.').filter(|&i| i > 0).map(|i| base[i + 1..].to_lowercase()).unwrap_or_default();
            format!("video/{ext}")
        });
        let mut file = file.clone();
        file["uri"] = json!(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes)));
        read.push(file);
    }
    (read, unreadable)
}

/// `readKeptImages`: a kept image goes back to its bytes, as pasted, so its preview and deduplication see it again. One
/// that can't be read stays a `file:` uri, which sending reports.
pub fn read_kept_images(prompt: &mut PromptInfo) {
    let images: Vec<Value> = prompt
        .files
        .iter()
        .filter(|f| {
            f.get("uri").and_then(|u| u.as_str()).is_some_and(|u| u.starts_with("file:"))
                && f.get("path").and_then(|p| p.as_str()).filter(|p| !p.is_empty()).and_then(media_type).is_some_and(|t| t.starts_with("image/"))
        })
        .cloned()
        .collect();
    if images.is_empty() {
        return;
    }
    let (read, _) = read_kept_attachments(&images);
    for file in prompt.files.iter_mut() {
        if !file.get("uri").and_then(|u| u.as_str()).is_some_and(|u| u.starts_with("file:")) {
            continue;
        }
        let path = file.get("path").cloned();
        if let Some(bytes) = read.iter().find(|r| r.get("path") == path.as_ref()).and_then(|r| r.get("uri")).cloned() {
            file["uri"] = bytes;
        }
    }
}

/// `persistablePrompt` over a prompt's files: a server's own file keeps the server it came from, `server` unless it was
/// recalled from another; any other file goes through [`persistable_file`] when there is a state directory to keep
/// images in.
pub(super) fn persistable_files(files: Vec<Value>, state: Option<&Path>, server: &str) -> Vec<Value> {
    files
        .into_iter()
        .map(|mut f| {
            if is_server_file(&f) {
                if f.get("server").is_none_or(|s| s.is_null()) {
                    f["server"] = json!(server);
                }
                return f;
            }
            match state {
                Some(state) => persistable_file(f, state),
                None => f,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{History, Stash, StashEntry};
    use super::*;
    use base64::Engine;
    use rand::{Rng, SeedableRng};

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("oc-tui-media-{}-{}", std::process::id(), crate::util::id_body(false)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn url(p: &Path) -> String {
        crate::util::paths::path_to_file_url(&p.to_string_lossy())
    }

    fn entry(files: Vec<Value>) -> PromptInfo {
        PromptInfo { text: "media".into(), files, agents: vec![], skills: None, pasted: vec![], mode: None }
    }

    fn set_age(file: &Path, hours: u64) {
        let time = SystemTime::now() - Duration::from_secs(hours * 3600);
        let f = std::fs::File::options().write(true).open(file).unwrap();
        f.set_times(std::fs::FileTimes::new().set_accessed(time).set_modified(time)).unwrap();
    }

    fn age_hours(file: &Path) -> f64 {
        SystemTime::now().duration_since(std::fs::metadata(file).unwrap().modified().unwrap()).unwrap_or_default().as_secs_f64() / 3600.0
    }

    const SERVER: &str = "https://devbox.example:4096";

    /// `history.test.ts`'s prompt files without the videos: an image as bytes, as pasted from the clipboard or as a
    /// restore gives it (random bytes and image types), a pasted image with the file it was read from, a file the
    /// server read from its own machine (maybe recalled from an entry that recorded which server), and an @ mention.
    fn prompt_file(rng: &mut impl Rng) -> Value {
        // Types whose kept file Bun names back with the same type (see the next test for others).
        let types = ["png", "jpeg", "gif", "webp", "avif", "svg+xml", "heic"];
        let fixed = [
            json!({ "uri": "data:image/png;base64,AAAA", "path": "/tmp/shot.png", "name": "shot.png" }),
            json!({ "uri": "data:image/png;base64,AAAA", "name": "clipboard", "mention": { "start": 0, "end": 9, "text": "[Image 1]" } }),
            json!({ "uri": "file:///srv/shot.png", "mention": { "start": 0, "end": 9, "text": "[Image 1]" } }),
            json!({ "uri": "file:///srv/shot.png", "server": "" }),
            json!({ "uri": "file:///srv/shot.png", "server": SERVER }),
            json!({ "uri": "file:///srv/shot.png", "server": "https://other.example" }),
            json!({ "uri": "file:///srv/a.ts", "mention": { "start": 0, "end": 5, "text": "@a.ts" } }),
        ];
        match rng.random_range(0..fixed.len() + 2) {
            i if i < fixed.len() => fixed[i].clone(),
            i => {
                let bytes: Vec<u8> = (0..rng.random_range(0..=12)).map(|_| rng.random()).collect();
                let uri = format!("data:image/{};base64,{}", types[rng.random_range(0..types.len())], b64(&bytes));
                if i == fixed.len() {
                    json!({ "uri": uri, "name": "clipboard", "mention": { "start": 0, "end": 9, "text": "[Image 1]" } })
                } else {
                    json!({ "uri": uri })
                }
            }
        }
    }

    fn is_image_bytes(file: &Value) -> bool {
        file["uri"].as_str().unwrap().starts_with("data:image/")
    }

    /// `history.test.ts` "keeps an image or a video as its file and every other file as it was, and loads back what
    /// it saved" (without the videos).
    #[test]
    fn keeps_an_image_as_its_file_and_every_other_file_as_it_was_and_loads_back_what_it_saved() {
        let tmp = tmpdir();
        // A file where the kept images' directory belongs fails every write, so an image keeps its bytes.
        std::fs::create_dir_all(tmp.join("blocked")).unwrap();
        std::fs::write(super::super::prompt_media_directory(&tmp.join("blocked")), "").unwrap();
        let mut rng = rand::rngs::StdRng::seed_from_u64(69_123);
        for _ in 0..200 {
            let files: Vec<Value> = (0..rng.random_range(0..=6)).map(|_| prompt_file(&mut rng)).collect();
            let server = if rng.random_bool(0.5) { "" } else { SERVER };
            let writable = rng.random_bool(0.5);
            let state = if writable { tmp.clone() } else { tmp.join("blocked") };
            let save = |p: PromptInfo| p.persistable(Some(&state), server);
            let load = |p: &PromptInfo| PromptInfo::parse(&serde_json::to_value(p).unwrap()).unwrap();
            let saved = save(entry(files.clone()));
            let expected: Vec<Value> = files
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let mut f = f.clone();
                    if is_server_file(&f) {
                        if f.get("server").is_none() {
                            f["server"] = json!(server);
                        }
                        return f;
                    }
                    let has_path = f.get("path").is_some();
                    if !is_image_bytes(&f) || !(writable || has_path) {
                        return f;
                    }
                    let local = match f.get("path").and_then(|p| p.as_str()) {
                        Some(p) => PathBuf::from(p),
                        None => super::super::prompt_media_directory(&state).join(Path::new(saved.files[i]["path"].as_str().unwrap()).file_name().unwrap()),
                    };
                    f["uri"] = json!(url(&local));
                    f["path"] = json!(local.to_string_lossy());
                    f
                })
                .collect();
            assert_eq!(saved.files, expected, "{files:?}");
            // A kept image is named for its content, so saving again gives the same entry.
            assert_eq!(load(&saved), saved);
            assert_eq!(save(entry(files.clone())), saved);
            assert_eq!(save(saved.clone()), saved);
            // An entry written before servers were recorded loads with its server files' server unknown.
            let legacy: Vec<Value> = files
                .iter()
                .map(|f| {
                    let mut f = f.clone();
                    if is_server_file(&f) && f.get("server").is_none() {
                        f["server"] = json!("");
                    }
                    f
                })
                .collect();
            assert_eq!(load(&entry(files.clone())).files, legacy);
            // The restored images read back as they were given, from files named for their content and type.
            let restored = |list: &[Value]| -> Vec<Value> { list.iter().zip(&files).filter(|(_, f)| is_image_bytes(f) && f.get("path").is_none()).map(|(x, _)| x.clone()).collect() };
            let (read, unreadable) = read_kept_attachments(&restored(&saved.files));
            assert!(unreadable.is_empty());
            let want: Vec<Value> = restored(&files).iter().map(|f| f["uri"].clone()).collect();
            let got: Vec<Value> = read.iter().map(|f| f["uri"].clone()).collect();
            assert_eq!(got, want);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `history.test.ts` "prunes exactly the kept videos past the grace window that no history or stash entry names".
    #[test]
    fn prunes_exactly_the_kept_files_past_the_grace_window_that_no_entry_names() {
        let tmp = tmpdir();
        let mut rng = rand::rngs::StdRng::seed_from_u64(69_213);
        for run in 0..100 {
            let state = tmp.join(run.to_string());
            let media = super::super::prompt_media_directory(&state);
            // Each kept file's age in hours and what names it.
            let kept: Vec<(u64, &str)> = (0..rng.random_range(0..=6))
                .map(|_| {
                    let hours = if rng.random_bool(0.5) { rng.random_range(0..=23) } else { rng.random_range(25..=96) };
                    (hours, ["history", "stash", "composer", "none"][rng.random_range(0..4)])
                })
                .collect();
            let kinds = ["present", "missing", "unreadable"];
            let (history, stash) = (kinds[rng.random_range(0..3)], kinds[rng.random_range(0..3)]);
            let files: Vec<PathBuf> = (0..kept.len()).map(|i| media.join(format!("{i}.png"))).collect();
            // The user's own file, which putting it back in the composer leaves alone.
            let own = state.join("shot.png");
            std::fs::create_dir_all(&media).unwrap();
            for (i, file) in files.iter().chain([&own]).enumerate() {
                std::fs::write(file, "").unwrap();
                set_age(file, kept.get(i).map(|k| k.0).unwrap_or(48));
            }
            let by = |name: &str| -> Vec<PathBuf> { files.iter().zip(&kept).filter(|(_, k)| k.1 == name).map(|(f, _)| f.clone()).collect() };
            let reference = |list: Vec<PathBuf>| entry(list.iter().map(|f| json!({ "uri": url(f), "path": f.to_string_lossy() })).collect());
            for (name, kind) in [("history", history), ("stash", stash)] {
                let target = state.join(format!("prompt-{name}.jsonl"));
                match kind {
                    "present" => std::fs::write(&target, serde_json::to_string(&reference(by(name))).unwrap()).unwrap(),
                    "unreadable" => std::fs::create_dir_all(&target).unwrap(),
                    _ => {}
                }
            }
            let mut composer = by("composer");
            composer.push(own.clone());
            keep_prompt_media(&reference(composer), &state);
            prune_prompt_media(&state);
            // Nothing goes when an entry file can't be read: it may name any of them.
            let present = |name: &str| match name {
                "history" => history == "present",
                "stash" => stash == "present",
                "composer" => true,
                _ => false,
            };
            let stays: Vec<String> = kept
                .iter()
                .enumerate()
                .filter(|(_, (age, name))| *age < 24 || present(name) || history == "unreadable" || stash == "unreadable")
                .map(|(i, _)| format!("{i}.png"))
                .collect();
            let mut listed: Vec<String> = std::fs::read_dir(&media).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            listed.sort();
            assert_eq!(listed, stays, "{kept:?} history {history} stash {stash}");
            assert!(age_hours(&own) > 47.0);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `history-provider.test.tsx` "history and the stash save each entry for the client's server, and prune old videos
    /// when they load and drop one", with images: nearly full files whose entries each name an old kept file or not,
    /// loaded (and pruned, as the app does), then prompts for the stash or history.
    #[test]
    fn history_and_the_stash_prune_old_kept_files_when_they_load_and_drop_one() {
        let tmp = tmpdir();
        let mut rng = rand::rngs::StdRng::seed_from_u64(68_709);
        for run in 0..20 {
            let state = tmp.join(run.to_string());
            let media = super::super::prompt_media_directory(&state);
            std::fs::create_dir_all(&media).unwrap();
            let read = |list: &str| std::fs::read_to_string(state.join(format!("prompt-{list}.jsonl"))).unwrap_or_default();
            for list in ["history", "stash"] {
                let mut text = String::new();
                for i in 0..rng.random_range(45..=50) {
                    let file = media.join(format!("{list}-{i}.png"));
                    std::fs::write(&file, "").unwrap();
                    set_age(&file, 25);
                    let named = rng.random_bool(0.5);
                    let prompt = PromptInfo { text: String::new(), ..entry(if named { vec![json!({ "uri": url(&file), "path": file.to_string_lossy() })] } else { vec![] }) };
                    let line = if list == "history" { serde_json::to_value(&prompt).unwrap() } else { serde_json::to_value(StashEntry { prompt, timestamp: 1 }).unwrap() };
                    text.push_str(&format!("{line}\n"));
                }
                std::fs::write(state.join(format!("prompt-{list}.jsonl")), text).unwrap();
            }
            let old: Vec<String> = std::fs::read_dir(&media).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            // An old file is on disk exactly when an entry names it.
            let pruned = || {
                let listed: Vec<String> = std::fs::read_dir(&media).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
                let text = read("history") + &read("stash");
                let wrong: Vec<&String> = old.iter().filter(|n| listed.contains(n) != text.contains(n.as_str())).collect();
                assert!(wrong.is_empty(), "{wrong:?}");
            };
            let mut history = History { server: SERVER.into(), ..History::load(state.join("prompt-history.jsonl")) };
            let mut stash = Stash { server: SERVER.into(), ..Stash::load(state.join("prompt-stash.jsonl")) };
            prune_prompt_media(&state);
            pruned();
            for _ in 0..rng.random_range(0..=8) {
                let bytes: Vec<u8> = (0..rng.random_range(0..=6)).map(|_| rng.random()).collect();
                let prompt = PromptInfo { text: String::new(), ..entry(vec![json!({ "uri": format!("data:image/png;base64,{}", b64(&bytes)) }), json!({ "uri": "file:///srv/a" })]) };
                let want = serde_json::to_value(prompt.clone().persistable(Some(&state), SERVER)).unwrap();
                let to_stash = rng.random_bool(0.5);
                if to_stash {
                    stash.push(prompt).unwrap();
                } else {
                    history.append(prompt);
                }
                let text = read(if to_stash { "stash" } else { "history" });
                let last: Value = serde_json::from_str(text.trim_end().split('\n').next_back().unwrap()).unwrap();
                assert_eq!(if to_stash { &last["prompt"] } else { &last }, &want);
                pruned();
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `local-attachment.test.ts` "sending reads every kept file again or names it as left out" as a release build
    /// has it (no server to check): kept images and videos, the TUI's own copy of a restored one, one too large to
    /// send, one that is gone and a directory.
    #[test]
    fn sending_reads_every_kept_file_again_or_names_it_as_left_out() {
        let tmp = tmpdir();
        let sized = |name: &str, len: u64| {
            let p = tmp.join(name);
            std::fs::File::create(&p).unwrap().set_len(len).unwrap();
            p.to_string_lossy().into_owned()
        };
        let local: Vec<(String, Option<&str>)> = vec![
            (sized("clip.MOV", 2), Some("data:video/quicktime;base64,AAA=")),
            (sized("0a.x-msvideo", 1), Some("data:video/x-msvideo;base64,AA==")),
            (sized("shot.PNG", 3), Some("data:image/png;base64,AAAA")),
            (sized("large.png", MAX_LOCAL_ATTACHMENT_BYTES + 1), None),
            (tmp.join("gone.png").to_string_lossy().into_owned(), None),
            (tmp.to_string_lossy().into_owned(), None),
        ];
        let mut rng = rand::rngs::StdRng::seed_from_u64(69_213);
        for _ in 0..200 {
            let files: Vec<Value> = (0..rng.random_range(0..=6))
                .map(|_| {
                    let (path, _) = &local[rng.random_range(0..local.len())];
                    match rng.random_range(0..5) {
                        0 => json!({ "uri": crate::util::paths::path_to_file_url(path), "path": path, "name": "my clip" }),
                        1 => json!({ "uri": crate::util::paths::path_to_file_url(path), "path": path }),
                        2 => json!({ "uri": "data:image/png;base64,AAAA", "path": path }),
                        3 => json!({ "uri": "file:///srv/clip.webm", "server": SERVER }),
                        _ => json!({ "uri": "file:///srv/clip.webm" }),
                    }
                })
                .collect();
            let mut want_files = Vec::new();
            let mut want_unreadable = Vec::new();
            for f in &files {
                let Some(path) = f.get("path").and_then(|p| p.as_str()).filter(|_| f["uri"].as_str().unwrap().starts_with("file:")) else {
                    want_files.push(f.clone());
                    continue;
                };
                match local.iter().find(|(p, _)| p == path).and_then(|(_, uri)| *uri) {
                    Some(uri) => {
                        let mut f = f.clone();
                        f["uri"] = json!(uri);
                        want_files.push(f);
                    }
                    None => want_unreadable.push(f.get("name").and_then(|n| n.as_str()).map(str::to_string).unwrap_or_else(|| Path::new(path).file_name().unwrap().to_string_lossy().into_owned())),
                }
            }
            assert_eq!(read_kept_attachments(&files), (want_files, want_unreadable));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `keptVideoExtension` names a kept image's file from the paste table, else from its type; `Bun.file().type`
    /// reads it back by extension, in any case.
    #[test]
    fn kept_files_are_named_by_type_and_read_back_by_extension() {
        let cases = [
            ("image/png", ".png"),
            ("IMAGE/PNG", ".png"),
            ("image/jpeg", ".jpeg"),
            ("image/gif", ".gif"),
            ("image/webp", ".webp"),
            ("image/avif", ".avif"),
            ("image/svg+xml", ".svg"),
            ("image/x-icon", ".x-icon"),
            ("image/bmp", ".bmp"),
            ("image/heic", ".heic"),
            ("image/we!rd", ".werd"),
        ];
        for (mime, ext) in cases {
            assert_eq!(kept_extension(mime), ext, "{mime}");
        }
        assert_eq!(media_type("/s/prompt-media/ab.png"), Some("image/png"));
        assert_eq!(media_type("/s/shot.JPG"), Some("image/jpeg"));
        assert_eq!(media_type("/s/ab.jpeg"), Some("image/jpeg"));
        assert_eq!(media_type("/s/ab.bmp"), Some("image/x-ms-bmp"));
        assert_eq!(media_type("/s/ab.heic"), Some("image/heic"));
        assert_eq!(media_type("/s/clip.mov"), Some("video/quicktime"));
        assert_eq!(media_type("/s/ab.x-icon"), None);
        assert_eq!(media_type("/s/ab.pdf"), None);
        assert_eq!(media_type("/s/noext"), None);
        // Read back, a type Bun names otherwise comes back as Bun names it, and one it doesn't know as a video, as
        // `readKeptAttachments` has it.
        let tmp = tmpdir();
        for (mime, back) in [("image/bmp", "image/x-ms-bmp"), ("image/x-icon", "video/x-icon")] {
            let saved = entry(vec![json!({ "uri": format!("data:{mime};base64,AQID") })]).persistable(Some(&tmp), "");
            let (read, _) = read_kept_attachments(&saved.files);
            assert_eq!(read[0]["uri"], json!(format!("data:{back};base64,AQID")));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `readKeptImages`: a kept image the composer gets back is read into its bytes; one that is gone, a video, a pasted
    /// image's bytes and a server's file stay as they were.
    #[test]
    fn a_kept_image_goes_back_to_its_bytes() {
        let tmp = tmpdir();
        let shot = tmp.join("ab.png");
        std::fs::write(&shot, [1u8, 2, 3]).unwrap();
        let clip = tmp.join("cd.mp4");
        std::fs::write(&clip, [4u8]).unwrap();
        let gone = tmp.join("gone.png");
        let kept = |p: &Path| json!({ "uri": url(p), "name": "clipboard", "mention": { "start": 0, "end": 9, "text": "[Image 1]" }, "path": p.to_string_lossy() });
        let mut prompt = entry(vec![kept(&shot), kept(&gone), kept(&clip), json!({ "uri": "data:image/png;base64,AAAA", "path": "/tmp/x.png" }), json!({ "uri": "file:///srv/shot.png", "server": "" })]);
        let before = prompt.clone();
        read_kept_images(&mut prompt);
        let mut want = before.clone();
        want.files[0]["uri"] = json!("data:image/png;base64,AQID");
        assert_eq!(prompt, want);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A kept file is written once: a second save of the same bytes touches it, and one pruned since the bytes were
    /// read back is written again.
    #[test]
    fn a_kept_file_is_touched_when_saved_again_and_written_again_when_pruned() {
        let tmp = tmpdir();
        let saved = entry(vec![json!({ "uri": "data:image/png;base64,AQID", "name": "clipboard" })]).persistable(Some(&tmp), "");
        let path = PathBuf::from(saved.files[0]["path"].as_str().unwrap());
        assert_eq!(path.parent().unwrap(), super::super::prompt_media_directory(&tmp));
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81.png");
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
        set_age(&path, 30);
        entry(vec![json!({ "uri": "data:image/png;base64,AQID" })]).persistable(Some(&tmp), "");
        assert!(age_hours(&path) < 1.0);
        // Read back (bytes and path), then pruned: saving writes it again.
        let mut restored = saved.clone();
        restored.files[0]["uri"] = json!("data:image/png;base64,AQID");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(restored.persistable(Some(&tmp), ""), saved);
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
